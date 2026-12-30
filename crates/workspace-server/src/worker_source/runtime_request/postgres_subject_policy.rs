//! PostgreSQL storage for the existing Subject policy, enrollment and immutable
//! change receipts. Callers own native Subject existence/deletion admission and
//! must retain that native guard through settlement; a policy row cannot prove
//! native Subject existence or identify its current body.

use std::sync::{Arc, Mutex};

use feature_permissions::PermissionHost;
use server_api::authorization::{CurrentSubjectPolicy, SubjectPolicySource};
use server_api::subject_policy::{
    SubjectPermissionPolicyAction, SubjectPermissionPolicyMutation,
    SubjectPermissionPolicyMutationResponse,
};
use tokio_postgres::{Row, Transaction};

use super::{
    catalog::{HostFeaturePlacement, PostgresCatalog},
    membership::{can_access, workspace_access_in_transaction},
    subject_lifecycle::{LegacySubjectUse, require_unfenced_subject_use},
    unavailable,
    workspace_bootstrap::read_config,
};
use crate::{Error, Result, policy_config::AdoptedSubjectPolicy, subject_policy as policy};

// Pin owner and workspace activity for the full transaction. Writers serialize
// on the existing operation and Subject identities, not on all workspace work.
pub(super) async fn require_owner_writer(
    tx: &Transaction<'_>,
    workspace: &str,
    account: &str,
) -> Result<()> {
    if workspace.contains('\0') || account.contains('\0') {
        return Err(Error::WorkspacePermissionDenied(
            "Subject permission policy requires the active Workspace owner".into(),
        ));
    }
    if tx.query_opt(
        "SELECT 1 FROM workspaces WHERE workspace_id=$1 AND owner_account_id=$2 AND state='active' FOR SHARE",
        &[&workspace, &account],
    ).await.map_err(unavailable)?.is_none() {
        return Err(Error::WorkspacePermissionDenied(
            "Subject permission policy requires the active Workspace owner".into(),
        ));
    }
    Ok(())
}

// Transaction-local locks also order a later read against a server-side
// COMMIT that outlasted its caller. No new stored lock records are needed.
pub(super) async fn policy_lock(
    tx: &impl tokio_postgres::GenericClient,
    workspace: &str,
    subject: &str,
    shared: bool,
) -> Result<()> {
    server_api::authorization::validate_authorization_identifier(subject)
        .map_err(Error::InvalidInput)?;
    let sql = if shared {
        "SELECT pg_advisory_xact_lock_shared(hashtextextended(jsonb_build_array($1::text,$2::text)::text, 3678109058338411139))"
    } else {
        "SELECT pg_advisory_xact_lock(hashtextextended(jsonb_build_array($1::text,$2::text)::text, 3678109058338411139))"
    };
    tx.query_one(sql, &[&workspace, &subject])
        .await
        .map_err(unavailable)?;
    Ok(())
}

pub(super) async fn current(
    tx: &impl tokio_postgres::GenericClient,
    workspace: &str,
    subject: &str,
) -> Result<Option<CurrentSubjectPolicy>> {
    server_api::authorization::validate_authorization_identifier(subject)
        .map_err(Error::InvalidInput)?;
    require_unfenced_subject_use(tx, workspace, LegacySubjectUse::for_subject(subject)).await?;
    let raw: Option<String> = tx.query_opt(
        "SELECT policy_json FROM workspace_configuration_policies WHERE workspace_id=$1 AND subject_id=$2",
        &[&workspace, &subject],
    ).await.map_err(unavailable)?.map(|r| r.try_get(0)).transpose().map_err(unavailable)?;
    policy::decode_current(subject, raw.as_deref())
}

async fn state(
    tx: &Transaction<'_>,
    workspace: &str,
    subject: &str,
) -> Result<(Option<String>, Option<CurrentSubjectPolicy>)> {
    let current = current(tx, workspace, subject).await?;
    let change = match &current {
        Some(policy) => Some(policy.change_id.clone()),
        None => tx.query_opt(
            "SELECT change_id FROM subject_permission_tombstones WHERE workspace_id=$1 AND subject_id=$2",
            &[&workspace, &subject],
        ).await.map_err(unavailable)?.map(|r| r.try_get(0)).transpose().map_err(unavailable)?,
    };
    Ok((change, current))
}

async fn save(
    tx: &Transaction<'_>,
    workspace: &str,
    subject: &str,
    value: &CurrentSubjectPolicy,
) -> Result<()> {
    let raw = policy::json(&AdoptedSubjectPolicy::from_current(subject, value))?;
    tx.execute(
        "DELETE FROM subject_permission_tombstones WHERE workspace_id=$1 AND subject_id=$2",
        &[&workspace, &subject],
    )
    .await
    .map_err(unavailable)?;
    tx.execute(
        "INSERT INTO workspace_configuration_policies(workspace_id,subject_id,policy_json) VALUES($1,$2,$3)
         ON CONFLICT(workspace_id,subject_id) DO UPDATE SET policy_json=excluded.policy_json",
        &[&workspace, &subject, &raw],
    ).await.map_err(unavailable)?;
    Ok(())
}

pub(super) async fn configured_host(
    tx: &impl tokio_postgres::GenericClient,
    workspace: &str,
    host: &PermissionHost,
) -> Result<PermissionHost> {
    policy::configured_host_from_state(workspace, host, read_config(tx, workspace).await?)
}

// Keep the same live, verified declarations for policy editing and execution.
// A saved Plugin plan is not a replacement for the current declarations.
pub(super) async fn permission_registry(
    tx: &impl tokio_postgres::GenericClient,
    placement: &NativeSubjectPlacement,
    workspace: &str,
) -> Result<worker::feature::permissions::FeaturePermissionRegistry> {
    let mut registry = worker::feature::permissions::builtin_permission_registry(
        feature_permissions::WorkspaceId::parse(workspace).map_err(Error::InvalidInput)?,
    )
    .map_err(|error| Error::Config(error.to_string()))?;
    let root = placement.plugin_artifact_root();
    super::subject_plugin_read::read_permission_declarations(tx, &root, workspace)
        .await?
        .reconcile(&mut registry)?;
    Ok(registry)
}

pub(super) async fn view(
    tx: &Transaction<'_>,
    workspace: &str,
    subject: &str,
    host: &PermissionHost,
) -> Result<(Option<String>, Option<CurrentSubjectPolicy>, PermissionHost)> {
    lock_current_workspace(tx, workspace).await?;
    policy_lock(tx, workspace, subject, true).await?;
    let (change, current) = state(tx, workspace, subject).await?;
    Ok((change, current, configured_host(tx, workspace, host).await?))
}

async fn lock_current_workspace(tx: &Transaction<'_>, workspace: &str) -> Result<()> {
    if workspace.contains('\0') {
        return Err(Error::WorkspaceIdMismatch);
    }
    if tx
        .query_opt(
            "SELECT 1 FROM workspaces WHERE workspace_id=$1 AND state='active' FOR SHARE",
            &[&workspace],
        )
        .await
        .map_err(unavailable)?
        .is_none()
    {
        return Err(Error::WorkspaceIdMismatch);
    }
    Ok(())
}

pub(super) async fn continuous_policies(
    tx: &Transaction<'_>,
    workspace: &str,
    subject: &str,
    from: &str,
) -> Result<Vec<CurrentSubjectPolicy>> {
    lock_current_workspace(tx, workspace).await?;
    policy_lock(tx, workspace, subject, true).await?;
    let current = current(tx, workspace, subject).await?.ok_or_else(|| {
        Error::WorkspacePermissionDenied("Subject delegation authority is unset".into())
    })?;
    let history = if current.change_id != from {
        tx.query(
            "SELECT request_json,result_json FROM subject_permission_operations WHERE workspace_id=$1 AND subject_id=$2",
            &[&workspace, &subject],
        ).await.map_err(unavailable)?.into_iter().map(|r| Ok((r.try_get(0)?, r.try_get(1)?)))
        .collect::<std::result::Result<_, tokio_postgres::Error>>().map_err(unavailable)?
    } else {
        Vec::new()
    };
    policy::continuous_policies(subject, from, current, history)
}

/// Compare and replace, or remove. Keep the exact replay check before state
/// CAS (and before evaluating the currently configured shared Sets).
pub(super) async fn mutate(
    tx: &Transaction<'_>,
    workspace: &str,
    account: &str,
    subject: &str,
    request: &SubjectPermissionPolicyMutation,
    host: &PermissionHost,
) -> Result<(SubjectPermissionPolicyMutationResponse, bool)> {
    require_owner_writer(tx, workspace, account).await?;
    let request_json = policy::mutation_input(workspace, subject, request, host)?;
    // Operation IDs are unique Workspace-wide, including across Subjects.
    tx.query_one(
        "SELECT pg_advisory_xact_lock(hashtextextended(jsonb_build_array($1::text,$2::text)::text, 3678109058338411140))",
        &[&workspace, &request.operation_id],
    ).await.map_err(unavailable)?;
    policy_lock(tx, workspace, subject, false).await?;
    require_unfenced_subject_use(tx, workspace, LegacySubjectUse::for_subject(subject)).await?;
    let saved = tx.query_opt(
        "SELECT subject_id,account_id,request_json,result_json FROM subject_permission_operations WHERE workspace_id=$1 AND operation_id=$2",
        &[&workspace, &request.operation_id],
    ).await.map_err(unavailable)?;
    if let Some(saved) = saved {
        let read = |r: Row| Ok((r.try_get(0)?, r.try_get(1)?, r.try_get(2)?, r.try_get(3)?));
        return policy::replay_mutation(
            subject,
            account,
            &request_json,
            read(saved).map_err(unavailable)?,
        )
        .map(|receipt| (receipt, false));
    }
    let (observed, previous) = state(tx, workspace, subject).await?;
    policy::require_expected_change(&observed, request)?;
    let change_id = uuid::Uuid::new_v4().to_string();
    let had_policy = previous.is_some();
    let new = match &request.action {
        SubjectPermissionPolicyAction::Replace {
            execution,
            delegation,
        } => {
            let host = configured_host(tx, workspace, host).await?;
            let new =
                policy::replacement_policy(&change_id, execution, delegation, previous, &host)?;
            save(tx, workspace, subject, &new).await?;
            Some(new)
        }
        SubjectPermissionPolicyAction::Remove => {
            tx.execute(
                "DELETE FROM workspace_configuration_policies WHERE workspace_id=$1 AND subject_id=$2",
                &[&workspace, &subject],
            ).await.map_err(unavailable)?;
            tx.execute(
                "INSERT INTO subject_permission_tombstones(workspace_id,subject_id,change_id) VALUES($1,$2,$3)
                 ON CONFLICT(workspace_id,subject_id) DO UPDATE SET change_id=excluded.change_id",
                &[&workspace, &subject, &change_id],
            ).await.map_err(unavailable)?;
            None
        }
    };
    let response = SubjectPermissionPolicyMutationResponse {
        change_id: Some(change_id),
        policy: new,
    };
    tx.execute(
        "INSERT INTO subject_permission_operations(workspace_id,operation_id,subject_id,account_id,request_json,result_json) VALUES($1,$2,$3,$4,$5,$6)",
        &[&workspace, &request.operation_id, &subject, &account, &request_json, &policy::json(&response)?],
    ).await.map_err(unavailable)?;
    let changed = had_policy || response.policy.is_some();
    Ok((response, changed))
}

/// Consume only the existing enrollment evidence obtained from the pinned
/// native Subject store. An explicit decision always beats creation defaults.
pub(super) async fn enroll(
    tx: &Transaction<'_>,
    workspace: &str,
    account: &str,
    subject: &str,
    source: &SubjectPolicySource,
    host: &PermissionHost,
) -> Result<Option<CurrentSubjectPolicy>> {
    require_owner_writer(tx, workspace, account).await?;
    policy::require_host(workspace, host)?;
    policy_lock(tx, workspace, subject, false).await?;
    let previous = current(tx, workspace, subject).await?;
    let source_json = policy::json(source)?;
    if let Some(row) = tx.query_opt(
        "SELECT source_json FROM subject_permission_enrollments WHERE workspace_id=$1 AND subject_id=$2",
        &[&workspace, &subject],
    ).await.map_err(unavailable)? {
        policy::check_enrollment_source(row.try_get(0).map_err(unavailable)?, &source_json)?;
        return Ok(previous);
    }
    let decided: bool = tx.query_one(
        "SELECT EXISTS(SELECT 1 FROM subject_permission_tombstones WHERE workspace_id=$1 AND subject_id=$2)
             OR EXISTS(SELECT 1 FROM subject_permission_operations WHERE workspace_id=$1 AND subject_id=$2)",
        &[&workspace, &subject],
    ).await.map_err(unavailable)?.try_get(0).map_err(unavailable)?;
    let selected = if previous.is_some() || decided {
        previous
    } else {
        let new = policy::enrollment_policy(subject, source)?;
        let host = configured_host(tx, workspace, host).await?;
        policy::validate_policy(&host, &new)?;
        save(tx, workspace, subject, &new).await?;
        Some(new)
    };
    tx.execute(
        "INSERT INTO subject_permission_enrollments(workspace_id,subject_id,source_json) VALUES($1,$2,$3)",
        &[&workspace, &subject, &source_json],
    ).await.map_err(unavailable)?;
    Ok(selected)
}

/// Open Subjects from the Host's bound Workspace FeatureStorage. There is no
/// second Subject store, and neither Drive registration nor blob paths apply.
pub(super) struct NativeSubjectPlacement {
    host: Arc<HostFeaturePlacement>,
    registration: Mutex<Option<crate::RegisteredFeature>>,
}

impl NativeSubjectPlacement {
    pub(super) fn new(host: Arc<HostFeaturePlacement>) -> Self {
        Self {
            host,
            registration: Mutex::new(None),
        }
    }

    pub(super) fn open(&self, workspace: &str) -> Result<subjektiv::SubjektivStore> {
        subjektiv::SubjektivStore::from_database(self.database(workspace)?)
            .map_err(crate::server::subjektiv_store_error)
    }

    pub(super) fn database(&self, workspace: &str) -> Result<feature_storage::FeatureDatabase> {
        self.host.verify_directories()?;
        let scope = self.host.workspace_storage(workspace)?;
        let registration = {
            let mut saved = self
                .registration
                .lock()
                .map_err(|_| Error::DbExecutorUnavailable)?;
            match saved.as_ref() {
                Some(registration) => registration.clone(),
                None => {
                    let registration = subjektiv::SubjektivStore::register(&scope)
                        .map_err(crate::server::subjektiv_store_error)?;
                    *saved = Some(registration.clone());
                    registration
                }
            }
        };
        scope.open(&registration).map_err(Error::from)
    }

    pub(super) fn host_placement(&self) -> Arc<HostFeaturePlacement> {
        self.host.clone()
    }

    pub(super) fn plugin_artifact_root(&self) -> std::path::PathBuf {
        crate::server::ServerConfig::server_data_root_for_data_dir(self.host_data_root())
            .join("plugin-artifacts")
    }

    pub(super) fn host_data_root(&self) -> &std::path::Path {
        self.host.root()
    }

    pub(super) fn executor(&self) -> Result<crate::db_executor::DbExecutor> {
        self.host.executor()
    }

    // Hold the native writer through catalog admission. Nested reads use a
    // separate query-only connection as on the attached Drive path.
    pub(super) fn with_writer_fence<T>(
        &self,
        workspace: &str,
        action: impl FnOnce(&subjektiv::SubjektivStore) -> Result<T>,
    ) -> Result<T> {
        let database = self.database(workspace)?;
        subjektiv::SubjektivStore::from_database(database.clone())
            .map_err(crate::server::subjektiv_store_error)?;
        let reader = subjektiv::SubjektivStore::from_database(database.query_reader()?)
            .map_err(crate::server::subjektiv_store_error)?;
        let _authority = database.writer_fence()?;
        action(&reader)
    }
}

impl PostgresCatalog {
    /// Same Subject existence/deletion guard as the SQLite backend. Membership
    /// is re-read after native admission and held through view construction.
    pub(crate) async fn subject_policy_view(
        self: &std::sync::Arc<Self>,
        workspace: String,
        subject: String,
        actor: server_api::RequestActor,
    ) -> Result<server_api::subject_policy::SubjectPermissionPolicyResponse> {
        fn denied() -> Error {
            Error::WorkspacePermissionDenied("Workspace membership required".into())
        }
        if workspace.contains('\0') {
            return Err(Error::WorkspaceIdMismatch);
        }
        // Avoid provisioning or probing any native store for ineligible callers.
        if !self
            .pool()
            .transact(async |tx| can_access(tx, &workspace, &actor.account_id).await)
            .await?
        {
            return Err(denied());
        }
        let executor = self
            .native_subjects
            .as_ref()
            .ok_or(Error::DbExecutorUnavailable)?
            .host
            .executor()?;
        let catalog = self.clone();
        let runtime = tokio::runtime::Handle::current();
        executor.run(move || {
            let placement = catalog.native_subjects.as_ref().ok_or(Error::DbExecutorUnavailable)?;
            let native = placement.open(&workspace)?;
            let identity = native.database_identity().map_err(crate::server::subjektiv_store_error)?;
            native.with_permission_authority_guard(&identity, |authority| {
                // The ordinary Workspace authority check below still denies on
                // loss of membership while waiting on native admission.
                let subject_exists = authority.require_subject(&subject).map_err(crate::server::subjektiv_store_error);
                Ok(runtime.block_on(catalog.pool().transact(async |tx| {
                    if !workspace_access_in_transaction(tx, &workspace, &actor.account_id).await? {
                        return Err(denied());
                    }
                    subject_exists?;
                    let can_manage: bool = tx.query_one(
                        "SELECT owner_account_id=$2 FROM workspaces WHERE workspace_id=$1 FOR SHARE",
                        &[&workspace, &actor.account_id],
                    ).await.map_err(unavailable)?.try_get(0).map_err(unavailable)?;
                    let registry = permission_registry(tx, placement, &workspace).await?;
                    let (change, current, host) = view(tx, &workspace, &subject, registry.host()).await?;
                    Ok(policy::view_response(change, current, can_manage, &host))
                })))
            }).map_err(crate::server::subjektiv_store_error)?
        }).await
    }

    pub(crate) async fn set_subject_policy(
        self: &Arc<Self>,
        workspace: &str,
        subject: &str,
        actor: server_api::RequestActor,
        request: SubjectPermissionPolicyMutation,
    ) -> Result<(SubjectPermissionPolicyMutationResponse, bool)> {
        let account = actor.account_id;
        // Untrusted callers don't provision or probe native storage.
        self.pool()
            .transact(async |tx| require_owner_writer(tx, workspace, &account).await)
            .await?;
        let executor = self
            .native_subjects
            .as_ref()
            .ok_or(Error::DbExecutorUnavailable)?
            .executor()?;
        let workspace = workspace.to_owned();
        let subject = subject.to_owned();
        let runtime = tokio::runtime::Handle::current();
        let catalog = self.clone();
        executor
            .run(move || {
                let placement = catalog
                    .native_subjects
                    .as_ref()
                    .ok_or(Error::DbExecutorUnavailable)?;
                let native = placement.open(&workspace)?;
                let identity = native
                    .database_identity()
                    .map_err(crate::server::subjektiv_store_error)?;
                native
                    .with_permission_authority_guard(&identity, |authority| {
                        let exists = authority
                            .require_subject(&subject)
                            .map_err(crate::server::subjektiv_store_error);
                        // Subject Drive effects reserve the same native writer
                        // before their Drive transaction. The shared Workspace
                        // lifecycle lease cannot be upgraded to the exclusive
                        // lease used by account-wide revocation. The PG policy
                        // lock fences a COMMIT that outlives this reservation.
                        Ok(runtime.block_on(catalog.pool().transact(async |tx| {
                            require_owner_writer(tx, &workspace, &account).await?;
                            exists?;
                            catalog.require_drive_writer(tx).await?;
                            let registry = permission_registry(tx, placement, &workspace).await?;
                            mutate(
                                tx,
                                &workspace,
                                &account,
                                &subject,
                                &request,
                                registry.host(),
                            )
                            .await
                        })))
                    })
                    .map_err(crate::server::subjektiv_store_error)?
            })
            .await
    }

    /// Post-commit targets for the old best-effort interruption. Database
    /// admission, not Runtime cancellation, orders revocation against effects.
    pub(crate) async fn subject_policy_interruption_targets(
        self: &Arc<Self>,
        workspace: &str,
        subject: &str,
    ) -> Result<std::collections::BTreeSet<(String, String)>> {
        let placement = self
            .native_subjects
            .as_ref()
            .ok_or(Error::DbExecutorUnavailable)?;
        let catalog = self.clone();
        let workspace = workspace.to_owned();
        let subject = subject.to_owned();
        let runtime = tokio::runtime::Handle::current();
        placement.executor()?.run(move || {
            let native = catalog.native_subjects.as_ref().ok_or(Error::DbExecutorUnavailable)?.open(&workspace)?;
            let mut workers: std::collections::BTreeSet<_> = native.list_subject_worker_execution_grants(&subject)
                .map_err(crate::server::subjektiv_store_error)?.into_iter()
                .map(|grant| (grant.runtime_id, grant.worker_id)).collect();
            let key = crate::subjektiv::subject_worker_singleton_key(&subject).map_err(crate::server::subjektiv_store_error)?;
            if let Some(body) = runtime.block_on(catalog.pool().transact(async |tx| {
                tx.query_opt("SELECT runtime_id,worker_id FROM worker_singleton_owners WHERE workspace_id=$1 AND singleton_key=$2", &[&workspace, &key])
                    .await.map_err(unavailable)?.map(|row| Ok((row.try_get(0)?, row.try_get(1)?)))
                    .transpose().map_err(unavailable)
            }))? {
                workers.insert(body);
            }
            Ok(workers)
        }).await
    }
}

#[cfg(test)]
#[path = "postgres_subject_policy_tests.rs"]
mod tests;

fn ticket_reference<'a>(
    workspace: &str,
    resource: &'a server_api::authorization::PermissionResource,
) -> Option<&'a str> {
    match resource {
        server_api::authorization::PermissionResource::Ticket {
            workspace_id,
            ticket_id,
        } if workspace_id == workspace => Some(ticket_id),
        _ => None,
    }
}

pub(super) fn same_ticket(
    workspace: &str,
    aliases: &std::collections::HashMap<String, String>,
    granted: &server_api::authorization::PermissionResource,
    requested: &server_api::authorization::PermissionResource,
) -> bool {
    let granted = ticket_reference(workspace, granted).and_then(|id| aliases.get(id));
    let requested = ticket_reference(workspace, requested).and_then(|id| aliases.get(id));
    granted.is_some() && granted == requested
}

pub(super) async fn ticket_ceiling_aliases(
    tx: &impl tokio_postgres::GenericClient,
    workspace: &str,
    scopes: &[server_api::authorization::ScopedPermission],
    ceiling: &[server_api::authorization::ScopedPermission],
) -> Result<std::collections::HashMap<String, String>> {
    let references = |scope: &server_api::authorization::ScopedPermission| {
        ticket_reference(workspace, &scope.resource).map(str::to_owned)
    };
    let mut needed: Vec<_> = scopes.iter().filter_map(references).collect();
    if needed.is_empty() {
        return Ok(std::collections::HashMap::new());
    }
    needed.extend(ceiling.iter().filter_map(references));
    needed.sort_unstable();
    needed.dedup();
    // Mixed legacy grants can carry Ticket scopes. Resolve only identity
    // metadata, with ordinary aliases taking precedence over old O-keys.
    let rows = tx.query(
        "SELECT reference, min(candidate.ticket_id) FROM unnest($2::text[]) AS refs(reference)
         CROSS JOIN LATERAL (
           WITH ordinary AS (
             SELECT ticket_id FROM typed_tickets WHERE workspace_id=$1 AND (ticket_id=reference OR slug=reference)
             UNION SELECT resource_id FROM workspace_resource_keys
               WHERE workspace_id=$1 AND resource_kind='ticket' AND resource_key=reference
           )
           SELECT ticket_id FROM ordinary
           UNION ALL SELECT ticket_id FROM ticket_objective_origins
             WHERE workspace_id=$1 AND resource_key=reference AND NOT EXISTS (SELECT 1 FROM ordinary)
         ) candidate GROUP BY reference HAVING count(*)=1",
        &[&workspace, &needed],
    )
    .await
    .map_err(unavailable)?;
    rows.into_iter()
        .map(|row| Ok((row.try_get(0)?, row.try_get(1)?)))
        .collect::<std::result::Result<_, tokio_postgres::Error>>()
        .map_err(unavailable)
}
