//! PostgreSQL configuration adoption and publication evidence. Workspace config
//! writers serialize on the materialized tree row, not a database-wide writer.
use std::collections::{BTreeMap, BTreeSet};

use content_history::{History, HistoryId, Object, ObjectId, TreeId};
use feature_permissions::PermissionHost;
use protocol::background_failure::BackgroundFailure;
use server_api::{
    ConfigurationPublicationOutcome as Outcome, ConfigurationPublicationStage as Stage,
};
use tokio_postgres::Transaction;

use super::{
    catalog::PostgresCatalog, config_plugins, subject_policy, unavailable,
    workspace_bootstrap::read_config,
};
use crate::{
    Error, Result,
    config_adoption::{
        self as adoption, ConfigurationAdoptionRequest, ConfigurationAdoptionResult,
        ConfigurationCurrent, ConfigurationPreview, RuntimePolicyApplication,
    },
    config_publication::{self as publication, PublicationIdentity, PublicationRecord},
    config_source::{self as source, WorkspaceConfigState},
    configuration_failure::{
        ConfigurationFailureOperation as Operation, ConfigurationFailureReason as Reason,
    },
    plugin_settings::ResolvedPluginSettings,
    policy_config::AdoptedSubjectPolicy,
};

async fn require_owner(
    tx: &Transaction<'_>,
    workspace: &str,
    account: &str,
    op: Operation,
) -> Result<()> {
    let row = tx
        .query_opt(
            "SELECT state,owner_account_id FROM workspaces WHERE workspace_id=$1 FOR SHARE",
            &[&workspace],
        )
        .await
        .map_err(unavailable)?;
    let Some(row) = row else {
        return Err(Error::WorkspaceIdMismatch);
    };
    if row.try_get::<_, &str>(1).map_err(unavailable)? != account {
        return Err(adoption::failure(op, Reason::OwnerRequired));
    }
    if row.try_get::<_, &str>(0).map_err(unavailable)? != "active" {
        return Err(adoption::failure(op, Reason::WorkspaceInactive));
    }
    Ok(())
}

async fn live_host(
    catalog: &PostgresCatalog,
    tx: &Transaction<'_>,
    workspace: &str,
) -> Result<PermissionHost> {
    if let Some(placement) = &catalog.native_subjects {
        return Ok(
            subject_policy::permission_registry(tx, placement, workspace)
                .await?
                .host()
                .clone(),
        );
    }
    // A deployment without artifact placement must not present a partial
    // permissions catalog as the complete one when Plugin declarations exist.
    if tx.query_opt("SELECT 1 FROM plugin_references r JOIN plugin_installations i USING(workspace_id,installation_id)
        JOIN plugin_artifacts a USING(workspace_id,installation_id,artifact_digest)
        WHERE r.workspace_id=$1 AND r.kind='config' AND r.owner='workspace-config'
        AND NOT i.uninstalled AND NOT a.revoked LIMIT 1", &[&workspace]).await.map_err(unavailable)?.is_some() {
        return Err(Error::Config("current Feature declarations unavailable".into()));
    }
    let id = feature_permissions::WorkspaceId::parse(workspace).map_err(Error::InvalidInput)?;
    let registry = worker::feature::permissions::builtin_permission_registry(id)
        .map_err(|error| Error::Config(error.to_string()))?;
    Ok(registry.host().clone())
}

async fn head(tx: &Transaction<'_>, workspace: &str) -> Result<Option<HistoryId>> {
    let row = tx
        .query_opt(
            "SELECT head,erased FROM content_scopes WHERE workspace=$1 AND target='configuration'",
            &[&workspace],
        )
        .await
        .map_err(unavailable)?;
    let Some(row) = row else {
        return Ok(None);
    };
    if row.try_get::<_, i16>(1).map_err(unavailable)? != 0 {
        return Err(history_invalid());
    }
    let bytes: Option<Vec<u8>> = row.try_get(0).map_err(unavailable)?;
    bytes
        .map(|bytes| {
            bytes
                .try_into()
                .map(HistoryId::from_bytes)
                .map_err(|_| history_invalid())
        })
        .transpose()
}

fn history_invalid() -> Error {
    Error::RegistryInconsistency("invalid configuration editing history".into())
}

fn parts(id: ObjectId) -> (i16, Vec<u8>) {
    match id {
        ObjectId::Blob(id) => (1, id.as_bytes().to_vec()),
        ObjectId::Tree(id) => (2, id.as_bytes().to_vec()),
        ObjectId::History(id) => (3, id.as_bytes().to_vec()),
    }
}

async fn put(tx: &Transaction<'_>, workspace: &str, id: ObjectId, object: &Object) -> Result<()> {
    let (kind, hash) = parts(id);
    let bytes = object.encode();
    tx.execute(
        "INSERT INTO content_objects(kind,hash,bytes) VALUES($1,$2,$3) ON CONFLICT DO NOTHING",
        &[&kind, &hash, &bytes],
    )
    .await
    .map_err(unavailable)?;
    let stored: Vec<u8> = tx
        .query_one(
            "SELECT bytes FROM content_objects WHERE kind=$1 AND hash=$2",
            &[&kind, &hash],
        )
        .await
        .map_err(unavailable)?
        .try_get(0)
        .map_err(unavailable)?;
    if stored != bytes || object.id() != id {
        return Err(history_invalid());
    }
    tx.execute("INSERT INTO content_scope_objects(workspace,target,kind,hash) VALUES($1,'configuration',$2,$3) ON CONFLICT DO NOTHING", &[&workspace,&kind,&hash]).await.map_err(unavailable)?;
    Ok(())
}

async fn adopt_history(
    tx: &Transaction<'_>,
    workspace: &str,
    account: &str,
    root: TreeId,
    parent: Option<HistoryId>,
    objects: &BTreeMap<ObjectId, Object>,
    micros: i64,
) -> Result<HistoryId> {
    tx.execute("INSERT INTO content_scopes(workspace,target) VALUES($1,'configuration') ON CONFLICT DO NOTHING", &[&workspace]).await.map_err(unavailable)?;
    for (&id, object) in objects {
        put(tx, workspace, id, object).await?;
    }
    // Verify the entire scoped graph, including retained ancestors, just as the
    // existing content store does. A global hash never grants scope ownership.
    let mut pending = vec![ObjectId::Tree(root)];
    pending.extend(parent.map(ObjectId::History));
    let mut reachable = BTreeSet::new();
    while let Some(id) = pending.pop() {
        if !reachable.insert(id) {
            continue;
        }
        let (kind, hash) = parts(id);
        let bytes: Vec<u8> = tx.query_opt("SELECT o.bytes FROM content_objects o JOIN content_scope_objects s USING(kind,hash)
            WHERE s.workspace=$1 AND s.target='configuration' AND s.kind=$2 AND s.hash=$3", &[&workspace,&kind,&hash]).await.map_err(unavailable)?
            .ok_or_else(history_invalid)?.try_get(0).map_err(unavailable)?;
        match content_history::verify(id, &bytes).map_err(|_| history_invalid())? {
            Object::Blob(_) => {}
            Object::Tree(tree) => pending.extend(
                tree.entries()
                    .iter()
                    .map(|entry| ObjectId::from(entry.target)),
            ),
            Object::History(history) => {
                pending.push(ObjectId::Tree(history.root));
                pending.extend(history.parent.map(ObjectId::History));
            }
        }
    }
    let object = Object::History(History {
        root,
        parent,
        actor: account.to_owned(),
        timestamp_micros: micros,
    });
    let ObjectId::History(id) = object.id() else {
        return Err(history_invalid());
    };
    put(tx, workspace, object.id(), &object).await?;
    reachable.insert(object.id());
    for id in reachable {
        let (kind, hash) = parts(id);
        tx.execute("INSERT INTO content_reachable(workspace,target,kind,hash) VALUES($1,'configuration',$2,$3) ON CONFLICT DO NOTHING", &[&workspace,&kind,&hash]).await.map_err(unavailable)?;
    }
    let expected = parent.map(|parent| parent.as_bytes().to_vec());
    let new = id.as_bytes().to_vec();
    let changed = tx.execute("UPDATE content_scopes SET head=$2 WHERE workspace=$1 AND target='configuration' AND erased=0 AND head IS NOT DISTINCT FROM $3", &[&workspace,&new,&expected]).await.map_err(unavailable)?;
    if changed != 1 {
        return Err(adoption::failure(
            Operation::Adopt,
            Reason::EditingHeadChanged,
        ));
    }
    Ok(id)
}

async fn receipt(
    tx: &Transaction<'_>,
    workspace: &str,
    operation: &str,
) -> Result<Option<PublicationIdentity>> {
    let row = tx.query_opt("SELECT request_fingerprint,result_json FROM workspace_configuration_receipts WHERE workspace_id=$1 AND operation_id=$2", &[&workspace,&operation]).await.map_err(unavailable)?;
    row.map(|row| {
        let raw: &str = row.try_get(1).map_err(unavailable)?;
        let receipt: ConfigurationAdoptionResult = adoption::decode(raw)?;
        if receipt.workspace_id != workspace || receipt.operation_id != operation {
            return Err(publication::invalid());
        }
        Ok(PublicationIdentity {
            request_fingerprint: row.try_get(0).map_err(unavailable)?,
            receipt,
        })
    })
    .transpose()
}

async fn exact_receipt(
    tx: &Transaction<'_>,
    workspace: &str,
    operation: &str,
    fingerprint: &str,
    op: Operation,
) -> Result<Option<PublicationIdentity>> {
    let receipt = receipt(tx, workspace, operation).await?;
    if receipt
        .as_ref()
        .is_some_and(|saved| saved.request_fingerprint != fingerprint)
    {
        return Err(adoption::failure(op, Reason::RequestIdentityConflict));
    }
    Ok(receipt)
}

async fn prepare(
    catalog: &PostgresCatalog,
    tx: &Transaction<'_>,
    workspace: &str,
    request: &ConfigurationAdoptionRequest,
    operation: Operation,
) -> Result<(
    Option<HistoryId>,
    WorkspaceConfigState,
    WorkspaceConfigState,
    ResolvedPluginSettings,
)> {
    // read_config pins the config row before the head and config-dependent catalog
    // are read. An adopter already holds its conflicting lock.
    let current = read_config(tx, workspace).await?;
    let host = live_host(catalog, tx, workspace).await?;
    adoption::check_candidate_catalog(workspace, request, &host, operation)?;
    let expected = head(tx, workspace).await?;
    let observed_head = expected.map(|id| id.to_string());
    adoption::check_candidate_head(request, observed_head.as_deref(), operation)?;
    adoption::check_candidate_source(request, &current, operation)?;
    let schema = crate::server::builtin_workspace_config_schema_registry().compose()?;
    let base = current.clone();
    let changes = request.source.changes.clone();
    let candidate = tokio::task::spawn_blocking(move || {
        let identity = (
            base.contract.fingerprint.clone(),
            base.projection_digest.clone(),
        );
        source::evaluate_candidate(base, identity, &changes, schema)
            .map_err(|error| adoption::during(operation, error))
    })
    .await
    .map_err(|_| Error::DbExecutorUnavailable)??;
    let artifact_root = catalog
        .native_subjects
        .as_ref()
        .map(subject_policy::NativeSubjectPlacement::plugin_artifact_root);
    let (candidate, plugins) =
        config_plugins::evaluate_candidate(tx, workspace, artifact_root, candidate).await?;
    let request_workspace = workspace;
    let workspace = workspace.to_owned();
    let candidate = tokio::task::spawn_blocking(move || {
        source::validate_workspace_config_candidate_projections(&workspace, &candidate)?;
        Ok::<_, Error>(candidate)
    })
    .await
    .map_err(|_| Error::DbExecutorUnavailable)??;
    crate::repository_access::postgres::validate_repository_access_in_transaction(
        tx,
        request_workspace,
        &candidate,
    )
    .await?;
    let (state, _) = adoption::finish_candidate(candidate, &host)?;
    Ok((expected, current, state, plugins))
}

async fn materialize(
    tx: &Transaction<'_>,
    workspace: &str,
    state: &WorkspaceConfigState,
    at: &str,
) -> Result<()> {
    let entrypoints = adoption::json(&state.contract.entrypoints)?;
    let bundle = adoption::json(&state.contract.schema_bundle)?;
    let manifest = adoption::json(&state.snapshot.entries)?;
    tx.execute(
        "UPDATE workspace_config_trees SET content_digest=$2,schema_version=$3,entrypoints_json=$4,
        decodal_version=$5,import_policy_version=$6,schema_bundle_json=$7,toolchain_fingerprint=$8,
        projection_digest=$9,updated_at=$10 WHERE workspace_id=$1",
        &[
            &workspace,
            &state.snapshot.digest,
            &i64::from(state.contract.schema_version),
            &entrypoints,
            &state.contract.decodal_version,
            &i64::from(state.contract.import_policy_version),
            &bundle,
            &state.contract.fingerprint,
            &state.projection_digest,
            &at,
        ],
    )
    .await
    .map_err(unavailable)?;
    tx.execute(
        "DELETE FROM workspace_config_entries WHERE workspace_id=$1",
        &[&workspace],
    )
    .await
    .map_err(unavailable)?;
    for entry in state.snapshot.entries.values() {
        tx.execute("INSERT INTO workspace_config_entries(workspace_id,path,content_type,content,content_digest) VALUES($1,$2,$3,$4,$5)",
            &[&workspace,&entry.path.as_str(),&source::content_type_label(entry.content_type),&entry.content,&entry.content_digest]).await.map_err(unavailable)?;
    }
    tx.execute("INSERT INTO workspace_config_tree_history(workspace_id,content_digest,toolchain_fingerprint,
        schema_bundle_json,projection_digest,manifest_json,created_at) VALUES($1,$2,$3,$4,$5,$6,$7)
        ON CONFLICT(workspace_id,content_digest,toolchain_fingerprint,projection_digest) DO NOTHING",
        &[&workspace,&state.snapshot.digest,&state.contract.fingerprint,&bundle,&state.projection_digest,&manifest,&at]).await.map_err(unavailable)?;
    Ok(())
}

impl PostgresCatalog {
    pub(crate) async fn configuration_owner_host(
        &self,
        workspace: &str,
        account: &str,
    ) -> Result<PermissionHost> {
        self.pool()
            .transact(async |tx| {
                require_owner(tx, workspace, account, Operation::Source).await?;
                read_config(tx, workspace).await?;
                live_host(self, tx, workspace).await
            })
            .await
    }

    pub(crate) async fn configuration_current(
        &self,
        workspace: &str,
        account: &str,
        op: Operation,
    ) -> Result<(ConfigurationCurrent, PermissionHost)> {
        self.pool().transact(async |tx| {
            require_owner(tx, workspace, account, op).await?;
            let state = read_config(tx, workspace).await?;
            let history_head = head(tx, workspace).await?.map(|id| id.to_string());
            let mut policies = BTreeMap::new();
            for row in tx.query("SELECT subject_id,policy_json FROM workspace_configuration_policies WHERE workspace_id=$1", &[&workspace]).await.map_err(unavailable)? {
                let subject: String = row.try_get(0).map_err(unavailable)?;
                let policy: AdoptedSubjectPolicy = adoption::decode(row.try_get(1).map_err(unavailable)?)?;
                if subject != policy.source.subject_id {
                    return Err(Error::RegistryInconsistency("Subject policy identity mismatch".into()));
                }
                policies.insert(subject, policy);
            }
            Ok((ConfigurationCurrent { state, history_head, policies }, live_host(self, tx, workspace).await?))
        }).await.map_err(|error| adoption::during(op, error))
    }

    pub(crate) async fn configuration_request_result(
        &self,
        workspace: &str,
        account: &str,
        request: &ConfigurationAdoptionRequest,
    ) -> Result<Option<ConfigurationAdoptionResult>> {
        let op = Operation::Reconcile;
        let fingerprint = adoption::request_fingerprint(workspace, account, request)?;
        self.pool()
            .transact(async |tx| {
                require_owner(tx, workspace, account, op).await?;
                Ok(
                    exact_receipt(tx, workspace, &request.operation_id, &fingerprint, op)
                        .await?
                        .map(|identity| identity.receipt),
                )
            })
            .await
    }

    pub(crate) async fn preview_configuration_adoption(
        &self,
        workspace: &str,
        account: &str,
        request: &ConfigurationAdoptionRequest,
    ) -> Result<ConfigurationPreview> {
        let op = Operation::Preview;
        let fingerprint = adoption::request_fingerprint(workspace, account, request)?;
        self.pool()
            .transact(async |tx| {
                require_owner(tx, workspace, account, op).await?;
                // Acquire the same read fence as prepare before comparing receipts.
                tx.query_one(
                    "SELECT 1 FROM workspace_config_trees WHERE workspace_id=$1 FOR SHARE",
                    &[&workspace],
                )
                .await
                .map_err(unavailable)?;
                exact_receipt(tx, workspace, &request.operation_id, &fingerprint, op).await?;
                let (_, current, state, _) = prepare(self, tx, workspace, request, op).await?;
                Ok(ConfigurationPreview {
                    expected_head: request.expected_head.clone(),
                    changed_paths: adoption::changed_paths(&current.snapshot, &state.snapshot),
                    changed_subjects: vec![],
                    state,
                })
            })
            .await
    }

    /// Only the transaction which actually wrote the receipt may publish it.
    pub(crate) async fn adopt_configuration(
        &self,
        workspace: &str,
        account: &str,
        request: &ConfigurationAdoptionRequest,
    ) -> Result<(PublicationIdentity, bool)> {
        let op = Operation::Adopt;
        let fingerprint = adoption::request_fingerprint(workspace, account, request)?;
        self.pool().transact(async |tx| {
            require_owner(tx, workspace, account, op).await?;
            tx.query_one("SELECT 1 FROM workspace_config_trees WHERE workspace_id=$1 FOR NO KEY UPDATE", &[&workspace]).await.map_err(unavailable)?;
            if let Some(retained) = exact_receipt(tx, workspace, &request.operation_id, &fingerprint, op).await? {
                return Ok((retained, false));
            }
            let (parent, _, state, plugins) = prepare(self, tx, workspace, request, op).await?;
            let prepared = content_history_adapters::settings::prepare(&state.snapshot).map_err(|_| history_invalid())?;
            let now = chrono::Utc::now();
            config_plugins::sync_references(tx, workspace, &plugins).await?;
            materialize(tx, workspace, &state, &now.to_rfc3339()).await?;
            let head = adopt_history(tx, workspace, account, prepared.root, parent, &prepared.objects, now.timestamp_micros()).await?;
            let receipt = ConfigurationAdoptionResult { workspace_id: workspace.to_owned(), operation_id: request.operation_id.clone(),
                history_head: head.to_string(), state, source_stored: true, policy_committed: true,
                runtime_application: RuntimePolicyApplication::NextCurrentPolicyCheck };
            tx.execute("INSERT INTO workspace_configuration_receipts(workspace_id,operation_id,request_fingerprint,result_json) VALUES($1,$2,$3,$4)",
                &[&workspace,&request.operation_id,&fingerprint,&adoption::json(&receipt)?]).await.map_err(unavailable)?;
            Ok((PublicationIdentity { request_fingerprint: fingerprint, receipt }, true))
        }).await
    }

    pub(crate) async fn configuration_publication_state(
        &self,
        account: &str,
        identity: &PublicationIdentity,
    ) -> Result<WorkspaceConfigState> {
        let op = Operation::Publication;
        let expected = &identity.receipt;
        let workspace = &expected.workspace_id;
        self.pool()
            .transact(async |tx| {
                require_owner(tx, workspace, account, op).await?;
                let current = read_config(tx, workspace).await?;
                if head(tx, workspace)
                    .await?
                    .map(|id| id.to_string())
                    .as_deref()
                    != Some(expected.history_head.as_str())
                    || current != expected.state
                {
                    return Err(adoption::failure(op, Reason::EditingHeadChanged));
                }
                live_host(self, tx, workspace).await.map_err(|error| {
                    Error::from(
                        crate::configuration_failure::ConfigurationFailure::from_publication(
                            Reason::PublicationRegistryUnavailable,
                            error,
                        ),
                    )
                })?;
                Ok(current)
            })
            .await
    }

    pub(crate) async fn record_configuration_publication(
        &self,
        identity: &PublicationIdentity,
        stage: Stage,
        runtime_id: Option<&str>,
        digest: Option<&str>,
        outcome: Outcome,
        failure: Option<&BackgroundFailure>,
    ) -> Result<()> {
        let result = &identity.receipt;
        self.pool().transact(async |tx| {
            let retained = receipt(tx, &result.workspace_id, &result.operation_id).await?.ok_or_else(publication::invalid)?;
            if retained.receipt != *result || retained.request_fingerprint != identity.request_fingerprint {
                return Err(publication::invalid());
            }
            tx.execute("INSERT INTO workspace_configuration_publication_observations(workspace_id,operation_id,stage,runtime_id,projection_digest,outcome,failure_cause) VALUES($1,$2,$3,$4,$5,$6,$7)",
                &[&result.workspace_id,&result.operation_id,&publication::stage_key(stage),&runtime_id.unwrap_or_default(),&digest,&publication::outcome_key(outcome),&failure.map(BackgroundFailure::as_storage_str)]).await.map_err(unavailable)?;
            Ok(())
        }).await
    }

    pub(crate) async fn configuration_publication(
        &self,
        workspace: &str,
        account: &str,
        operation: &str,
    ) -> Result<Option<PublicationRecord>> {
        self.pool().transact(async |tx| {
            require_owner(tx, workspace, account, Operation::Publication).await?;
            let Some(identity) = receipt(tx, workspace, operation).await? else { return Ok(None); };
            let observations = tx.query("SELECT stage,runtime_id,projection_digest,outcome,failure_cause
                FROM workspace_configuration_publication_observations WHERE workspace_id=$1 AND operation_id=$2
                ORDER BY CASE stage WHEN 'dispatch' THEN 0 WHEN 'projection' THEN 1 ELSE 2 END,runtime_id COLLATE \"C\"", &[&workspace,&operation]).await.map_err(unavailable)?
                .into_iter().map(|row| {
                    publication::decode_observation(row.try_get(0).map_err(unavailable)?, row.try_get(1).map_err(unavailable)?,
                        row.try_get(2).map_err(unavailable)?, row.try_get(3).map_err(unavailable)?, row.try_get(4).map_err(unavailable)?)
                }).collect::<Result<Vec<_>>>()?;
            Ok(Some(PublicationRecord {identity, observations}))
        }).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        config_source::ConfigCommitRequest,
        worker_source::runtime_request::{
            postgres::{
                PgSession,
                catalog::{CatalogEndpoint, OpenCatalog},
            },
            postgres_tests::pg_fixture::PgFixture,
        },
        workspace_signing_identity::InMemoryWorkspaceSigningMaterialStore,
    };

    #[tokio::test]
    #[ignore = "requires the pinned PostgreSQL 17 distribution; run via nix shell .#postgresql-test"]
    async fn postgres_adoption_cas_replay_and_publication_evidence() {
        let mut pg = PgFixture::start().await;
        let config = pg.config();
        let [tokio_postgres::config::Host::Unix(socket_dir)] = config.get_hosts() else {
            panic!("fixture requires a private local socket");
        };
        let store = PostgresCatalog::open(
            CatalogEndpoint {
                socket_dir,
                port: config.get_ports()[0],
                database: config.get_dbname().unwrap(),
                user: config.get_user().unwrap(),
                catalog_id: uuid::Uuid::from_u128(1),
            },
            OpenCatalog::InitializeEmpty,
        )
        .await
        .unwrap();
        let db = PgSession::connect(&config).await.unwrap();
        db.client
            .batch_execute(
                "SET search_path=yoi_catalog;
            INSERT INTO accounts VALUES ('owner','user','owner','Owner','1','1'),
                ('visitor','user','visitor','Visitor','1','1');
            INSERT INTO users VALUES ('owner-user','owner','owner','Owner','1','1'),
                ('visitor-user','visitor','visitor','Visitor','1','1');",
            )
            .await
            .unwrap();
        let workspace = store
            .create_workspace(
                server_api::WorkspaceCreateRequest {
                    display_name: "Configuration fixture".into(),
                    operation_key: "fixture".into(),
                    repository: None,
                },
                "owner".into(),
                std::sync::Arc::new(InMemoryWorkspaceSigningMaterialStore::default()),
            )
            .await
            .unwrap()
            .workspace
            .workspace_id;
        let (current, host) = store
            .configuration_current(&workspace, "owner", Operation::Source)
            .await
            .unwrap();
        assert!(current.history_head.is_none());
        let path = config_source::VirtualPath::parse(source::MAIN_CONFIG_ENTRYPOINT).unwrap();
        let request = ConfigurationAdoptionRequest {
            operation_id: "adopt-first".into(),
            expected_head: None,
            expected_catalog_digest: adoption::catalog_digest(&host).unwrap(),
            source: ConfigCommitRequest {
                base_digest: current.state.snapshot.digest,
                entrypoints: vec![path],
                changes: vec![config_source::ConfigTreeChange::Create {
                    path: config_source::VirtualPath::parse("note.txt").unwrap(),
                    content: "new retained source".into(),
                    content_type: config_source::ConfigContentType::Text,
                }],
            },
        };
        assert!(
            store
                .configuration_current(&workspace, "visitor", Operation::Source)
                .await
                .is_err()
        );
        let preview = store
            .preview_configuration_adoption(&workspace, "owner", &request)
            .await
            .unwrap();
        assert_eq!(preview.changed_paths, ["note.txt"]);
        assert!(
            store
                .configuration_request_result(&workspace, "owner", &request)
                .await
                .unwrap()
                .is_none()
        );
        let (left, right) = tokio::join!(
            store.adopt_configuration(&workspace, "owner", &request),
            store.adopt_configuration(&workspace, "owner", &request)
        );
        let (left, left_fresh) = left.unwrap();
        let (right, right_fresh) = right.unwrap();
        assert_ne!(left_fresh, right_fresh);
        assert_eq!(left.receipt, right.receipt);
        assert_eq!(left.receipt.state, preview.state);
        let mut stale = request.clone();
        stale.operation_id = "stale-adoption".into();
        assert!(
            matches!(store.adopt_configuration(&workspace, "owner", &stale).await,
            Err(Error::Configuration(failure)) if failure.details().reason == Reason::EditingHeadChanged)
        );
        stale.operation_id.clone_from(&request.operation_id);
        stale.expected_head = Some(left.receipt.history_head.clone());
        assert!(
            matches!(store.configuration_request_result(&workspace,"owner",&stale).await,
            Err(Error::Configuration(failure)) if failure.details().reason == Reason::RequestIdentityConflict)
        );
        assert_eq!(
            store
                .configuration_publication_state("owner", &left)
                .await
                .unwrap(),
            left.receipt.state
        );
        store
            .record_configuration_publication(
                &left,
                Stage::Dispatch,
                None,
                None,
                Outcome::Observed,
                None,
            )
            .await
            .unwrap();
        let saved = store
            .configuration_publication(&workspace, "owner", &request.operation_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(saved.identity.receipt, left.receipt);
        assert_eq!(saved.observations.len(), 1);
        assert_eq!(saved.observations[0].outcome, Outcome::Observed);
        assert!(
            store
                .configuration_publication(&workspace, "visitor", &request.operation_id)
                .await
                .is_err()
        );
        for table in [
            "workspace_configuration_receipts",
            "workspace_configuration_publication_observations",
        ] {
            assert!(
                db.client
                    .execute(
                        &format!("DELETE FROM {table} WHERE workspace_id=$1"),
                        &[&workspace]
                    )
                    .await
                    .is_err()
            );
        }
        let (after, _) = store
            .configuration_current(&workspace, "owner", Operation::Source)
            .await
            .unwrap();
        assert_eq!(
            after.history_head.as_deref(),
            Some(left.receipt.history_head.as_str())
        );
        assert_eq!(after.state, left.receipt.state);

        // A new operation on the same tree still appends an editing-head event.
        // Historical receipts remain reconcilable but cannot publish again.
        let mut next = request.clone();
        next.operation_id = "adopt-repeat-tree".into();
        next.expected_head = after.history_head;
        next.source.base_digest = after.state.snapshot.digest;
        next.source.changes.clear();
        let (next, fresh) = store
            .adopt_configuration(&workspace, "owner", &next)
            .await
            .unwrap();
        assert!(fresh);
        assert_ne!(next.receipt.history_head, left.receipt.history_head);
        assert_eq!(next.receipt.state, left.receipt.state);
        assert!(matches!(
            store.configuration_publication_state("owner", &left).await,
            Err(Error::Configuration(failure)) if failure.details().reason == Reason::EditingHeadChanged
        ));
        let (historical, fresh) = store
            .adopt_configuration(&workspace, "owner", &request)
            .await
            .unwrap();
        assert!(!fresh);
        assert_eq!(historical.receipt, left.receipt);
        pg.stop();
    }
}

#[cfg(test)]
mod plugin_tests {
    use super::*;
    use crate::{
        config_source::ConfigCommitRequest,
        plugin_catalog::artifact_metadata,
        plugin_settings::{render_value, tests::package_with_schema},
        worker_source::runtime_request::{
            postgres::{
                PgSession,
                catalog::{CatalogEndpoint, OpenCatalog},
            },
            postgres_tests::pg_fixture::PgFixture,
        },
        workspace_signing_identity::InMemoryWorkspaceSigningMaterialStore,
    };
    use config_source::{ConfigTreeChange, VirtualPath};
    use manifest::plugin::{self, PluginPackageLimits, PluginSourceKind};
    use serde_json::{Value, json};

    #[tokio::test]
    #[ignore = "requires the pinned PostgreSQL 17 distribution; run via nix shell .#postgresql-test"]
    async fn postgres_adopts_validated_plugin_config_and_pins_exact_artifact() {
        let mut pg = PgFixture::start().await;
        let config = pg.config();
        let [tokio_postgres::config::Host::Unix(socket_dir)] = config.get_hosts() else {
            panic!("fixture requires a private local socket");
        };
        let data = tempfile::tempdir().unwrap();
        let data_root = data.path().canonicalize().unwrap();
        std::fs::create_dir_all(super::super::catalog::feature_storage_root(&data_root)).unwrap();
        let store = PostgresCatalog::open_for_serve(
            CatalogEndpoint {
                socket_dir,
                port: config.get_ports()[0],
                database: config.get_dbname().unwrap(),
                user: config.get_user().unwrap(),
                catalog_id: uuid::Uuid::from_u128(1),
            },
            OpenCatalog::InitializeEmpty,
            Some(data_root),
        )
        .await
        .unwrap();
        let db = PgSession::connect(&config).await.unwrap();
        db.client
            .batch_execute(
                "SET search_path=yoi_catalog;
            INSERT INTO accounts VALUES ('owner','user','owner','Owner','1','1');
            INSERT INTO users VALUES ('owner-user','owner','owner','Owner','1','1');",
            )
            .await
            .unwrap();
        let workspace = store
            .create_workspace(
                server_api::WorkspaceCreateRequest {
                    display_name: "Plugin config fixture".into(),
                    operation_key: "plugins".into(),
                    repository: None,
                },
                "owner".into(),
                std::sync::Arc::new(InMemoryWorkspaceSigningMaterialStore::default()),
            )
            .await
            .unwrap()
            .workspace
            .workspace_id;
        let bytes = package_with_schema("0.1.0", "{ mode = String; }");
        let limits = PluginPackageLimits::default();
        let package =
            plugin::read_plugin_package_bytes(&bytes, PluginSourceKind::Explicit, &limits).unwrap();
        let canonical = plugin::pack_plugin_package(&package, &limits).unwrap();
        let artifact = artifact_metadata(&package, &canonical).unwrap();
        let blobs = store
            .native_subjects
            .as_ref()
            .unwrap()
            .plugin_artifact_root()
            .join("blobs");
        std::fs::create_dir_all(&blobs).unwrap();
        std::fs::write(blobs.join(&artifact.artifact_digest[7..]), canonical.bytes).unwrap();
        // Synthetic retained inventory only, not a Plugin ACK or installation request.
        db.client.execute("INSERT INTO plugin_installations(workspace_id,installation_id,alias,package_id,last_operation) VALUES($1,'installation','echo',$2,'installed')", &[&workspace,&artifact.package_id]).await.unwrap();
        db.client.execute("INSERT INTO plugin_artifacts(workspace_id,installation_id,artifact_digest,package_digest,version,artifact_size,metadata_json) VALUES($1,'installation',$2,$3,$4,$5,$6)", &[&workspace,&artifact.artifact_digest,&artifact.package_digest,&artifact.version,&i64::from(artifact.artifact_size),&serde_json::to_string(&artifact).unwrap()]).await.unwrap();
        db.client.execute("INSERT INTO plugin_references VALUES($1,'active','active-fixture','installation',$2)", &[&workspace,&artifact.artifact_digest]).await.unwrap();
        let (current, host) = store
            .configuration_current(&workspace, "owner", Operation::Source)
            .await
            .unwrap();
        let path = VirtualPath::parse(source::MAIN_CONFIG_ENTRYPOINT).unwrap();
        let value = json!({"plugins":{"enabled":{"echo":{"installation_id":"installation","expected_last_operation":"installed", "artifact_digest":artifact.artifact_digest,"package_digest":artifact.package_digest,"tools":["example_echo"],"config":{"mode":"fixture"}}}, "bindings":{"fixture":{"origin":"https://api.example.com", "methods":["GET"], "path_prefixes":["/fixture"], "secret_ref":"synthetic-ref", "limits":{"timeout_ms":1000,"max_request_bytes":1024,"max_response_bytes":1024,"max_header_bytes":1024}}}}});
        let request = |operation_id: &str, value: Value| ConfigurationAdoptionRequest {
            operation_id: operation_id.into(),
            expected_head: current.history_head.clone(),
            expected_catalog_digest: adoption::catalog_digest(&host).unwrap(),
            source: ConfigCommitRequest {
                base_digest: current.state.snapshot.digest.clone(),
                entrypoints: vec![path.clone()],
                changes: vec![ConfigTreeChange::Update {
                    path: path.clone(),
                    expected_digest: current
                        .state
                        .snapshot
                        .get(&path)
                        .unwrap()
                        .content_digest
                        .clone(),
                    content: format!("{} as WorkspaceConfigSchema", render_value(&value).unwrap()),
                }],
            },
        };
        let mut stale = value.clone();
        stale["plugins"]["enabled"]["echo"]["expected_last_operation"] = json!("stale");
        let mut invalid = value.clone();
        invalid["plugins"]["enabled"]["echo"]["config"]["extra"] = json!(true);
        let mut unsafe_origin = value.clone();
        unsafe_origin["plugins"]["bindings"]["fixture"]["origin"] = json!("http://127.0.0.1:7");
        for (id, input) in [
            ("stale", stale),
            ("invalid", invalid),
            ("origin", unsafe_origin),
        ] {
            assert!(
                store
                    .preview_configuration_adoption(&workspace, "owner", &request(id, input))
                    .await
                    .is_err()
            );
        }
        let adopt = request("plugin-config", value);
        let preview = store
            .preview_configuration_adoption(&workspace, "owner", &adopt)
            .await
            .unwrap();
        assert!(
            preview
                .state
                .contract
                .schema_bundle
                .source
                .contains("mode = String")
        );
        db.client.batch_execute("ALTER TABLE workspace_configuration_receipts ADD CONSTRAINT fixture_rollback CHECK(false)").await.unwrap();
        assert!(
            store
                .adopt_configuration(&workspace, "owner", &adopt)
                .await
                .is_err()
        );
        let refs = async || {
            db.client.query("SELECT kind,owner,artifact_digest FROM plugin_references WHERE workspace_id=$1 ORDER BY kind",&[&workspace]).await.unwrap().into_iter().map(|r|(r.get::<_,String>(0),r.get::<_,String>(1),r.get::<_,String>(2))).collect::<Vec<_>>()
        };
        assert_eq!(
            refs().await,
            vec![(
                "active".into(),
                "active-fixture".into(),
                artifact.artifact_digest.clone()
            )]
        );
        db.client
            .batch_execute(
                "ALTER TABLE workspace_configuration_receipts DROP CONSTRAINT fixture_rollback",
            )
            .await
            .unwrap();
        let (result, fresh) = store
            .adopt_configuration(&workspace, "owner", &adopt)
            .await
            .unwrap();
        assert!(fresh);
        assert_eq!(result.receipt.state, preview.state);
        assert_eq!(
            refs().await,
            vec![
                (
                    "active".into(),
                    "active-fixture".into(),
                    artifact.artifact_digest.clone()
                ),
                (
                    "config".into(),
                    "workspace-config".into(),
                    artifact.artifact_digest.clone()
                )
            ]
        );
        assert!(
            store
                .configuration_publication_state("owner", &result)
                .await
                .is_ok()
        );
        pg.stop();
    }
}
