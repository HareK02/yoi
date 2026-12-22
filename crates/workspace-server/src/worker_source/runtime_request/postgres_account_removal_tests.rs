//! Real PG admission and Browser cleanup implementation against a loopback
//! Runtime peer. Inject loss on either side of the peer's freeze effect.
use super::*;
use crate::hosts::RemoteRuntimeConfig;
use crate::store::{WorkerRegistryRecord, WorkspaceRuntimeAuthenticationMode};
use crate::worker_source::{CatalogEndpoint, OpenCatalog};
use axum::{body::to_bytes, extract::Request, http::Method};
use runtime_api::{
    WorkerRemovalFreeze, WorkerRemovalSessionMember, WorkerRetentionExecutionRequest,
    WorkerRetentionExecutionResult, WorkerRetentionReconciliationRequest,
    WorkerRetentionReconciliationResponse, WorkerSessionArchiveManifest,
};
use serde_json::json;
use std::sync::Mutex;
use tokio_postgres::{NoTls, config::Host};

#[path = "pg_fixture.rs"]
mod pg_fixture;

const NOW: &str = "2026-01-01T00:00:00Z";
const RUNTIME: &str = "runtime";
const BINDING: &str = "binding";
const TOKEN: &str = "isolated-cleanup-fixture-bearer";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Fault {
    BeforeFreeze,
    AfterFreeze,
    Reserved,
    WrongFreeze,
    None,
}

struct Peer {
    fault: Fault,
    freezes: Vec<WorkerRetentionExecutionRequest>,
    freeze: Option<WorkerRemovalFreeze>,
    completed: Option<WorkerRetentionExecutionResult>,
    retry_barrier: Option<Arc<tokio::sync::Barrier>>,
    hide_receipt: bool,
    executes: usize,
    completed_queries: usize,
}

impl Peer {
    fn new(fault: Fault) -> Self {
        Self {
            fault,
            freezes: vec![],
            freeze: None,
            completed: None,
            retry_barrier: None,
            hide_receipt: false,
            executes: 0,
            completed_queries: 0,
        }
    }

    async fn serve(
        peer: Arc<Mutex<Self>>,
        record: WorkerRegistryRecord,
        request: Request,
    ) -> Response {
        let path = format!("/v1/workers/{}", record.worker.worker_id);
        let uri = request.uri().path().to_owned();
        if request.method() == Method::GET {
            if uri == path {
                return Json(json!({"worker": {
                    "worker_ref":{"worker_id":record.worker.worker_id},"worker_id":record.worker.worker_id,
                    "status":"stopped","lifecycle":"stopped","execution_metadata_available":true,
                    "workspace_id":record.workspace_id,"profile":{"kind":"builtin","value":"coder"},
                    "profile_source":{"id":"fixture","digest":"digest","size_bytes":0,
                    "source_graph":{"source_count":0,"total_source_bytes":0,"entrypoints":{},"import_count":0}}
                }})).into_response();
            }
            assert_eq!(uri, format!("{path}/retention/inventory"));
            return Json(json!({"worker_id":record.worker.worker_id,"workspace_id":record.workspace_id,
                "runtime_id":RUNTIME,"session_id":null,"segment_ids":[],"session_bytes":0,"diagnostics_bytes":0})).into_response();
        }
        assert_eq!(request.method(), Method::POST);
        let bytes = to_bytes(request.into_body(), 64 * 1024).await.unwrap();
        let route = uri.strip_prefix(&format!("{path}/retention/")).unwrap();
        let mut retry_barrier = None;
        let response = {
            let mut peer = peer.lock().unwrap();
            match route {
                "freeze" => {
                    let input: WorkerRetentionExecutionRequest =
                        serde_json::from_slice(&bytes).unwrap();
                    if let Some(first) = peer.freezes.first() {
                        assert_eq!(
                            first, &input,
                            "retry must use the exact original preparation"
                        );
                    }
                    peer.freezes.push(input.clone());
                    retry_barrier = peer.retry_barrier.clone();
                    match peer.fault {
                        Fault::BeforeFreeze => None,
                        Fault::Reserved => {
                            let problem = runtime_api::control_failure::control_problem(
                                protocol::control_failure::RuntimeControlCause::RecordingExecutionUnconfirmed,
                            ).unwrap();
                            Some(
                                Response::builder()
                                    .status(problem.status)
                                    .header("content-type", problem.content_type)
                                    .body(axum::body::Body::from(problem.body.to_vec()))
                                    .unwrap(),
                            )
                        }
                        fault => {
                            let freeze = peer.freeze.get_or_insert_with(|| WorkerRemovalFreeze {
                                operation_id: input.operation_id,
                                input_fingerprint: input.input_fingerprint,
                                workspace_id: input.workspace_id,
                                source_runtime_id: input.source_runtime_id,
                                worker_id: input.worker_id,
                                members: vec![WorkerRemovalSessionMember {
                                    session_id: session_store::new_session_id(),
                                    active_segment_id: None,
                                    materialized: false,
                                    end: Default::default(),
                                    descriptors: vec![],
                                }],
                            });
                            match fault {
                                Fault::AfterFreeze => None,
                                Fault::WrongFreeze => {
                                    let mut wrong = freeze.clone();
                                    wrong.input_fingerprint = "other-operation".into();
                                    Some(Json(wrong).into_response())
                                }
                                _ => Some(Json(freeze.clone()).into_response()),
                            }
                        }
                    }
                }
                "execute" => {
                    let input: WorkerRetentionExecutionRequest =
                        serde_json::from_slice(&bytes).unwrap();
                    assert_eq!(peer.freezes.first(), Some(&input));
                    assert!(peer.freeze.is_some());
                    peer.executes += 1;
                    assert_eq!(peer.executes, 1);
                    let output = fixture_receipt(input);
                    peer.completed = Some(output);
                    // Lose the execute response too. Completion must use a
                    // new CompletedOnly read, not repeat freeze or execute.
                    None
                }
                "reconcile-completed" => {
                    let input: WorkerRetentionReconciliationRequest =
                        serde_json::from_slice(&bytes).unwrap();
                    assert_eq!(peer.freezes.first(), Some(&input.expected));
                    peer.completed_queries += 1;
                    let output = match peer.completed.clone().filter(|_| !peer.hide_receipt) {
                        Some(receipt) => {
                            WorkerRetentionReconciliationResponse::Completed { receipt }
                        }
                        None => WorkerRetentionReconciliationResponse::NotCompleted,
                    };
                    Some(Json(output).into_response())
                }
                _ => panic!("unexpected fixture Runtime route {route}"),
            }
        };
        if let Some(barrier) = retry_barrier {
            barrier.wait().await;
        }
        match response {
            Some(response) => response,
            // The client times out without receiving a status or a body.
            None => std::future::pending().await,
        }
    }
}

fn fixture_receipt(input: WorkerRetentionExecutionRequest) -> WorkerRetentionExecutionResult {
    WorkerRetentionExecutionResult {
        operation_id: input.operation_id.clone(),
        input_fingerprint: input.input_fingerprint.clone(),
        worker_id: input.worker_id,
        session_disposition: input.session_disposition,
        diagnostics_disposition: input.diagnostics_disposition,
        archive: Some(WorkerSessionArchiveManifest {
            schema_version: 1,
            archive_id: input.archive_id.unwrap(),
            workspace_id: input.workspace_id,
            source_runtime_id: input.source_runtime_id,
            source_worker_id: input.worker_id,
            source_session_id: session_store::new_session_id().to_string(),
            retained_sessions: vec![],
            source_active_segment_id: None,
            segment_ids: vec![],
            source_created_at: input.source_created_at,
            removed_at: input.removed_at,
            archived_at_unix_seconds: 0,
            effective_profile: input.effective_profile,
            retention_class: input.retention_class,
            content_checksum_sha256: "a".repeat(64),
            content_bytes: 0,
            content_file_count: 0,
            policy_id: input.policy_id,
            operation_id: input.operation_id,
            input_fingerprint: input.input_fingerprint,
        }),
        source_removed: true,
        diagnostics_retained: false,
    }
}

fn actor_cleanup(lifecycle: &PostgresWorkerCreate) -> AccountCleanup<'_> {
    let mut headers = HeaderMap::new();
    headers.insert(
        axum::http::header::AUTHORIZATION,
        format!("Bearer {TOKEN}").parse().unwrap(),
    );
    AccountCleanup {
        lifecycle,
        native: lifecycle.native.as_ref().unwrap(),
        account: "owner",
        headers,
        source: protocol::AuthenticatedInputSource::Account {
            account_id: "owner".into(),
        },
    }
}

async fn remove(
    lifecycle: &PostgresWorkerCreate,
    record: &WorkerRegistryRecord,
    operation: Option<&str>,
) -> ApiResult<()> {
    let candidate = cleanup_worker_candidate(record, false, operation.map(str::to_owned), vec![]);
    let mut item = server_api::RuntimeCleanupExecutionResult {
        target_id: candidate.target_id.clone(),
        action: None,
        status: String::new(),
        message: String::new(),
        removal: None,
    };
    actor_cleanup(lifecycle)
        .remove_worker(&candidate, &record.worker, false, &mut item)
        .await
}

#[tokio::test]
#[ignore = "requires the pinned PostgreSQL 17 distribution; run via nix shell .#postgresql-test"]
async fn postgres_account_removal_freeze_resume() {
    use crate::workspace_signing_identity::InMemoryWorkspaceSigningMaterialStore;

    let mut pg = pg_fixture::PgFixture::start().await;
    let config = pg.config();
    let [Host::Unix(socket_dir)] = config.get_hosts() else {
        panic!("not a fixture socket")
    };
    let endpoint = || CatalogEndpoint {
        socket_dir,
        port: config.get_ports()[0],
        database: config.get_dbname().unwrap(),
        user: config.get_user().unwrap(),
        catalog_id: uuid::Uuid::from_u128(1),
    };
    let mut catalog = Arc::new(
        PostgresCatalog::open(endpoint(), OpenCatalog::InitializeEmpty)
            .await
            .unwrap(),
    );
    let (db, connection) = config.connect(NoTls).await.unwrap();
    let driver = tokio::spawn(connection);
    db.batch_execute(
        "SET search_path TO yoi_catalog;
        INSERT INTO accounts VALUES ('owner','user','owner','Owner','t0','t0');
        INSERT INTO users VALUES ('owner-user','owner','owner','Owner','t0','t0');",
    )
    .await
    .unwrap();
    db.execute(
        "INSERT INTO api_tokens(token_id,token_hash,user_id,label,created_at)
        VALUES ('token',$1,'owner-user','fixture',$2)",
        &[&crate::auth::token_hash(TOKEN), &NOW],
    )
    .await
    .unwrap();
    let workspace = catalog
        .create_workspace(
            server_api::WorkspaceCreateRequest {
                display_name: "Removal fixture".into(),
                operation_key: "workspace-create".into(),
                repository: None,
            },
            "owner".into(),
            Arc::new(InMemoryWorkspaceSigningMaterialStore::default()),
        )
        .await
        .unwrap()
        .workspace
        .workspace_id;
    db.execute("INSERT INTO workspace_runtime_bindings VALUES
        ($1,'runtime','Runtime','http://127.0.0.1:1','pk','fp','binding','workspace_identity',$2,$2,NULL)",
        &[&workspace,&NOW]).await.unwrap();
    // Revert only the v14 addition on the private fixture; the Ticket v13
    // schema stays installed. Run the resume cases on the migrated catalog.
    let restore_adopted_v13 = async || {
        db.batch_execute(
            "ALTER TABLE worker_removal_operations DROP COLUMN dispatch_phase;
             UPDATE catalog_identity SET schema_version=13 WHERE singleton;",
        )
        .await
        .unwrap();
    };
    drop(catalog);
    restore_adopted_v13().await;
    catalog = Arc::new(
        PostgresCatalog::open(endpoint(), OpenCatalog::Existing)
            .await
            .unwrap(),
    );
    let phase = async |worker: &str| {
        db.query_opt("SELECT operation_id,dispatch_phase,state FROM worker_removal_operations WHERE worker_id=$1", &[&worker])
            .await.unwrap().map(|row| (row.get::<_, String>(0),row.get::<_, String>(1),row.get::<_, String>(2)))
    };
    // The last case also crosses the migration with an executing removal
    // already present. Its historical dispatch outcome must stay unknown.
    for (fault, migrate_old_executing) in [
        (Fault::BeforeFreeze, false),
        (Fault::AfterFreeze, false),
        (Fault::WrongFreeze, false),
        (Fault::Reserved, false),
        (Fault::BeforeFreeze, true),
    ] {
        let worker_id = uuid::Uuid::now_v7().to_string();
        let grant = CoreWorkerExecutionGrant {
            grant_id: format!("grant-{worker_id}"),
            workspace_id: workspace.clone(),
            creation_operation_id: format!("launch-{worker_id}"),
            runtime_id: RUNTIME.into(),
            worker_id: worker_id.clone(),
            profile: "builtin:coder".into(),
            profile_digest: "fixture-profile-digest".into(),
            assignment: Default::default(),
            reference_encoding: PermissionReferenceEncoding::FeatureSetsV2,
            issuance_ceiling: None,
            source: CoreWorkerGrantSource::Account {
                account_id: "owner".into(),
            },
        };
        catalog
            .reserve_account_worker("owner", &grant, "request", "create", None, None)
            .await
            .unwrap();
        let record = WorkerRegistryRecord {
            workspace_id: workspace.clone(),
            worker: RuntimeWorkerRef::new(RUNTIME, &worker_id),
            display_name: "Cleanup Worker".into(),
            profile: Some(grant.profile.clone()),
            retention_state: "normal".into(),
            transcript_ref: None,
            session_ref: None,
            summary_ref: None,
            diagnostics_ref: None,
            created_at: NOW.into(),
            updated_at: NOW.into(),
        };
        catalog.register_worker(&record, "create").await.unwrap();
        catalog
            .complete_worker_create(&workspace, &record.worker, "create")
            .await
            .unwrap();
        // Seed the retained Account launch binding. The cleanup path must
        // select an ordinary completed launch, not just a registry row.
        db.execute(
            "INSERT INTO core_worker_launch_bindings
             (workspace_id, operation_id, caller_account_id, caller_fingerprint,
              runtime_id, worker_id, grant_id, config_bundle_json)
             VALUES ($1,$2,'owner','fixture-caller',$3,$4,$5,'{}')",
            &[
                &workspace,
                &grant.creation_operation_id,
                &RUNTIME,
                &worker_id,
                &grant.grant_id,
            ],
        )
        .await
        .unwrap();
        let historical_change = format!("old-{worker_id}");
        let history = r#"{"state":"unknown","reason":"response lost"}"#;
        db.execute(
            "INSERT INTO managed_worker_workdir_operations
            VALUES ($1,$2,'account:owner',$3,$4,$5)",
            &[
                &workspace,
                &historical_change,
                &json!({"target":record.worker,"operation_id":historical_change,
                    "alias":"main","expected_connection":null,"desired":null})
                .to_string(),
                &json!({"request_id":"lost-child","expected_generation":"g0",
                    "logical_workdir_attachments":[]})
                .to_string(),
                &history,
            ],
        )
        .await
        .unwrap();

        let peer = Arc::new(Mutex::new(Peer::new(fault)));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let router = Router::new().fallback({
            let peer = peer.clone();
            let record = record.clone();
            move |req: Request| Peer::serve(peer.clone(), record.clone(), req)
        });
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let lifecycle = |catalog: Arc<PostgresCatalog>| {
            let runtime = RemoteWorkerRuntime::new(
                RemoteRuntimeConfig::new(RUNTIME, "fixture", url.clone(), Some("fixture".into()))
                    .with_timeout(std::time::Duration::from_millis(500)),
                workspace.clone(),
                "http://127.0.0.1:8787".into(),
            )
            .unwrap();
            PostgresWorkerCreate::new(
                catalog,
                Some(VerifiedWorkerRuntime {
                    runtime,
                    base_url: url.clone(),
                    binding: WorkspaceRuntimeBinding {
                        workspace_id: workspace.clone(),
                        runtime_id: RUNTIME.into(),
                        binding_id: BINDING.into(),
                        authentication_mode: WorkspaceRuntimeAuthenticationMode::WorkspaceIdentity,
                        display_name: "Runtime".into(),
                        base_url: url.clone(),
                        public_key: "pk".into(),
                        public_key_fingerprint: "fp".into(),
                        created_at: NOW.into(),
                        updated_at: NOW.into(),
                        revoked_at: None,
                    },
                }),
            )
        };
        let error = remove(&lifecycle(catalog.clone()), &record, None)
            .await
            .err()
            .expect("fault must not remove");
        {
            let peer = peer.lock().unwrap();
            assert_eq!(
                (peer.freezes.len(), peer.executes, peer.completed_queries),
                (1, 0, 0),
                "fault {fault:?}, cleanup error: {:?}",
                error.error
            );
            assert_eq!(
                peer.freeze.is_some(),
                matches!(fault, Fault::AfterFreeze | Fault::WrongFreeze)
            );
        }
        if fault == Fault::Reserved {
            assert!(
                phase(&worker_id).await.is_none(),
                "sole initial definite refusal releases the admission"
            );
            assert!(matches!(
                error.error,
                Error::RuntimeControlFailed {
                    cause: protocol::control_failure::RuntimeControlCause::RemovalBlocked,
                    ..
                }
            ));
        } else {
            let (operation, before, state) = phase(&worker_id).await.unwrap();
            assert_eq!(
                (before.as_str(), state.as_str()),
                ("initial_freeze", "executing")
            );
            if migrate_old_executing {
                drop(catalog);
                restore_adopted_v13().await;
            }
            catalog = Arc::new(
                PostgresCatalog::open(endpoint(), OpenCatalog::Existing)
                    .await
                    .unwrap(),
            );
            let resume = lifecycle(catalog.clone());
            assert_eq!(
                catalog
                    .require_no_unsettled_runtime_recovery(true)
                    .await
                    .is_err(),
                migrate_old_executing
            );
            peer.lock().unwrap().fault = Fault::None;
            if migrate_old_executing {
                assert!(remove(&resume, &record, Some(&operation)).await.is_err());
                assert_eq!(phase(&worker_id).await.unwrap().1, "legacy_completed_only");
                let peer = peer.lock().unwrap();
                assert_eq!(
                    (peer.freezes.len(), peer.executes, peer.completed_queries),
                    (1, 0, 1)
                );
            } else {
                assert!(
                    remove(&resume, &record, Some("wrong-operation"))
                        .await
                        .is_err()
                );
                // A retry's explicit refusal cannot cancel an operation whose first
                // freeze request might still be delayed in transport.
                let extra_freeze = if fault == Fault::BeforeFreeze {
                    peer.lock().unwrap().fault = Fault::Reserved;
                    assert!(remove(&resume, &record, Some(&operation)).await.is_err());
                    assert_eq!(phase(&worker_id).await.unwrap().1, "retry_freeze");
                    peer.lock().unwrap().fault = Fault::None;
                    1
                } else {
                    0
                };
                let concurrent = fault == Fault::AfterFreeze;
                if concurrent {
                    {
                        let mut peer = peer.lock().unwrap();
                        peer.retry_barrier = Some(Arc::new(tokio::sync::Barrier::new(2)));
                        peer.hide_receipt = true;
                    }
                    let (a, b) = tokio::join!(
                        remove(&resume, &record, Some(&operation)),
                        remove(&resume, &record, Some(&operation))
                    );
                    assert!(
                        a.is_err() && b.is_err(),
                        "neither retry observed a terminal response"
                    );
                    let mut peer = peer.lock().unwrap();
                    assert_eq!(
                        (peer.freezes.len(), peer.executes, peer.completed_queries),
                        (3, 1, 1)
                    );
                    peer.retry_barrier = None;
                    peer.hide_receipt = false;
                } else {
                    assert!(
                        remove(&resume, &record, Some(&operation)).await.is_err(),
                        "lost execute response is not success"
                    );
                }
                assert_eq!(phase(&worker_id).await.unwrap().1, "retention_claimed");
                let (a, b) = tokio::join!(
                    remove(&resume, &record, Some(&operation)),
                    remove(&resume, &record, Some(&operation))
                );
                assert!(
                    a.is_ok() || b.is_ok(),
                    "at least one exact completion must succeed: {:?} {:?}",
                    a.err(),
                    b.err()
                );
                assert_eq!(
                    phase(&worker_id).await.unwrap(),
                    (
                        operation.clone(),
                        "retention_claimed".into(),
                        "succeeded".into()
                    )
                );
                let row = db.query_one("SELECT count(*) FROM worker_retention_audit_events WHERE operation_id=$1 AND event_kind='worker_removed'", &[&operation]).await.unwrap();
                assert_eq!(row.get::<_, i64>(0), 1);
                let peer = peer.lock().unwrap();
                let contenders = if concurrent { 1 } else { 0 };
                assert_eq!(
                    (peer.freezes.len(), peer.executes),
                    (2 + extra_freeze + contenders, 1)
                );
                assert!((1..=2).contains(&(peer.completed_queries - contenders)));
            }
        }
        let history_after: String = db
            .query_one(
                "SELECT state_json FROM managed_worker_workdir_operations WHERE operation_id=$1",
                &[&historical_change],
            )
            .await
            .unwrap()
            .get(0);
        assert_eq!(history_after, history);
        server.abort();
    }
    driver.abort();
    pg.stop();
}
