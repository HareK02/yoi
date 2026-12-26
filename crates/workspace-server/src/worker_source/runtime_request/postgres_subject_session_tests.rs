//! Isolated PostgreSQL/Subject storage and signed Memory producer tests.
#![cfg(feature = "postgres-catalog-validation")]

use std::{sync::Arc, time::Duration};

use axum::{http::StatusCode, response::IntoResponse};
use feature_permissions::{
    NamespaceId, NamespacePermissions, PermissionAssignment, PermissionKey, PermissionReference,
    WorkspaceId,
};
use server_api::{
    SubjektivRecordSessionRequest, WorkspaceCreateRequest,
    subject_policy::{SubjectPermissionPolicyAction, SubjectPermissionPolicyMutation},
};
use subjektiv::{SubjectRole, journal::JournalHostContext, subject_worker_singleton_key};
use tokio::time::{sleep, timeout};
use tokio_postgres::{Client, Config, config::Host};
use uuid::Uuid;
use worker_runtime::identity::RuntimeWorkerRef;

use super::{
    PgSession,
    catalog::{CatalogEndpoint, OpenCatalog, PostgresCatalog},
    subject_lifecycle::{lock_subject_publication, subject_release_pending},
    subject_policy::{mutate, policy_lock},
    worker_lifecycle::lock_worker_authority,
};
use crate::{
    Error,
    store::WorkerSingletonLease,
    worker_source::{
        VerifiedRuntimeRequestSource, runtime_request::postgres_tests::pg_fixture::PgFixture,
    },
    workspace_signing_identity::InMemoryWorkspaceSigningMaterialStore,
};

pub(super) const OWNER: &str = "subject-session-owner";
pub(super) const RUNTIME: &str = "fixture-runtime";
const BINDING: &str = "fixture-binding";
const LIMIT: Duration = Duration::from_secs(5);

pub(super) fn endpoint(config: &Config) -> CatalogEndpoint<'_> {
    let [Host::Unix(socket_dir)] = config.get_hosts() else {
        panic!("fixture requires a private local socket");
    };
    CatalogEndpoint {
        socket_dir,
        port: config.get_ports()[0],
        database: config.get_dbname().unwrap(),
        user: config.get_user().unwrap(),
        catalog_id: Uuid::from_u128(314159),
    }
}

async fn catalog(config: &Config) -> (PostgresCatalog, String, PgSession) {
    catalog_with_signers(
        config,
        Arc::new(InMemoryWorkspaceSigningMaterialStore::default()),
    )
    .await
}

pub(super) async fn catalog_with_signers(
    config: &Config,
    signers: Arc<dyn crate::workspace_signing_identity::WorkspaceSigningMaterialStore>,
) -> (PostgresCatalog, String, PgSession) {
    let catalog = PostgresCatalog::open(endpoint(config), OpenCatalog::InitializeEmpty)
        .await
        .unwrap();
    let db = PgSession::connect(config).await.unwrap();
    db.client
        .batch_execute(
            "SET search_path = yoi_catalog,pg_temp;
             INSERT INTO accounts VALUES
                ('subject-session-owner','user','test-owner','Owner','1','1');
             INSERT INTO users VALUES
                ('fixture-user','subject-session-owner','test-owner','Owner','1','1');",
        )
        .await
        .unwrap();
    let workspace = catalog
        .create_workspace(
            WorkspaceCreateRequest {
                display_name: "Subject session fixture".into(),
                operation_key: "fixture-workspace".into(),
                repository: None,
            },
            OWNER.into(),
            signers,
        )
        .await
        .unwrap()
        .workspace
        .workspace_id;
    // This fixture starts at the already-verified source boundary. The current
    // binding identity is still checked by the product store on every effect.
    db.client
        .execute(
            "INSERT INTO workspace_runtime_bindings
           (workspace_id,runtime_id,display_name,base_url,public_key,public_key_fingerprint,
            binding_id,authentication_mode,created_at,updated_at)
         VALUES ($1,$2,'Test Runtime','http://fixture.invalid','unused','fixture-key',
                 $3,'workspace_identity','1','1')",
            &[&workspace, &RUNTIME, &BINDING],
        )
        .await
        .unwrap();
    (catalog, workspace, db)
}

pub(super) async fn seed_body(
    db: &Client,
    workspace: &str,
    subject: &str,
    worker: &str,
    state: &str,
) -> WorkerSingletonLease {
    let key = subject_worker_singleton_key(subject).unwrap();
    db.execute(
        "INSERT INTO worker_create_reservations
           (workspace_id,allocation_key,worker_id,runtime_id,create_fingerprint,state,
            created_at,updated_at,singleton_key,singleton_generation)
         VALUES ($1,$2,$2,$3,'fixture-create',$4,'1','1',$5,1)",
        &[&workspace, &worker, &RUNTIME, &state, &key],
    )
    .await
    .unwrap();
    db.execute(
        "INSERT INTO worker_singleton_owners
           (workspace_id,singleton_key,runtime_id,worker_id,generation,created_at,updated_at)
         VALUES ($1,$2,$3,$4,1,'1','1')",
        &[&workspace, &key, &RUNTIME, &worker],
    )
    .await
    .unwrap();
    WorkerSingletonLease {
        key,
        generation: 1,
        worker: RuntimeWorkerRef::new(RUNTIME, worker),
    }
}

async fn allow_record(catalog: &PostgresCatalog, workspace: &str, subject: &str) {
    let registry = worker::feature::permissions::builtin_permission_registry(
        WorkspaceId::parse(workspace).unwrap(),
    )
    .unwrap();
    let request = SubjectPermissionPolicyMutation {
        operation_id: "allow-record".into(),
        expected_change_id: None,
        action: SubjectPermissionPolicyAction::Replace {
            execution: PermissionAssignment {
                grants: vec![PermissionReference::Namespace(NamespacePermissions {
                    namespace: NamespaceId::parse("session").unwrap(),
                    keys: vec![PermissionKey::parse("session.record").unwrap()],
                })],
                ..Default::default()
            },
            delegation: PermissionAssignment::default(),
        },
    };
    catalog
        .pool()
        .transact(async |tx| mutate(tx, workspace, OWNER, subject, &request, registry.host()).await)
        .await
        .unwrap();
}

fn source(lease: &WorkerSingletonLease, binding: &str) -> VerifiedRuntimeRequestSource {
    VerifiedRuntimeRequestSource {
        runtime_id: lease.worker.runtime_id.clone(),
        worker_id: Some(lease.worker.worker_id.clone()),
        authentication_binding_id: binding.into(),
        token_id_hash: None,
    }
}

fn request(session: &str, create_if_missing: bool) -> SubjektivRecordSessionRequest {
    SubjektivRecordSessionRequest {
        session_id: session.into(),
        create_if_missing,
    }
}

async fn pending(catalog: &PostgresCatalog, workspace: &str, worker: &RuntimeWorkerRef) -> bool {
    catalog
        .pool()
        .transact(async |tx| {
            lock_worker_authority(tx, workspace, &worker.worker_id).await?;
            subject_release_pending(tx, workspace, worker).await
        })
        .await
        .unwrap()
}

struct Gate {
    db: PgSession,
    pid: i32,
}

impl Gate {
    async fn begin(config: &Config) -> Self {
        let db = PgSession::connect(config).await.unwrap();
        db.client.batch_execute("BEGIN").await.unwrap();
        let pid = db
            .client
            .query_one("SELECT pg_backend_pid()", &[])
            .await
            .unwrap()
            .get(0);
        Self { db, pid }
    }

    async fn release(self) {
        self.db.client.batch_execute("ROLLBACK").await.unwrap();
    }
}

async fn wait_for_advisory_waiter(observer: &Client, blocker: i32, mode: &str, stage: &str) {
    timeout(LIMIT, async {
        loop {
            let waiting: bool = observer
                .query_one(
                    "SELECT EXISTS (SELECT 1 FROM pg_locks
                   WHERE locktype='advisory' AND NOT granted AND mode=$2
                     AND $1=ANY(pg_blocking_pids(pid)))",
                    &[&blocker, &mode],
                )
                .await
                .unwrap()
                .get(0);
            if waiting {
                break;
            }
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("did not observe the expected PostgreSQL wait at {stage}"));
}

// Queue an exclusive policy lock *behind* the already-observed admission
// reader. The next reader can't overtake it. This advances exactly one stage
// without adding a test hook to publication or relying on scheduler timing.
async fn advance_policy_gate(
    config: &Config,
    observer: &Client,
    held: Gate,
    workspace: &str,
    subject: &str,
) -> Gate {
    let next = Gate::begin(config).await;
    let (lock, ()) = tokio::join!(
        timeout(
            LIMIT,
            policy_lock(&next.db.client, workspace, subject, false)
        ),
        async {
            wait_for_advisory_waiter(observer, held.pid, "ExclusiveLock", "next policy gate").await;
            held.release().await;
        },
    );
    lock.unwrap().unwrap();
    next
}

async fn publication_holder(observer: &Client, workspace: &str, key: &str) -> Option<i32> {
    observer
        .query_opt(
            "WITH publication AS (
           SELECT hashtextextended(jsonb_build_array('yoi-subject-publication'::text,
                                     $1::text,$2::text)::text,0) AS key
         )
         SELECT pid FROM pg_locks, publication
           WHERE locktype='advisory' AND objsubid=1 AND granted AND mode='ExclusiveLock'
             AND classid::bigint=((key >> 32) & 4294967295::bigint)
             AND objid::bigint=(key & 4294967295::bigint)",
            &[&workspace, &key],
        )
        .await
        .unwrap()
        .map(|row| row.get(0))
}

#[tokio::test]
#[ignore = "requires the pinned PostgreSQL 17 distribution; run via nix shell .#postgresql-test"]
async fn subject_session_holds_exact_publication_gate_through_native_journal_binding() {
    let mut pg = PgFixture::start().await;
    let config = pg.config();
    let (mut catalog, workspace, observer) = catalog(&config).await;
    let db = &observer.client;
    let data = tempfile::tempdir().unwrap();
    let root = data.path().canonicalize().unwrap();
    std::fs::create_dir_all(root.join("server/feature-storage")).unwrap();
    catalog
        .bind_drive_storage(Some(root.clone()), true)
        .await
        .unwrap();
    let native = catalog
        .native_subjects
        .as_ref()
        .unwrap()
        .open(&workspace)
        .unwrap();
    // The paused native transaction owns its connection. Observe committed
    // prior stages through a separate, read-only connection to the same store.
    let db_path = crate::server::ServerConfig::server_database_path_for_data_dir(root);
    let storage = crate::FeatureStorage::for_server_database(&db_path).unwrap();
    let scope = storage.workspace(&workspace).unwrap();
    let registration = subjektiv::SubjektivStore::register(&scope).unwrap();
    let reader = subjektiv::SubjektivStore::from_database(
        scope.open(&registration).unwrap().query_reader().unwrap(),
    )
    .unwrap();
    let subject = native
        .create_subject(SubjectRole::new("Publication fixture").unwrap())
        .unwrap()
        .id;
    let other = native
        .create_subject(SubjectRole::new("Unrelated fixture").unwrap())
        .unwrap()
        .id;
    let body = seed_body(db, &workspace, &subject, "publisher", "reserved").await;
    let unrelated = seed_body(db, &workspace, &other, "unrelated", "reserved").await;
    let catalog = Arc::new(catalog);

    let denied = catalog
        .record_subject_session(
            workspace.clone(),
            source(&body, BINDING),
            request("without-policy", true),
        )
        .await
        .unwrap_err();
    assert_eq!(denied.into_response().status(), StatusCode::FORBIDDEN);
    allow_record(&catalog, &workspace, &subject).await;
    let denied = catalog
        .record_subject_session(
            workspace.clone(),
            source(&body, "previous-binding"),
            request("stale-source", true),
        )
        .await
        .unwrap_err();
    assert_eq!(denied.into_response().status(), StatusCode::FORBIDDEN);
    for session in ["without-policy", "stale-source"] {
        assert!(native.session_attribution(session).unwrap().is_none());
    }
    assert!(
        native
            .journal_body_is_unpublished(&subject, RUNTIME, &body.worker.worker_id)
            .unwrap()
    );

    let mut gate = Gate::begin(&config).await;
    policy_lock(&gate.db.client, &workspace, &subject, false)
        .await
        .unwrap();
    let record = tokio::spawn({
        let (catalog, workspace, source) =
            (catalog.clone(), workspace.clone(), source(&body, BINDING));
        async move {
            catalog
                .record_subject_session(workspace, source, request("native-session", true))
                .await
        }
    });
    wait_for_advisory_waiter(db, gate.pid, "ShareLock", "publication precheck").await;
    let publisher = publication_holder(db, &workspace, &body.key)
        .await
        .expect("exact Subject publication gate");
    for stage in [
        "attribution write",
        "writer claim",
        "Journal Session binding",
    ] {
        gate = advance_policy_gate(&config, db, gate, &workspace, &subject).await;
        wait_for_advisory_waiter(db, gate.pid, "ShareLock", stage).await;
        assert_eq!(
            publication_holder(db, &workspace, &body.key).await,
            Some(publisher),
            "publication fence changed before {stage}"
        );
    }
    let attr = reader
        .session_attribution("native-session")
        .unwrap()
        .expect("attribution committed before Journal Session binding");
    assert_eq!(attr.subject_id, subject);
    assert_eq!(attr.runtime_id, RUNTIME);
    assert_eq!(attr.worker_id, body.worker.worker_id);
    assert!(
        JournalHostContext::validated_session(&reader, attr.clone())
            .unwrap()
            .writer_binding_id()
            .is_none()
    );

    let release = tokio::spawn({
        let (catalog, workspace, body) = (catalog.clone(), workspace.clone(), body.clone());
        async move {
            catalog
                .reserve_subject_release(&workspace, &body, BINDING, "release-body")
                .await
        }
    });
    wait_for_advisory_waiter(db, publisher, "ExclusiveLock", "same Subject release").await;
    timeout(
        LIMIT,
        catalog.reserve_subject_release(&workspace, &unrelated, BINDING, "release-other"),
    )
    .await
    .expect("different Subject must not wait for publication")
    .unwrap();
    assert!(pending(&catalog, &workspace, &unrelated.worker).await);

    gate.release().await;
    let recorded = timeout(LIMIT, record).await.unwrap().unwrap().unwrap();
    assert_eq!(recorded.subject_id, subject);
    assert_eq!(recorded.session_id, "native-session");
    assert!(
        JournalHostContext::validated_session(&native, attr)
            .unwrap()
            .writer_binding_id()
            .is_some()
    );
    timeout(LIMIT, release).await.unwrap().unwrap().unwrap();
    assert!(pending(&catalog, &workspace, &body.worker).await);

    let denied = catalog
        .record_subject_session(
            workspace.clone(),
            source(&body, BINDING),
            request("during-release", true),
        )
        .await
        .unwrap_err();
    assert_eq!(denied.into_response().status(), StatusCode::CONFLICT);
    assert!(
        native
            .session_attribution("during-release")
            .unwrap()
            .is_none()
    );
    assert!(matches!(
        catalog
            .cancel_subject_release(&workspace, &body, "different-binding", "release-body")
            .await,
        Err(Error::RepositoryConflict(_))
    ));
    assert!(pending(&catalog, &workspace, &body.worker).await);
    catalog
        .cancel_subject_release(&workspace, &body, BINDING, "release-body")
        .await
        .unwrap();
    assert!(!pending(&catalog, &workspace, &body.worker).await);
    assert!(pending(&catalog, &workspace, &unrelated.worker).await);
    assert!(matches!(
        catalog
            .reserve_subject_release(&workspace, &body, BINDING, "release-body")
            .await,
        Err(Error::RepositoryConflict(_))
    ));
    assert_eq!(
        catalog
            .record_subject_session(
                workspace.clone(),
                source(&body, BINDING),
                request("native-session", false)
            )
            .await
            .unwrap(),
        recorded
    );
    pg.stop();
}

#[tokio::test]
#[ignore = "requires the pinned PostgreSQL 17 distribution; run via nix shell .#postgresql-test"]
async fn subject_create_recovery_waits_for_publication_and_only_pending_intent_fences() {
    let mut pg = PgFixture::start().await;
    let config = pg.config();
    let (catalog, workspace, observer) = catalog(&config).await;
    let db = &observer.client;
    let body = seed_body(
        db,
        &workspace,
        "recoverable-subject",
        "failed-worker",
        "removed",
    )
    .await;
    let unrelated = seed_body(
        db,
        &workspace,
        "other-subject",
        "other-failed-worker",
        "removed",
    )
    .await;
    let catalog = Arc::new(catalog);
    assert!(!pending(&catalog, &workspace, &body.worker).await);
    let gate = Gate::begin(&config).await;
    lock_subject_publication(&gate.db.client, &workspace, &body.key)
        .await
        .unwrap();
    let recovery = tokio::spawn({
        let (catalog, workspace, body) = (catalog.clone(), workspace.clone(), body.clone());
        async move {
            catalog
                .prepare_subject_create_recovery(&workspace, &body, "recover-body")
                .await
        }
    });
    wait_for_advisory_waiter(db, gate.pid, "ExclusiveLock", "same Subject recovery").await;
    assert!(!pending(&catalog, &workspace, &body.worker).await);
    timeout(
        LIMIT,
        catalog.prepare_subject_create_recovery(&workspace, &unrelated, "recover-other"),
    )
    .await
    .expect("different Subject recovery must not wait")
    .unwrap();
    assert!(pending(&catalog, &workspace, &unrelated.worker).await);
    gate.release().await;
    let fingerprint = timeout(LIMIT, recovery).await.unwrap().unwrap().unwrap();
    assert_eq!(fingerprint, "fixture-create");
    assert!(pending(&catalog, &workspace, &body.worker).await);
    let other_runtime = RuntimeWorkerRef::new("other-runtime", &body.worker.worker_id);
    assert!(!pending(&catalog, &workspace, &other_runtime).await);
    assert!(matches!(
        catalog
            .complete_subject_create_recovery(
                &workspace,
                &body,
                "recover-body",
                "wrong-fingerprint"
            )
            .await,
        Err(Error::RepositoryConflict(_))
    ));
    assert!(pending(&catalog, &workspace, &body.worker).await);
    catalog
        .complete_subject_create_recovery(&workspace, &body, "recover-body", &fingerprint)
        .await
        .unwrap();
    assert!(!pending(&catalog, &workspace, &body.worker).await);
    assert!(pending(&catalog, &workspace, &unrelated.worker).await);
    pg.stop();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires the private PostgreSQL 17 fixture"]
async fn saved_scoped_child_drive_uses_current_policy_and_frozen_scope() {
    use server_api::{
        ActorAuthMethod, RequestActor, ServerRuntimeSource,
        authorization::{
            CurrentSubjectPolicy, OperationAuthorizationRequest, PermissionResource,
            ScopedPermission, SubjectPermissionsUpdate, WorkerExecutionGrant,
        },
    };
    use workspace_drive::{Mutation, NodeId, RequestStatus};

    let mut pg = PgFixture::start().await;
    let config = pg.config();
    let (mut catalog, workspace, observer) = catalog(&config).await;
    let data = tempfile::tempdir().unwrap();
    let root = data.path().canonicalize().unwrap();
    std::fs::create_dir_all(root.join("server/feature-storage")).unwrap();
    catalog
        .bind_drive_storage(Some(root.clone()), true)
        .await
        .unwrap();
    let catalog = Arc::new(catalog);
    let owner = RequestActor {
        account_id: OWNER.into(),
        user_id: "fixture-user".into(),
        handle: "test-owner".into(),
        display_name: "Owner".into(),
        auth_method: ActorAuthMethod::ApiToken,
    };
    let owner_drive = catalog
        .open_authorized_drive(&workspace, &owner)
        .await
        .unwrap();
    let folder = |parent, name: &str| Mutation::CreateFolder {
        parent,
        name: name.into(),
    };
    let (allowed, other, file) = tokio::task::spawn_blocking({
        let drive = owner_drive.clone();
        move || {
            let root = drive.root().unwrap().id;
            let allowed = drive
                .mutate("allowed-parent", "owner", folder(root, "allowed-parent"))
                .unwrap()
                .node
                .id;
            let other = drive
                .mutate("other-parent", "owner", folder(root, "other-parent"))
                .unwrap()
                .node
                .id;
            let file = drive
                .mutate(
                    "existing-file",
                    "owner",
                    Mutation::CreateFile {
                        parent: allowed,
                        name: "existing.txt".into(),
                        content_type: "text/plain".into(),
                        bytes: b"existing content".to_vec(),
                    },
                )
                .unwrap();
            (allowed, other, file)
        }
    })
    .await
    .unwrap();
    assert_ne!(allowed, other);

    // Like the HTTP mutation path, the target is the actual parent node, not
    // the Workspace or the eventual child. Only the parent ID differs below.
    let target = |parent: NodeId| OperationAuthorizationRequest {
        operation: "drive.create_folder".into(),
        resource: PermissionResource::DriveEntry {
            workspace_id: workspace.clone(),
            node_id: parent.get().to_string(),
        },
    };
    let permitted = target(allowed);
    let scope = ScopedPermission {
        operation: permitted.operation,
        resource: permitted.resource,
    };
    let native = catalog
        .native_subjects
        .as_ref()
        .unwrap()
        .open(&workspace)
        .unwrap();
    let subject = native
        .create_subject(SubjectRole::new("Saved scoped fixture").unwrap())
        .unwrap()
        .id;
    let body = seed_body(
        &observer.client,
        &workspace,
        &subject,
        "legacy-body",
        "created",
    )
    .await;
    let prior_change = native
        .current_subject_policy(&subject)
        .unwrap()
        .map(|policy| policy.change_id);
    let old_policy = native
        .set_subject_permissions(
            &subject,
            &SubjectPermissionsUpdate {
                operation_id: "old-policy".into(),
                expected_change_id: prior_change,
                execution: vec![],
                delegation: vec![scope.clone()],
            },
        )
        .unwrap();
    let policy = CurrentSubjectPolicy::from_legacy(old_policy).unwrap();
    let stored = crate::policy_config::AdoptedSubjectPolicy::from_current(&subject, &policy);
    // Seed the shared side of the cutover with the retained identity. Issue the
    // native grant below through the old writer, not a PG or Drive audit row.
    observer
        .client
        .execute(
            "INSERT INTO workspace_configuration_policies VALUES ($1,$2,$3)",
            &[
                &workspace,
                &subject,
                &serde_json::to_string(&stored).unwrap(),
            ],
        )
        .await
        .unwrap();
    let saved = WorkerExecutionGrant {
        subject_id: subject.clone(),
        source_change_id: policy.change_id.clone(),
        origin_runtime_id: RUNTIME.into(),
        origin_worker_id: body.worker.worker_id,
        runtime_id: RUNTIME.into(),
        worker_id: "saved-child".into(),
        profile: "builtin:coder".into(),
        profile_digest: "saved-profile".into(),
        permissions: vec![scope],
        redelegation: vec![],
    };
    native.bind_worker_execution_grant(&saved).unwrap();
    observer
        .client
        .execute(
            "INSERT INTO worker_registry
         (workspace_id,runtime_id,worker_id,display_name,retention_state,created_at,updated_at)
         VALUES ($1,$2,$3,'Saved child','normal','1','1')",
            &[&workspace, &RUNTIME, &saved.worker_id],
        )
        .await
        .unwrap();
    let source = ServerRuntimeSource {
        runtime_id: RUNTIME.into(),
        worker_id: Some(saved.worker_id.clone()),
        authentication_binding_id: BINDING.into(),
    };
    let open = |catalog: Arc<PostgresCatalog>, parent| {
        let request = target(parent);
        let (workspace, source) = (&workspace, &source);
        async move {
            catalog
                .open_worker_drive(workspace, source, vec![request], true)
                .await
        }
    };
    // Submit both operations through the same storage admission and effect path.
    // The isolated request IDs are distinct so a receipt conflict cannot mask
    // a parent-authorization error.
    let create = |catalog, parent, id: &'static str| {
        let handle = open(catalog, parent);
        async move {
            let drive = handle.await?;
            Ok::<_, Error>(
                tokio::task::spawn_blocking(move || {
                    drive.mutate(id, "saved-child", folder(parent, "child"))
                })
                .await
                .unwrap()
                .unwrap(),
            )
        }
    };
    let created = create(catalog.clone(), allowed, "permitted").await.unwrap();
    assert_eq!(created.node.parent_id, Some(allowed));
    assert!(matches!(
        create(catalog.clone(), other, "outside-scope").await,
        Err(Error::WorkspacePermissionDenied(_))
    ));
    drop(native);
    drop(owner_drive);
    drop(catalog);

    // Reopen the same physical FeatureStorage and PG catalog without reissuing
    // the saved grant. Check the original file and receipt, not just a listing.
    let catalog = Arc::new(
        PostgresCatalog::open_for_serve(endpoint(&config), OpenCatalog::Existing, Some(root))
            .await
            .unwrap(),
    );
    let owner_drive = catalog
        .open_authorized_drive(&workspace, &owner)
        .await
        .unwrap();
    tokio::task::spawn_blocking({
        let drive = owner_drive.clone();
        let (created, file) = (created.clone(), file.clone());
        move || {
            assert_eq!(drive.metadata(file.node.id).unwrap(), file.node);
            let text = drive
                .read_text(file.node.id, "existing-file", 0, 64)
                .unwrap();
            assert_eq!(text.text, "existing content");
            assert!(text.eof);
            assert_eq!(
                drive.request_status("permitted").unwrap(),
                RequestStatus::Committed { result: created }
            );
            assert_eq!(
                drive.request_status("outside-scope").unwrap(),
                RequestStatus::Uncommitted
            );
            assert!(drive.list(other, None, 10).unwrap().nodes.is_empty());
        }
    })
    .await
    .unwrap();
    let drive = open(catalog.clone(), allowed).await.unwrap();
    catalog
        .set_subject_policy(
            &workspace,
            &subject,
            owner,
            SubjectPermissionPolicyMutation {
                operation_id: "similar-replacement".into(),
                expected_change_id: Some(policy.change_id),
                action: SubjectPermissionPolicyAction::Replace {
                    execution: policy.execution,
                    delegation: policy.delegation,
                },
            },
        )
        .await
        .unwrap();
    assert!(matches!(
        open(catalog.clone(), allowed).await,
        Err(Error::WorkspacePermissionDenied(_))
    ));
    tokio::task::spawn_blocking(move || {
        assert!(matches!(
            drive.mutate("revoked", "saved-child", folder(allowed, "revoked")),
            Err(workspace_drive::Error::Denied)
        ));
        assert_eq!(
            owner_drive.request_status("revoked").unwrap(),
            RequestStatus::Uncommitted
        );
        assert_eq!(
            owner_drive.request_status("permitted").unwrap(),
            RequestStatus::Committed {
                result: created.clone()
            }
        );
        assert_eq!(
            owner_drive.list(allowed, None, 10).unwrap().nodes,
            vec![file.node, created.node]
        );
    })
    .await
    .unwrap();
    let native = catalog
        .native_subjects
        .as_ref()
        .unwrap()
        .open(&workspace)
        .unwrap();
    assert_eq!(
        native
            .worker_execution_grant(RUNTIME, &saved.worker_id)
            .unwrap(),
        Some(saved)
    );
    drop(native);
    drop(catalog);
    drop(observer);
    pg.stop();
}

#[tokio::test]
#[ignore = "requires the private PostgreSQL 17 fixture"]
async fn memory_job_callbacks_require_live_attempt_origin_and_current_policy() {
    use crate::backend_job::{
        BackendJobRequest, BackendJobResultSubmission, BackendJobState, CatalogMemoryResult,
        JobResultApplicationDisposition, SubjektivConsolidationGrant, allocation_key, attempt_id,
        runtime_run_id,
    };
    use server_api::{
        SubjektivMemoryBackendOperation as Op, SubjektivMemoryBackendResponse,
        SubjektivMemoryCandidateListRequest, SubjektivMemoryCandidateReadRequest,
        SubjektivSurfaceFailureRequest, SubjektivSurfacePrepareRequest,
    };

    let mut pg = PgFixture::start().await;
    let (mut catalog, workspace, observer) = catalog(&pg.config()).await;
    let data = tempfile::tempdir().unwrap();
    let root = data.path().canonicalize().unwrap();
    std::fs::create_dir_all(root.join("server/feature-storage")).unwrap();
    catalog.bind_drive_storage(Some(root), true).await.unwrap();
    let native = catalog
        .native_subjects
        .as_ref()
        .unwrap()
        .open(&workspace)
        .unwrap();
    let subject = native
        .create_subject(SubjectRole::new("Memory Job fixture").unwrap())
        .unwrap()
        .id;
    let db = &observer.client;
    let body = seed_body(db, &workspace, &subject, "memory-body", "created").await;
    let worker = "memory-job-worker";
    for id in [body.worker.worker_id.as_str(), worker] {
        db.execute(
            "INSERT INTO worker_registry
           (workspace_id,runtime_id,worker_id,display_name,retention_state,created_at,updated_at)
           VALUES ($1,$2,$3,'Memory fixture','normal','1','1')",
            &[&workspace, &RUNTIME, &id],
        )
        .await
        .unwrap();
    }
    let request = BackendJobRequest {
        job_id: "memory-job-fixture".into(),
        purpose: "subjektiv_consolidation".into(),
        input_ref: format!("subjektiv://{subject}/consolidation"),
        input: serde_json::json!({"subject_id": &subject, "candidate_ids": []}),
        instruction: "Fixture for an already saved exact consolidation attempt".into(),
        profile: "builtin:subjektiv-memory-consolidation".into(),
        grants: crate::backend_job::BackendJobGrants {
            subjektiv_consolidation: Some(SubjektivConsolidationGrant {
                subject_id: subject.clone(),
                candidate_ids: Vec::new(),
            }),
            ..Default::default()
        },
        source_worker: Some(body.worker.clone()),
        notification_target: None,
        serialization_key: None,
        limits: Default::default(),
    };
    let attempt = attempt_id(&request.job_id, 1);
    let now = chrono::Utc::now().to_rfc3339();
    let deadline = (chrono::Utc::now() + chrono::Duration::minutes(5)).to_rfc3339();
    let digest = request.input_digest().unwrap();
    db.batch_execute("BEGIN").await.unwrap();
    db.execute("INSERT INTO backend_jobs (workspace_id,job_id,purpose,input_digest,input_ref,request_json,intent_fingerprint,
                   state,current_attempt,created_at,updated_at,resource_key)
                 VALUES ($1,$2,$3,$4,$5,$6,$7,'pending',1,$8,$8,$9)",
               &[&workspace,&request.job_id,&request.purpose,&digest,&request.input_ref,&serde_json::to_string(&request).unwrap(),&request.fingerprint().unwrap(),&now,&request.resource_key()]).await.unwrap();
    db.execute("INSERT INTO worker_create_reservations
                     (workspace_id,allocation_key,runtime_id,worker_id,create_fingerprint,state,created_at,updated_at)
                     VALUES ($1,$2,$3,$4,'fixture-create','created',$5,$5)",
                &[&workspace,&allocation_key(&attempt),&RUNTIME,&worker,&now]).await.unwrap();
    db.execute("INSERT INTO backend_job_attempts (workspace_id,job_id,attempt_id,attempt,input_digest,state,
                     runtime_id,worker_id,runtime_run_id,deadline_at,created_at,updated_at,dispatched_at)
                     VALUES ($1,$2,$3,1,$4,'dispatched',$5,$6,$7,$8,$9,$9,$9)",
                &[&workspace,&request.job_id,&attempt,&digest,&RUNTIME,&worker,&runtime_run_id(&attempt),&deadline,&now]).await.unwrap();
    db.batch_execute("COMMIT").await.unwrap();
    let source = VerifiedRuntimeRequestSource {
        runtime_id: RUNTIME.into(),
        worker_id: Some(worker.into()),
        authentication_binding_id: BINDING.into(),
        token_id_hash: None,
    };
    let catalog = Arc::new(catalog);
    let list = || Op::ListCandidates(SubjektivMemoryCandidateListRequest { limit: None });
    assert!(matches!(
        catalog
            .execute_subject_memory_operation(workspace.clone(), source.clone(), list())
            .await,
        Err(Error::WorkspacePermissionDenied(_))
    ));
    let registry = worker::feature::permissions::builtin_permission_registry(
        WorkspaceId::parse(&workspace).unwrap(),
    )
    .unwrap();
    let request = SubjectPermissionPolicyMutation {
        operation_id: "allow-memory-job-fixture".into(),
        expected_change_id: None,
        action: SubjectPermissionPolicyAction::Replace {
            execution: PermissionAssignment {
                grants: vec![PermissionReference::Namespace(NamespacePermissions {
                    namespace: NamespaceId::parse("memory").unwrap(),
                    keys: [
                        "memory.staging.list",
                        "memory.staging.read",
                        "memory.surface.prepare",
                        "memory.surface.fail",
                        "memory.consolidation.supply",
                    ]
                    .into_iter()
                    .map(|op| PermissionKey::parse(op).unwrap())
                    .collect(),
                })],
                ..Default::default()
            },
            delegation: PermissionAssignment::default(),
        },
    };
    catalog
        .pool()
        .transact(async |tx| {
            mutate(tx, &workspace, OWNER, &subject, &request, registry.host()).await
        })
        .await
        .unwrap();
    let bound = catalog
        .authorize_subject_bound_operation(
            workspace.clone(),
            source.clone(),
            "memory.consolidation.supply".into(),
        )
        .await
        .unwrap();
    assert_eq!(
        bound,
        server_api::authorization::PermissionResource::Subject {
            workspace_id: workspace.clone(),
            subject_id: subject.clone()
        }
    );
    assert!(
        matches!(catalog.execute_subject_memory_operation(workspace.clone(), source.clone(), list()).await.unwrap(), SubjektivMemoryBackendResponse::Candidates(c) if c.items.is_empty() && !c.has_more)
    );
    assert!(matches!(
        catalog
            .execute_subject_memory_operation(
                workspace.clone(),
                source.clone(),
                Op::ReadCandidate(SubjektivMemoryCandidateReadRequest {
                    candidate_id: "not-in-batch".into()
                })
            )
            .await,
        Err(Error::WorkspacePermissionDenied(_))
    ));
    let SubjektivMemoryBackendResponse::SurfacePrepared(prepared) = catalog
        .execute_subject_memory_operation(
            workspace.clone(),
            source.clone(),
            Op::PrepareSurface(SubjektivSurfacePrepareRequest {}),
        )
        .await
        .unwrap()
    else {
        panic!("expected the original Job surface generation")
    };
    let owner = catalog
        .with_backend_job_receipt(&workspace, &source, |_, attempt| {
            crate::backend_job_host_effects::JobHostOwner::try_from(&attempt)
        })
        .await
        .unwrap();
    let reason = "fixture-terminal-failure";
    let submission = BackendJobResultSubmission {
        job_id: owner.job_id.clone(),
        attempt_id: owner.attempt_id.clone(),
        input_digest: owner.input_digest.clone(),
        result: serde_json::json!({ "subject_id": &subject, "candidate_ids": [], "surface": {
            "generation_id": &prepared.generation_id, "memory_fingerprint": &prepared.memory_fingerprint,
            "availability": "failed", "reason_code": reason,
        } }),
    };
    assert!(matches!(
        catalog
            .accept_memory_job_result(owner.clone(), source.clone(), submission.clone())
            .await
            .unwrap(),
        CatalogMemoryResult::Correctable {
            rebuild_surface: true
        }
    ));
    assert!(matches!(
        catalog
            .execute_subject_memory_operation(
                workspace.clone(),
                source.clone(),
                Op::FailSurface(SubjektivSurfaceFailureRequest {
                    generation_id: prepared.generation_id,
                    reason_code: reason.into(),
                    detail: None,
                })
            )
            .await
            .unwrap(),
        SubjektivMemoryBackendResponse::SurfaceFailed(_)
    ));
    let CatalogMemoryResult::Accepted(accepted) = catalog
        .accept_memory_job_result(owner, source.clone(), submission)
        .await
        .unwrap()
    else {
        panic!("expected a persisted domain result")
    };
    assert_eq!(accepted.job.state, BackendJobState::Finalizing);
    assert_eq!(
        accepted.attempt.result_application_disposition,
        Some(JobResultApplicationDisposition::Applied)
    );
    assert_eq!(
        accepted.attempt.result.as_ref().unwrap()["candidate_dispositions"],
        serde_json::json!([])
    );
    // Saving the domain result does not prove execution drain or reopen effects.
    assert!(matches!(
        catalog
            .execute_subject_memory_operation(workspace.clone(), source.clone(), list())
            .await,
        Err(Error::WorkspacePermissionDenied(_))
    ));
    let retained = catalog
        .with_backend_job_receipt(&workspace, &source, |job, attempt| Ok((job, attempt)))
        .await
        .unwrap();
    assert_eq!(retained, (accepted.job.clone(), accepted.attempt.clone()));
    catalog
        .recover_settleable_backend_jobs(&workspace)
        .await
        .unwrap();
    let retained = catalog
        .with_backend_job_receipt(&workspace, &source, |job, attempt| Ok((job, attempt)))
        .await
        .unwrap();
    assert_eq!(retained, (accepted.job.clone(), accepted.attempt.clone()));

    // Seed only the independently retained execution fence. No Runtime is
    // running in this fixture, and the application came from the real receiver.
    use crate::backend_job::execution_evidence::ExecutionBinding;
    let owner = crate::backend_job_host_effects::JobHostOwner::try_from(&accepted.attempt).unwrap();
    let host = serde_json::to_string(&owner).unwrap();
    let stopped = serde_json::json!({
        "normal_stopped": true, "worker": owner.worker, "observation_token": "fixture-stopped"
    })
    .to_string();
    let history = serde_json::to_string(&[ExecutionBinding::from(&accepted.attempt)]).unwrap();
    db.execute(
        "INSERT INTO backend_job_execution_fences
         (workspace_id,job_id,attempt_id,owner_json,history_json,controller_json,host_json,recorded_at)
         VALUES ($1,$2,$3,$4,$5,$6,$4,$7)",
        &[&workspace,&owner.job_id,&owner.attempt_id,&host,&history,&stopped,&now],
    )
    .await
    .unwrap();
    db.execute(
        "DELETE FROM worker_singleton_owners WHERE workspace_id=$1 AND singleton_key=$2",
        &[&workspace, &body.key],
    )
    .await
    .unwrap();
    assert!(matches!(
        catalog
            .execute_subject_memory_operation(workspace.clone(), source, list())
            .await,
        Err(Error::WorkspacePermissionDenied(_))
    ));
    drop(catalog);
    // Detach this synthetic Runtime before restarting without a Runtime endpoint.
    db.execute(
        "UPDATE workspace_runtime_bindings SET revoked_at=$3 WHERE workspace_id=$1 AND runtime_id=$2",
        &[&workspace, &RUNTIME, &now],
    )
    .await
    .unwrap();

    // The ordinary detached startup owner must settle exactly once without
    // live Subject authority, native Memory access, or Runtime operations.
    let config = pg.config();
    for _ in 0..2 {
        let reopened = PostgresCatalog::open(endpoint(&config), OpenCatalog::Existing)
            .await
            .unwrap();
        let router = crate::server::postgres_flow_test_router(
            crate::server::CatalogLaunch::postgres(reopened, data.path().join("signers"), None),
        )
        .await;
        drop(router);
    }
    let reopened = PostgresCatalog::open(endpoint(&config), OpenCatalog::Existing)
        .await
        .unwrap();
    let (job, attempt) = reopened
        .pool()
        .transact(async |tx| {
            super::backend_jobs::read_current_job_attempt(tx, &workspace, &owner.job_id).await
        })
        .await
        .unwrap()
        .unwrap();
    assert_eq!(job.state, BackendJobState::Completed);
    assert_eq!(attempt, accepted.attempt);
    let sources = db.query(
        "SELECT s.input_event_id, s.facts_json::jsonb ->> 'result_digest', h.state, d.reason
           FROM notification_sources s
           JOIN backend_job_result_handling h ON h.workspace_id=s.workspace_id AND h.job_id=$2 AND h.attempt_id=$3
           JOIN notification_decisions d ON d.source_sequence=s.sequence
          WHERE s.workspace_id=$1 AND s.role='backend_job'",
        &[&workspace, &owner.job_id, &owner.attempt_id],
    ).await.unwrap();
    let [row] = sources.as_slice() else {
        panic!("expected one Memory result decision")
    };
    assert_eq!(
        row.get::<_, String>(0),
        crate::backend_job::delivery_id(&owner.job_id, &owner.attempt_id)
    );
    assert_eq!(row.get::<_, Option<String>>(1), attempt.result_digest);
    assert_eq!(row.get::<_, &str>(2), "completed");
    assert_eq!(row.get::<_, &str>(3), "no_recipient");
    pg.stop();
}

#[tokio::test]
#[ignore = "requires the private PostgreSQL 17 fixture"]
async fn signed_memory_consolidation_producer_dispatches_and_records_applied() {
    memory_producer_fixture(MemoryProducerCase::Terminal {
        submit_result: true,
    })
    .await;
}

#[tokio::test]
#[ignore = "requires the private PostgreSQL 17 fixture"]
async fn restart_recovers_terminal_memory_effects_without_resending_or_assuming_stop() {
    memory_producer_fixture(MemoryProducerCase::Terminal {
        submit_result: false,
    })
    .await;
}

#[tokio::test]
#[ignore = "requires the private PostgreSQL 17 fixture"]
async fn signed_memory_reserved_attempt_dispatches_when_capacity_returns() {
    memory_producer_fixture(MemoryProducerCase::Reserved { restart: false }).await;
}

#[tokio::test]
#[ignore = "requires the private PostgreSQL 17 fixture"]
async fn signed_memory_reserved_attempt_dispatches_after_restart() {
    memory_producer_fixture(MemoryProducerCase::Reserved { restart: true }).await;
}

#[tokio::test]
#[ignore = "requires the private PostgreSQL 17 fixture"]
async fn signed_memory_new_dispatch_releases_claim_when_supply_is_revoked() {
    memory_producer_fixture(MemoryProducerCase::RefusedAfterClaim { reserved: false }).await;
}

#[tokio::test]
#[ignore = "requires the private PostgreSQL 17 fixture"]
async fn signed_memory_reserved_dispatch_releases_claim_when_supply_is_revoked() {
    memory_producer_fixture(MemoryProducerCase::RefusedAfterClaim { reserved: true }).await;
}

#[tokio::test]
#[ignore = "requires the private PostgreSQL 17 fixture"]
async fn signed_memory_lost_create_binds_original_worker_without_submit() {
    memory_producer_fixture(MemoryProducerCase::LostCreate(OriginalCreation::Matches)).await;
}

#[tokio::test]
#[ignore = "requires the private PostgreSQL 17 fixture"]
async fn signed_memory_lost_create_holds_on_revoked_authority() {
    memory_producer_fixture(MemoryProducerCase::LostCreate(OriginalCreation::Revoked)).await;
}

#[tokio::test]
#[ignore = "requires the private PostgreSQL 17 fixture"]
async fn signed_memory_lost_create_holds_on_mismatched_receipt() {
    memory_producer_fixture(MemoryProducerCase::LostCreate(
        OriginalCreation::WrongWorkspace,
    ))
    .await;
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum OriginalCreation {
    Matches,
    Revoked,
    WrongWorkspace,
}

#[derive(Clone, Copy)]
enum MemoryProducerCase {
    Terminal { submit_result: bool },
    Reserved { restart: bool },
    RefusedAfterClaim { reserved: bool },
    LostCreate(OriginalCreation),
}

use std::sync::{
    Mutex,
    atomic::{AtomicUsize, Ordering},
};
use worker_runtime::{
    auth::{RUNTIME_REQUEST_SOURCE_PROOF_HEADER, RuntimeRequestSourceSigner, unix_now_seconds},
    execution::{
        WorkerExecutionBackend, WorkerExecutionOperation, WorkerExecutionResult,
        WorkerExecutionSpawnRequest, WorkerExecutionSpawnResult, WorkspaceConfigFetchRequest,
        WorkspaceConfigFetchResult,
    },
    identity::WorkerRef,
    interaction::WorkerInput,
};
pub(super) struct ExecutionDouble {
    pub(super) config_signer: RuntimeRequestSourceSigner,
    pub(super) allocations: Mutex<Vec<WorkerRef>>,
    pub(super) submits: Mutex<Vec<(WorkerRef, String)>>,
    pub(super) stops: AtomicUsize,
    pub(super) journal: bool,
}
impl WorkerExecutionBackend for ExecutionDouble {
    fn backend_id(&self) -> &str {
        "pg-domain-producer-fixture"
    }
    fn fetch_workspace_config(
        &self,
        request: WorkspaceConfigFetchRequest,
    ) -> Result<WorkspaceConfigFetchResult, String> {
        let profile = match &request.profile {
            worker_runtime::catalog::ProfileSelector::Builtin(profile)
            | worker_runtime::catalog::ProfileSelector::Named(profile) => profile,
        };
        let url = reqwest::Url::parse_with_params(
            &format!(
                "{}/api/w/{}/runtime-config",
                request.workspace_api.base_url, request.workspace_api.workspace_id
            ),
            [("profile", profile)],
        )
        .map_err(|e| e.to_string())?;
        let target = format!("{}?{}", url.path(), url.query().unwrap());
        let proof = self
            .config_signer
            .issue(
                &request.workspace_api.base_url,
                &request.workspace_api.workspace_id,
                None,
                worker_runtime::auth::BACKEND_RESOURCE_FETCH_PERMISSION,
                "GET",
                &target,
                &[],
                i64::try_from(unix_now_seconds()).unwrap(),
                30,
            )
            .map_err(|e| e.to_string())?;
        let response = reqwest::blocking::Client::builder()
            .no_proxy()
            .timeout(LIMIT)
            .build()
            .map_err(|e| e.to_string())?
            .get(url)
            .header(RUNTIME_REQUEST_SOURCE_PROOF_HEADER, proof)
            .send()
            .map_err(|e| e.to_string())?;
        assert_eq!(
            response.status(),
            StatusCode::OK,
            "signed Runtime config fixture fetch"
        );
        let bundle = response.json().map_err(|e| e.to_string())?;
        Ok(WorkspaceConfigFetchResult::Modified(bundle))
    }
    fn spawn_worker(&self, job: WorkerExecutionSpawnRequest) -> WorkerExecutionSpawnResult {
        let Some(binding) = job.request.backend_job.as_ref() else {
            assert!(self.journal, "only the Journal fixture opens a source body");
            return WorkerExecutionSpawnResult::connected(
                protocol::WorkerStatus::Idle.into(),
                vec![],
            );
        };
        assert_eq!(binding.subjektiv_journal, self.journal);
        assert_eq!(binding.subjektiv_consolidation, !self.journal);
        self.allocations.lock().unwrap().push(job.worker_ref);
        WorkerExecutionSpawnResult::connected(protocol::WorkerStatus::Idle.into(), vec![])
    }
    fn stop_worker(&self, _: &WorkerRef) -> WorkerExecutionResult {
        self.stops.fetch_add(1, Ordering::Relaxed);
        panic!("domain receipt fixture must not request Stop");
    }
    fn dispatch_input(&self, worker: &WorkerRef, input: WorkerInput) -> WorkerExecutionResult {
        let run = input.submission_request_id.unwrap();
        self.submits
            .lock()
            .unwrap()
            .push((worker.clone(), run.clone()));
        WorkerExecutionResult::accepted_submission(
            WorkerExecutionOperation::Input,
            run,
            Uuid::now_v7().to_string(),
            protocol::SubmissionDisposition::Started,
        )
        .with_worker_state(protocol::WorkerStatus::Idle.into())
    }
}

#[derive(Default)]
struct MemoryRuntimeRequests {
    create: AtomicUsize,
    submit: AtomicUsize,
    stop: AtomicUsize,
    withheld_create: AtomicUsize,
    creation_receipts: Mutex<Vec<String>>,
}

impl MemoryRuntimeRequests {
    async fn intercept(
        &self,
        case: MemoryProducerCase,
        request: axum::extract::Request,
        next: axum::middleware::Next,
    ) -> axum::response::Response {
        let post = request.method() == axum::http::Method::POST;
        let path = request.uri().path();
        if post && path == "/v1/workers" {
            self.create.fetch_add(1, Ordering::Relaxed);
            let accepted = next.run(request).await;
            if matches!(case, MemoryProducerCase::LostCreate(_)) && accepted.status().is_success() {
                // Lose only the successful response, not the real Runtime allocation or receipt.
                self.withheld_create.fetch_add(1, Ordering::Relaxed);
                return (
                    StatusCode::BAD_GATEWAY,
                    "fixture withheld accepted create reply",
                )
                    .into_response();
            }
            return accepted;
        }
        if let Some(operation) = path.strip_prefix("/v1/workers/").filter(|_| post) {
            if operation.ends_with("/input") {
                self.submit.fetch_add(1, Ordering::Relaxed);
            } else if operation.ends_with("/stop") || operation.ends_with("/stop/admit") {
                self.stop.fetch_add(1, Ordering::Relaxed);
            } else if operation.ends_with("/creation/lookup")
                && let MemoryProducerCase::LostCreate(creation) = case
            {
                let response = next.run(request).await;
                assert_eq!(response.status(), StatusCode::OK, "real creation lookup");
                let (parts, body) = response.into_parts();
                let bytes = axum::body::to_bytes(body, 256 * 1024).await.unwrap();
                let mut receipt: runtime_api::BackendJobWorkerCreationLookupResponse =
                    serde_json::from_slice(&bytes).unwrap();
                let worker = receipt.worker.as_mut().expect("receipt of accepted create");
                self.creation_receipts
                    .lock()
                    .unwrap()
                    .push(worker.worker_id.to_string());
                if creation == OriginalCreation::WrongWorkspace {
                    worker.workspace_id = Some("foreign-fixture-workspace".into());
                    return axum::Json(receipt).into_response();
                }
                return axum::response::Response::from_parts(parts, axum::body::Body::from(bytes));
            }
        }
        next.run(request).await
    }

    fn assert_effects(&self, create: usize, submit: usize) {
        // HTTP resends can be deduplicated before reaching the execution double.
        assert_eq!(self.create.load(Ordering::Relaxed), create, "create POSTs");
        assert_eq!(self.submit.load(Ordering::Relaxed), submit, "Submit POSTs");
        assert_eq!(self.stop.load(Ordering::Relaxed), 0, "Stop POSTs");
    }
}

async fn assert_single_memory_attempt(db: &Client, workspace: &str) {
    let counts = db
        .query_one(
            "SELECT (SELECT count(*) FROM backend_jobs WHERE workspace_id=$1),
                    (SELECT count(*) FROM backend_job_attempts WHERE workspace_id=$1)",
            &[&workspace],
        )
        .await
        .unwrap();
    assert_eq!((counts.get::<_, i64>(0), counts.get::<_, i64>(1)), (1, 1));
}

async fn memory_producer_fixture(case: MemoryProducerCase) {
    use crate::{
        backend_job::{
            BackendJobAttemptState, BackendJobRequest, BackendJobState,
            DEFAULT_MAX_CONCURRENT_JOBS, JobResultApplicationDisposition, allocation_key,
            result_digest, runtime_run_id,
        },
        server::{CatalogLaunch, postgres_test_router_at},
        workspace_signing_identity::{FsWorkspaceSigningMaterialStore, public_key_fingerprint},
    };
    use api_macros::Operation as _;
    use axum::{
        body::{Body, to_bytes},
        http::Request,
    };
    use serde_json::{Value, json};
    use tower::ServiceExt;
    use worker_runtime::{
        Runtime, RuntimeOptions,
        auth::{
            RUNTIME_REQUEST_SOURCE_PROOF_HEADER, RuntimeIdentityMaterial,
            RuntimeRequestSourceSigner, WORKSPACE_REQUEST_PERMISSION, unix_now_seconds,
        },
        http_server::{WorkspaceRuntimeHttpAuth, runtime_http_router_with_workspace_auth},
        workspace_issuer::{
            InMemoryWorkspaceClaimReplayProtection, WorkspaceCapabilityVerifier,
            WorkspaceIssuerTrustRecord, WorkspaceIssuerTrustState,
        },
    };

    let mut pg = PgFixture::start().await;
    let config = pg.config();
    let data = tempfile::tempdir().unwrap();
    let native_root = data.path().canonicalize().unwrap();
    let signing_root = native_root.join("signers");
    let material = Arc::new(FsWorkspaceSigningMaterialStore::new(signing_root.clone()));
    let (mut catalog, workspace, observer) = catalog_with_signers(&config, material.clone()).await;
    std::fs::create_dir_all(native_root.join("server/feature-storage")).unwrap();
    catalog
        .bind_drive_storage(Some(native_root.clone()), true)
        .await
        .unwrap();
    let memory = catalog
        .native_subjects
        .as_ref()
        .unwrap()
        .open(&workspace)
        .unwrap();
    let subject = memory
        .create_subject(SubjectRole::new("Normal Memory Producer fixture").unwrap())
        .unwrap()
        .id;
    use memory::{
        extract::{CandidateKind, ExtractedCandidate, StagingEvidence, StagingRecord},
        schema::{EvidenceKind, EvidenceOrigin, EvidenceOriginKind, SourceRef},
    };
    let candidate = "candidate-recovery-fixture";
    let record = StagingRecord::from_candidate(
        candidate,
        "fixture-extract",
        SourceRef {
            segment_id: "fixture-segment".into(),
            range: [1, 2],
        },
        ExtractedCandidate {
            kind: CandidateKind::Constraint,
            claim: "Retain confirmed evidence".into(),
            why_useful: "Avoid replay".into(),
            staleness: None,
            evidence_ids: vec!["e1".into()],
        },
        vec![StagingEvidence {
            id: "e1".into(),
            kind: EvidenceKind::new(EvidenceKind::MESSAGE),
            entry_range: Some([1, 2]),
            origin: Some(EvidenceOrigin {
                kind: EvidenceOriginKind::HumanInput,
                account_id: Some(OWNER.into()),
                workspace_id: Some(workspace.clone()),
                runtime_id: None,
                worker_id: None,
                flow_selector: None,
                flow_definition_id: None,
                flow_definition_fingerprint: None,
            }),
            excerpt: Some("Keep committed results".into()),
            summary: None,
        }],
        vec![],
    );
    memory
        .stage_candidate(subjektiv::SubjectStagingRecord::attach(&subject, record))
        .unwrap();
    let db = &observer.client;
    let body_worker = Uuid::now_v7().to_string();
    seed_body(db, &workspace, &subject, &body_worker, "created").await;
    db.execute(
        "INSERT INTO worker_registry (workspace_id,runtime_id,worker_id,display_name,retention_state,created_at,updated_at)
         VALUES ($1,$2,$3,'Subject body fixture','normal','1','1')", &[&workspace,&RUNTIME,&body_worker],
    ).await.unwrap();
    let identity = catalog
        .enrollment_identity(&workspace, material.as_ref())
        .await
        .unwrap();
    let runtime_identity = RuntimeIdentityMaterial::generate(RUNTIME).unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    db.execute("UPDATE workspace_runtime_bindings SET base_url=$3,public_key=$4,public_key_fingerprint=$5 WHERE workspace_id=$1 AND runtime_id=$2",
        &[&workspace,&RUNTIME,&format!("http://{address}"),&runtime_identity.public_key,&public_key_fingerprint(&runtime_identity.public_key).unwrap()],
    ).await.unwrap();
    let now = chrono::Utc::now().timestamp();
    let backend_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    backend_listener.set_nonblocking(true).unwrap();
    let backend_address = backend_listener.local_addr().unwrap();
    let backend = format!("http://{backend_address}");
    let verifier = WorkspaceCapabilityVerifier::new(
        vec![WorkspaceIssuerTrustRecord {
            workspace_id: workspace.clone(),
            backend_url: backend.clone(),
            key_id: identity.key_id,
            algorithm: identity.algorithm,
            public_key: identity.public_key.unwrap(),
            public_key_fingerprint: identity.public_key_fingerprint.unwrap(),
            trust_id: "isolated-memory-fixture".into(),
            state: WorkspaceIssuerTrustState::Active,
            registered_at_unix: now,
            updated_at_unix: now,
        }],
        Arc::new(InMemoryWorkspaceClaimReplayProtection::default()),
    )
    .unwrap();
    let execution = Arc::new(ExecutionDouble {
        config_signer: RuntimeRequestSourceSigner::from_identity(&runtime_identity),
        allocations: Default::default(),
        submits: Default::default(),
        stops: Default::default(),
        journal: false,
    });
    let runtime =
        Runtime::with_execution_backend(RuntimeOptions::default(), execution.clone()).unwrap();
    let router = runtime_http_router_with_workspace_auth(
        runtime,
        None,
        WorkspaceRuntimeHttpAuth {
            verifier,
            runtime_id: RUNTIME.into(),
        },
    );
    let traffic = Arc::new(MemoryRuntimeRequests::default());
    let router = router.layer(axum::middleware::from_fn({
        let traffic = traffic.clone();
        move |request, next| {
            let traffic = traffic.clone();
            async move { traffic.intercept(case, request, next).await }
        }
    }));
    let mut tasks = tokio::task::JoinSet::new();
    tasks.spawn(async move { axum::serve(listener, router).await.unwrap() });
    let catalog_observer = PostgresCatalog::open(endpoint(&config), OpenCatalog::Existing)
        .await
        .unwrap();
    let quota_slots = match case {
        MemoryProducerCase::Reserved { .. }
        | MemoryProducerCase::RefusedAfterClaim { reserved: true } => DEFAULT_MAX_CONCURRENT_JOBS,
        MemoryProducerCase::RefusedAfterClaim { reserved: false } => {
            DEFAULT_MAX_CONCURRENT_JOBS - 1
        }
        _ => 0,
    };
    // Seed only unrelated quota usage, not Memory intent or a Runtime Worker.
    let mut blockers = Vec::new();
    let now = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Nanos, true);
    for slot in 0..quota_slots {
        let request = BackendJobRequest {
            job_id: format!("synthetic-quota-slot-{slot}"),
            purpose: "fixture_quota_blocker".into(),
            input_ref: "synthetic-input".into(),
            input: json!({"slot": slot}),
            instruction: "Quota fixture; never sent to Runtime".into(),
            profile: "builtin:backend-job".into(),
            grants: Default::default(),
            serialization_key: None,
            source_worker: None,
            notification_target: None,
            limits: Default::default(),
        };
        catalog_observer
            .pool()
            .transact(async |tx| {
                let reserved =
                    super::backend_jobs::reserve_backend_job(tx, &workspace, &request, &now)
                        .await?;
                let (_, claimed) = super::backend_jobs::claim_backend_job_attempt_dispatch(
                    tx,
                    &workspace,
                    &request.job_id,
                    &reserved.attempt.attempt_id,
                    &now,
                )
                .await?;
                assert!(claimed, "seed synthetic quota blocker");
                Ok(())
            })
            .await
            .unwrap();
        blockers.push(request.job_id);
    }
    let preflight_gate = matches!(case, MemoryProducerCase::RefusedAfterClaim { .. })
        .then(|| catalog.pause_next_job_preflight());
    let launch = CatalogLaunch::postgres(catalog, signing_root.clone(), Some(address));
    let (ready, app) = tokio::sync::oneshot::channel();
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let initial_listener = backend_listener.try_clone().unwrap();
    let initial_server = tokio::task::spawn_blocking(move || {
        // An independent executor makes the restart cut deterministic: the old
        // Server's scan cannot run after shutdown, but the actual Runtime survives.
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async move {
                let listener = tokio::net::TcpListener::from_std(initial_listener).unwrap();
                let app = postgres_test_router_at(launch, backend_address).await;
                if ready.send(app.clone()).is_ok() {
                    tokio::select! {
                        _ = stopped => {},
                        result = axum::serve(listener, app) => result.unwrap(),
                    }
                }
            });
    });
    let app = timeout(LIMIT, app).await.unwrap().unwrap();
    let mut stop_initial = Some(async move || {
        stop.send(()).unwrap();
        timeout(LIMIT, initial_server).await.unwrap().unwrap();
    });
    let signer = RuntimeRequestSourceSigner::from_identity(&runtime_identity);
    let post = async |app: &axum::Router, path: &str, worker: &str, payload: Value| {
        let bytes = serde_json::to_vec(&payload).unwrap();
        let proof = signer
            .issue(
                &backend,
                &workspace,
                Some(worker),
                WORKSPACE_REQUEST_PERMISSION,
                "POST",
                path,
                &bytes,
                i64::try_from(unix_now_seconds()).unwrap(),
                30,
            )
            .unwrap();
        let response = app
            .clone()
            .oneshot(
                Request::post(path)
                    .header(RUNTIME_REQUEST_SOURCE_PROOF_HEADER, proof)
                    .header("content-type", "application/json")
                    .body(Body::from(bytes))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status();
        let body = to_bytes(response.into_body(), 65536).await.unwrap();
        (
            status,
            serde_json::from_slice::<Value>(&body)
                .unwrap_or_else(|_| json!(String::from_utf8_lossy(&body))),
        )
    };
    let path = format!("/api/w/{workspace}/subjektiv/consolidation");
    let consolidate = async |app: &axum::Router| {
        timeout(LIMIT, post(app, &path, &body_worker, json!({"force":true})))
            .await
            .unwrap()
    };
    let (denied, denial) = consolidate(&app).await;
    assert_eq!(denied, StatusCode::FORBIDDEN, "{denial}");
    assert!(execution.allocations.lock().unwrap().is_empty());
    let registry = worker::feature::permissions::builtin_permission_registry(
        WorkspaceId::parse(&workspace).unwrap(),
    )
    .unwrap();
    let policy = SubjectPermissionPolicyMutation {
        operation_id: "authorize-producer-fixture".into(),
        expected_change_id: None,
        action: SubjectPermissionPolicyAction::Replace {
            execution: PermissionAssignment {
                grants: vec![PermissionReference::Namespace(NamespacePermissions {
                    namespace: NamespaceId::parse("memory").unwrap(),
                    keys: [
                        "memory.consolidation.request",
                        "memory.consolidation.supply",
                        "memory.candidate.decide",
                        "memory.surface.prepare",
                        "memory.surface.fail",
                    ]
                    .into_iter()
                    .map(|key| PermissionKey::parse(key).unwrap())
                    .collect(),
                })],
                ..Default::default()
            },
            delegation: Default::default(),
        },
    };
    let (saved_policy, _) = catalog_observer
        .pool()
        .transact(async |tx| {
            mutate(tx, &workspace, OWNER, &subject, &policy, registry.host()).await
        })
        .await
        .unwrap();
    let reopen = async |runtime_endpoint| {
        timeout(LIMIT, async {
            let mut reopened = PostgresCatalog::open(endpoint(&config), OpenCatalog::Existing)
                .await
                .unwrap();
            reopened
                .bind_drive_storage(Some(native_root.clone()), false)
                .await
                .unwrap();
            postgres_test_router_at(
                CatalogLaunch::postgres(reopened, signing_root.clone(), runtime_endpoint),
                backend_address,
            )
            .await
        })
        .await
        .expect("reopen Server with saved PG/native state")
    };
    let memory_job_id = async || {
        db.query_one(
            "SELECT job_id FROM backend_jobs WHERE workspace_id=$1 AND memory_origin_json IS NOT NULL",
            &[&workspace],
        )
        .await
        .unwrap()
        .get::<_, String>(0)
    };
    let load_job = async |id: &str| {
        catalog_observer
            .pool()
            .transact(async |tx| {
                super::backend_jobs::read_current_job_attempt(tx, &workspace, id).await
            })
            .await
            .unwrap()
            .unwrap()
    };
    if let MemoryProducerCase::RefusedAfterClaim { reserved } = case {
        let original = if reserved {
            // The signed request commits a Reserved job with no free slot. Only
            // the live scanner can claim it once exactly one blocker is removed.
            let (status, response) = consolidate(&app).await;
            assert_eq!(status, StatusCode::OK, "{response}");
            assert_eq!(response["status"], "started");
            let (_, attempt) = load_job(&memory_job_id().await).await;
            assert_eq!(attempt.state, BackendJobAttemptState::Reserved);
            traffic.assert_effects(0, 0);
            assert_eq!(
                db.execute(
                    "DELETE FROM backend_jobs WHERE workspace_id=$1 AND job_id=$2",
                    &[&workspace, &blockers.pop().unwrap()],
                )
                .await
                .unwrap(),
                1,
            );
            Some(attempt)
        } else {
            None
        };
        let mutate_policy = async |mutation: &SubjectPermissionPolicyMutation| {
            timeout(
                LIMIT,
                catalog_observer.pool().transact(async |tx| {
                    mutate(tx, &workspace, OWNER, &subject, mutation, registry.host()).await
                }),
            )
            .await
            .expect("policy update while dispatch is paused")
            .unwrap()
            .0
        };
        let active_slots = async || {
            db.query_one(
                "SELECT count(*) FROM backend_job_attempts
                 WHERE workspace_id=$1 AND state IN ('dispatching','dispatched')",
                &[&workspace],
            )
            .await
            .unwrap()
            .get::<_, i64>(0)
        };
        let assert_no_reservation = async |attempt_id: &str| {
            let key = allocation_key(attempt_id);
            assert!(
                db.query_opt(
                    "SELECT 1 FROM worker_create_reservations WHERE workspace_id=$1 AND allocation_key=$2",
                    &[&workspace, &key],
                )
                .await
                .unwrap()
                .is_none(),
                "a refused dispatch must not reserve a Worker"
            );
        };
        let (reached, resume) = preflight_gate.unwrap();
        let full = i64::from(DEFAULT_MAX_CONCURRENT_JOBS);
        let (response, (claimed, pending, revoked)) = tokio::join!(
            async {
                if !reserved {
                    Some(consolidate(&app).await)
                } else {
                    None
                }
            },
            async {
                let claimed = timeout(Duration::from_secs(15), reached)
                    .await
                    .expect("native dispatch did not reach post-claim preflight")
                    .unwrap();
                let (pending, observed) = load_job(&claimed.job_id).await;
                assert_eq!(observed, claimed, "observe the acknowledged claim in PG");
                assert_eq!(pending.state, BackendJobState::Pending);
                assert_eq!(claimed.state, BackendJobAttemptState::Dispatching);
                assert!(claimed.worker.is_none());
                assert!(claimed.runtime_run_id.is_none());
                assert!(claimed.dispatched_at.is_none());
                assert!(claimed.allocation_precluded_at.is_none());
                if let Some(mut original) = original {
                    original.state = BackendJobAttemptState::Dispatching;
                    original.updated_at.clone_from(&claimed.updated_at);
                    assert_eq!(
                        original, claimed,
                        "scanner must claim the original reservation"
                    );
                }
                assert_eq!(active_slots().await, full);
                assert_no_reservation(&claimed.attempt_id).await;
                traffic.assert_effects(0, 0);

                // Keep request admission and every other permission unchanged.
                let mut action = policy.action.clone();
                let SubjectPermissionPolicyAction::Replace { execution, .. } = &mut action else {
                    unreachable!();
                };
                let [PermissionReference::Namespace(memory)] = execution.grants.as_mut_slice()
                else {
                    unreachable!();
                };
                let supply = PermissionKey::parse("memory.consolidation.supply").unwrap();
                let count = memory.keys.len();
                memory.keys.retain(|key| key != &supply);
                assert_eq!(memory.keys.len() + 1, count);
                let revoked = mutate_policy(&SubjectPermissionPolicyMutation {
                    operation_id: "remove-memory-supply-after-claim".into(),
                    expected_change_id: saved_policy.change_id.clone(),
                    action,
                })
                .await;
                resume.send(()).unwrap();
                (claimed, pending, revoked)
            }
        );
        if let Some((status, denial)) = response {
            assert_eq!(status, StatusCode::FORBIDDEN, "native preflight: {denial}");
        }
        // For the scanner there is no HTTP response. read_current_job_attempt
        // joins the two current rows in one PG snapshot; neither may fail alone.
        let (failed, precluded) = timeout(LIMIT, async {
            loop {
                let (job, attempt) = load_job(&claimed.job_id).await;
                if job.state == BackendJobState::Failed
                    || attempt.state == BackendJobAttemptState::Failed
                {
                    break (job, attempt);
                }
                sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .expect("preflight refusal must fail the Job and preclude allocation");
        assert_eq!(failed.state, BackendJobState::Failed);
        assert_eq!(precluded.state, BackendJobAttemptState::Failed);
        assert!(precluded.allocation_precluded_at.is_some());
        assert_eq!(precluded.allocation_precluded_at, precluded.completed_at);
        assert_eq!(precluded.completed_at, failed.completed_at);
        assert_eq!(failed.request, pending.request);
        assert_eq!(failed.current_attempt, pending.current_attempt);
        assert_eq!(
            failed.failure_category.as_deref(),
            Some("execution_rejected")
        );
        assert_eq!(precluded.failure_category, failed.failure_category);
        assert_eq!(precluded.attempt_id, claimed.attempt_id);
        assert_eq!(precluded.input_digest, claimed.input_digest);
        assert_eq!(precluded.deadline_at, claimed.deadline_at);
        assert!(precluded.worker.is_none());
        assert!(precluded.runtime_run_id.is_none());
        assert!(precluded.dispatched_at.is_none());
        assert_no_reservation(&claimed.attempt_id).await;
        assert_eq!(active_slots().await, full - 1);
        traffic.assert_effects(0, 0);
        assert!(execution.allocations.lock().unwrap().is_empty());
        assert!(execution.submits.lock().unwrap().is_empty());

        drop(app);
        stop_initial.take().unwrap()().await;
        let app = reopen(Some(address)).await;
        let listener = tokio::net::TcpListener::from_std(backend_listener).unwrap();
        let router = app.clone();
        tasks.spawn(async move { axum::serve(listener, router).await.unwrap() });
        assert_eq!(
            load_job(&claimed.job_id).await,
            (failed.clone(), precluded.clone())
        );
        assert_no_reservation(&claimed.attempt_id).await;
        traffic.assert_effects(0, 0);

        mutate_policy(&SubjectPermissionPolicyMutation {
            operation_id: "restore-memory-supply-after-refusal".into(),
            expected_change_id: revoked.change_id,
            action: policy.action.clone(),
        })
        .await;
        // Still only one free slot. The same signed Subject body (new proof)
        // must get a new Job, not reuse the previous Subject resource owner.
        let (status, response) = consolidate(&app).await;
        assert_eq!(status, StatusCode::OK, "{response}");
        assert_eq!(response["status"], "started");
        let replacement: String = db.query_one(
            "SELECT job_id FROM backend_jobs WHERE workspace_id=$1 AND memory_origin_json IS NOT NULL AND job_id<>$2",
            &[&workspace, &claimed.job_id],
        ).await.unwrap().get(0);
        let (new_job, dispatched) = load_job(&replacement).await;
        assert_eq!(new_job.request.source_worker, failed.request.source_worker);
        assert_eq!(new_job.request.grants, failed.request.grants);
        assert_eq!(dispatched.state, BackendJobAttemptState::Dispatched);
        assert_ne!(dispatched.attempt_id, claimed.attempt_id);
        let worker = dispatched.worker.unwrap();
        let run = runtime_run_id(&dispatched.attempt_id);
        assert_eq!(dispatched.runtime_run_id.as_deref(), Some(run.as_str()));
        let workers = execution.allocations.lock().unwrap().clone();
        assert_eq!(workers.len(), 1);
        assert_eq!(
            worker,
            RuntimeWorkerRef::new(RUNTIME, workers[0].worker_id.to_string())
        );
        assert_eq!(
            execution.submits.lock().unwrap().as_slice(),
            &[(workers[0].clone(), run)]
        );
        assert_eq!(load_job(&claimed.job_id).await, (failed, precluded));
        assert_no_reservation(&claimed.attempt_id).await;
        assert_eq!(active_slots().await, full);
        traffic.assert_effects(1, 1);
        drop(app);
        tasks.shutdown().await;
        pg.stop();
        return;
    }
    let (status, response) = consolidate(&app).await;
    if matches!(case, MemoryProducerCase::LostCreate(_)) {
        assert_eq!(status, StatusCode::BAD_GATEWAY, "{response}");
    } else {
        assert_eq!(status, StatusCode::OK, "{response}");
        assert_eq!(response["status"], "started");
        if !matches!(case, MemoryProducerCase::Reserved { restart: true }) {
            let (status, response) = consolidate(&app).await;
            assert_eq!(
                (status, response["status"].as_str()),
                (StatusCode::OK, Some("skipped_existing_job")),
                "{response}"
            );
        }
    }
    let job_id = memory_job_id().await;
    let read_job = async || load_job(&job_id).await;
    let (job, attempt) = read_job().await;
    assert_eq!(
        job.request.source_worker,
        Some(RuntimeWorkerRef::new(RUNTIME, &body_worker))
    );
    assert_eq!(
        job.request
            .grants
            .subjektiv_consolidation
            .as_ref()
            .unwrap()
            .subject_id,
        subject
    );
    assert_eq!(job.request.input["candidate_ids"], json!([candidate]));
    let assert_unstarted = |state| {
        assert_eq!(job.state, BackendJobState::Pending);
        assert_eq!(attempt.state, state);
        assert!(attempt.worker.is_none());
        assert!(attempt.runtime_run_id.is_none());
        assert!(attempt.dispatched_at.is_none());
    };
    let submit_result = match case {
        MemoryProducerCase::Reserved { restart } => {
            assert_unstarted(BackendJobAttemptState::Reserved);
            traffic.assert_effects(0, 0);
            assert!(execution.allocations.lock().unwrap().is_empty());
            assert!(execution.submits.lock().unwrap().is_empty());
            let app = if restart {
                // Cut immediately after the signed request returned with the
                // reservation committed. Do not give the old Server free quota.
                drop(app);
                stop_initial.take().unwrap()().await;
                None
            } else {
                // Give the running Server a scan interval while quota is still
                // full; a startup-only sweep must not satisfy this case.
                sleep(Duration::from_millis(5250)).await;
                assert_eq!(read_job().await, (job.clone(), attempt.clone()));
                traffic.assert_effects(0, 0);
                Some(app)
            };
            assert_eq!(
                db.execute(
                    "DELETE FROM backend_jobs WHERE workspace_id=$1 AND job_id=ANY($2)",
                    &[&workspace, &blockers]
                )
                .await
                .unwrap(),
                blockers.len() as u64,
            );
            let app = match app {
                Some(app) => app,
                None => {
                    let app = reopen(Some(address)).await;
                    let listener = tokio::net::TcpListener::from_std(backend_listener).unwrap();
                    let router = app.clone();
                    tasks.spawn(async move { axum::serve(listener, router).await.unwrap() });
                    app
                }
            };
            // Do not send another consolidation request to advance the row.
            // The live scan sleeps for up to five seconds between passes.
            let active = timeout(Duration::from_secs(15), async {
                loop {
                    let (saved, active) = read_job().await;
                    assert_eq!(saved.request, job.request);
                    assert_eq!(saved.current_attempt, job.current_attempt);
                    assert_eq!(active.attempt_id, attempt.attempt_id);
                    assert_eq!(active.input_digest, attempt.input_digest);
                    assert_eq!(active.deadline_at, attempt.deadline_at);
                    if active.state == BackendJobAttemptState::Dispatched
                        && !execution.submits.lock().unwrap().is_empty()
                    {
                        break active;
                    }
                    sleep(Duration::from_millis(50)).await;
                }
            })
            .await
            .expect("original reservation should dispatch after quota is available");
            let worker = active.worker.unwrap();
            let run = runtime_run_id(&attempt.attempt_id);
            assert_eq!(active.runtime_run_id.as_deref(), Some(run.as_str()));
            let workers = execution.allocations.lock().unwrap().clone();
            assert_eq!(workers.len(), 1);
            assert_eq!(
                worker,
                RuntimeWorkerRef::new(RUNTIME, workers[0].worker_id.to_string())
            );
            assert_eq!(
                execution.submits.lock().unwrap().as_slice(),
                &[(workers[0].clone(), run)]
            );
            let (status, duplicate) = consolidate(&app).await;
            assert_eq!(
                (status, duplicate["status"].as_str()),
                (StatusCode::OK, Some("skipped_existing_job"))
            );
            assert_single_memory_attempt(db, &workspace).await;
            drop(app);
            if !restart {
                stop_initial.take().unwrap()().await;
            }
            traffic.assert_effects(1, 1);
            assert_eq!(execution.stops.load(Ordering::Relaxed), 0);
            tasks.shutdown().await;
            pg.stop();
            return;
        }
        MemoryProducerCase::LostCreate(creation) => {
            assert_unstarted(BackendJobAttemptState::Dispatching);
            traffic.assert_effects(1, 0);
            assert_eq!(traffic.withheld_create.load(Ordering::Relaxed), 1);
            assert!(traffic.creation_receipts.lock().unwrap().is_empty());
            let allocated = execution.allocations.lock().unwrap().clone();
            assert_eq!(allocated.len(), 1);
            let key = allocation_key(&attempt.attempt_id);
            let worker_id = allocated[0].worker_id.to_string();
            let allocation = async || {
                let row = db.query_one(
                    "SELECT runtime_id,worker_id,state FROM worker_create_reservations WHERE workspace_id=$1 AND allocation_key=$2",
                    &[&workspace, &key],
                ).await.unwrap();
                assert_eq!(row.get::<_, &str>(0), RUNTIME);
                assert_eq!(row.get::<_, &str>(1), worker_id);
                row.get::<_, String>(2)
            };
            assert_eq!(allocation().await, "reserved");
            drop(app);
            stop_initial.take().unwrap()().await;
            if creation == OriginalCreation::Revoked {
                let revocation = SubjectPermissionPolicyMutation {
                    operation_id: "revoke-memory-producer-after-create".into(),
                    expected_change_id: saved_policy.change_id,
                    action: SubjectPermissionPolicyAction::Remove,
                };
                catalog_observer
                    .pool()
                    .transact(async |tx| {
                        mutate(
                            tx,
                            &workspace,
                            OWNER,
                            &subject,
                            &revocation,
                            registry.host(),
                        )
                        .await
                    })
                    .await
                    .unwrap();
            }
            let app = reopen(Some(address)).await;
            assert_eq!(
                traffic.creation_receipts.lock().unwrap().as_slice(),
                &[worker_id.clone()]
            );
            let (saved, recovered) = read_job().await;
            assert_eq!(saved, job);
            let mut expected = attempt;
            if creation == OriginalCreation::Matches {
                assert_eq!(allocation().await, "created");
                expected.worker = Some(RuntimeWorkerRef::new(RUNTIME, &worker_id));
                expected.updated_at.clone_from(&recovered.updated_at);
                // A second connected startup has no unbound create to recover.
                drop(reopen(Some(address)).await);
                assert_eq!(traffic.creation_receipts.lock().unwrap().len(), 1);
                assert_eq!(read_job().await.1, recovered);
            } else {
                assert_eq!(allocation().await, "reserved");
            }
            // Bind may add only the Worker identity, never a run, dispatch
            // timestamp, or terminal state. Mismatches cannot even bind a Worker.
            assert_eq!(recovered, expected);
            let memory_path = server_api::server_api_operations::SubjektivMemoryBackend::METADATA
                .path
                .replace("{workspace_id}", &workspace);
            let list = server_api::SubjektivMemoryBackendOperation::ListCandidates(
                server_api::SubjektivMemoryCandidateListRequest { limit: None },
            );
            let (status, denial) = post(
                &app,
                &memory_path,
                &worker_id,
                serde_json::to_value(server_api::SubjektivMemoryBackendRequest { operation: list })
                    .unwrap(),
            )
            .await;
            assert_eq!(
                status,
                StatusCode::FORBIDDEN,
                "create receipt is not Host admission: {denial}"
            );
            assert_single_memory_attempt(db, &workspace).await;
            assert_eq!(
                execution.allocations.lock().unwrap().as_slice(),
                allocated.as_slice()
            );
            assert!(execution.submits.lock().unwrap().is_empty());
            assert_eq!(execution.stops.load(Ordering::Relaxed), 0);
            traffic.assert_effects(1, 0);
            drop(app);
            tasks.shutdown().await;
            pg.stop();
            return;
        }
        MemoryProducerCase::RefusedAfterClaim { .. } => unreachable!("handled before dispatch"),
        MemoryProducerCase::Terminal { submit_result } => submit_result,
    };
    let worker = attempt.worker.as_ref().unwrap();
    if !submit_result {
        // No domain outcome is saved yet. Restart must not advance execution.
        drop(reopen(None).await);
        let (still, active) = read_job().await;
        assert_eq!(still, job);
        assert_eq!(active, attempt);
    }
    {
        let allocations = execution.allocations.lock().unwrap();
        let submits = execution.submits.lock().unwrap();
        assert_eq!(allocations.len(), 1);
        assert_eq!(allocations[0].worker_id.to_string(), worker.worker_id);
        assert_eq!(
            submits.as_slice(),
            &[(
                allocations[0].clone(),
                attempt.runtime_run_id.clone().unwrap()
            )]
        );
    }
    // Keep completion domain-owned even in the double: use the real signed
    // Memory routes to persist an actual terminal surface generation receipt.
    use server_api::{
        SubjektivMemoryBackendOperation as Op, SubjektivMemoryBackendRequest,
        SubjektivMemoryBackendResponse as Res, SubjektivSurfaceFailureRequest,
        SubjektivSurfacePrepareRequest,
    };
    let memory_path = server_api::server_api_operations::SubjektivMemoryBackend::METADATA
        .path
        .replace("{workspace_id}", &workspace);
    let call_memory = async |operation| {
        let (status, result) = post(
            &app,
            &memory_path,
            &worker.worker_id,
            serde_json::to_value(SubjektivMemoryBackendRequest { operation }).unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{result}");
        serde_json::from_value::<Res>(result).unwrap()
    };
    use server_api::{
        SubjektivMemoryCandidateCloseAction, SubjektivMemoryCandidateDecision,
        SubjektivMemoryCandidateDecisionRequest,
    };
    let decision = Op::DecideCandidate(SubjektivMemoryCandidateDecisionRequest {
        request_id: "fixture-decision".into(),
        candidate_id: candidate.into(),
        reason: "Synthetic record need not become Memory".into(),
        decision: SubjektivMemoryCandidateDecision::Close {
            action: SubjektivMemoryCandidateCloseAction::Discarded,
            affected_memory: vec![],
        },
    });
    if !submit_result {
        // Serve the same signed, unexpired attempt from a fresh Backend with
        // no process-local owner. Keep the original owner for the positive
        // control: this exact write must succeed there, not on the fresh app.
        let without_owner = reopen(Some(address)).await;
        assert_eq!(read_job().await, (job.clone(), attempt.clone()));
        let (status, denial) = timeout(
            LIMIT,
            post(
                &without_owner,
                &memory_path,
                &worker.worker_id,
                serde_json::to_value(SubjektivMemoryBackendRequest {
                    operation: decision.clone(),
                })
                .unwrap(),
            ),
        )
        .await
        .unwrap();
        assert_eq!(
            status,
            StatusCode::FORBIDDEN,
            "Memory write without live Host owner: {denial}"
        );
        let deadline = chrono::DateTime::parse_from_rfc3339(&attempt.deadline_at).unwrap();
        assert!(
            deadline > chrono::Utc::now(),
            "denial must not rely on expiry"
        );
        assert_eq!(read_job().await, (job.clone(), attempt.clone()));
        assert!(
            memory
                .staging_resolution(&subject, candidate)
                .unwrap()
                .is_none()
        );
        drop(without_owner);
    }
    call_memory(decision).await;
    let disposition = memory
        .staging_resolution(&subject, candidate)
        .unwrap()
        .unwrap();
    let Res::SurfacePrepared(prepared) =
        call_memory(Op::PrepareSurface(SubjektivSurfacePrepareRequest {})).await
    else {
        panic!("missing prepared surface");
    };
    let reason = "fixture-terminal-failure";
    assert!(matches!(
        call_memory(Op::FailSurface(SubjektivSurfaceFailureRequest {
            generation_id: prepared.generation_id.clone(),
            reason_code: reason.into(),
            detail: None
        }))
        .await,
        Res::SurfaceFailed(_)
    ));
    let result = json!({"subject_id":subject,"candidate_ids":[candidate],"surface":{
        "generation_id":prepared.generation_id,"memory_fingerprint":prepared.memory_fingerprint,"availability":"failed","reason_code":reason,
    }});
    if submit_result {
        let expected = job::receipt::ResultIdentity {
            workspace_id: workspace.clone(),
            job_id: job_id.clone(),
            attempt_id: attempt.attempt_id.clone(),
            input_digest: attempt.input_digest.clone(),
            submission_digest: result_digest(&result, job.request.limits.max_result_bytes)
                .unwrap()
                .0,
        };
        let (status, receipt) = post(
            &app,
            &format!("/api/w/{workspace}/workers/self/backend-job-result"),
            &worker.worker_id,
            serde_json::to_value(job::receipt::SubmitResult {
                dispatch_id: "memory-producer-fixture".into(),
                expected: expected.clone(),
                result: result.clone(),
            })
            .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{receipt}");
        assert_eq!(
            serde_json::from_value::<job::receipt::ResultReceipt>(receipt).unwrap(),
            job::receipt::ResultReceipt::Accepted { identity: expected }
        );
    } else {
        assert_eq!(
            db.query_one(
                "SELECT state, result_json FROM backend_jobs WHERE workspace_id=$1 AND job_id=$2",
                &[&workspace, &job_id]
            )
            .await
            .unwrap()
            .get::<_, String>(0),
            "pending"
        );
        // No result POST has ever been sent; startup only reads the saved
        // domain evidence. A repeated restart cannot create another outcome.
        drop(reopen(None).await);
        drop(reopen(None).await);
    }
    let (job, attempt) = catalog_observer
        .pool()
        .transact(async |tx| {
            super::backend_jobs::read_current_job_attempt(tx, &workspace, &job_id).await
        })
        .await
        .unwrap()
        .unwrap();
    assert_eq!(job.state, BackendJobState::Finalizing);
    assert_eq!(
        attempt.result_application_disposition,
        Some(JobResultApplicationDisposition::Applied)
    );
    assert_eq!(
        attempt.result.as_ref().unwrap()["candidate_dispositions"],
        json!([{"candidate_id": candidate, "action": "discarded"}])
    );
    assert_eq!(
        memory
            .staging_resolution(&subject, candidate)
            .unwrap()
            .unwrap()
            .id,
        disposition.id
    );
    assert_eq!(job.result_digest, attempt.result_digest);
    assert_eq!(
        attempt.result.as_ref().unwrap()["surface"],
        result["surface"]
    );
    assert_eq!(execution.allocations.lock().unwrap().len(), 1);
    assert_eq!(execution.submits.lock().unwrap().len(), 1);
    assert_eq!(db.query_one("SELECT count(*) FROM notification_sources WHERE workspace_id=$1 AND role='backend_job'", &[&workspace]).await.unwrap().get::<_,i64>(0), 0);
    assert_eq!(
        db.query_one(
            "SELECT count(*) FROM backend_job_execution_fences WHERE workspace_id=$1 AND job_id=$2",
            &[&workspace, &job_id]
        )
        .await
        .unwrap()
        .get::<_, i64>(0),
        0
    );
    assert_eq!(execution.stops.load(Ordering::Relaxed), 0);
    drop(app);
    stop_initial.take().unwrap()().await;
    traffic.assert_effects(1, 1);
    tasks.shutdown().await;
    pg.stop();
}
