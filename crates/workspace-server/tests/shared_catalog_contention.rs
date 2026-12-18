//! Shared-catalog contrast on a fresh, file-backed SQLite DB. The actual Server
//! proof verifier and catalog executor share a database with the Ticket backend,
//! not a connection or execution lane. The Ticket route and transport are out of
//! scope. The mutation hook only observes and gates a real uncommitted update.

use std::{
    sync::{Arc, Mutex, mpsc},
    time::{Duration, Instant},
};

use ticket::{
    NewTicket, SqliteTicketBackend, TicketBackend, TicketCaseAction, TicketCaseUpdate,
    TicketClosureReason, TicketError, TicketIdOrSlug, TicketState, ticket_content_digest,
};
use tokio::{sync::oneshot, time::timeout};
use worker_runtime::auth::{
    BACKEND_RESOURCE_FETCH_PERMISSION, RuntimeIdentityMaterial, RuntimeRequestSourceSigner,
    request_body_digest,
};
use yoi_workspace_server::{
    Error,
    db_executor::{DbExecutor, DbExecutorLimits},
    server::ServerConfig,
    store::{
        AccountRecord, ControlPlaneStore, SqliteWorkspaceStore, WorkspaceRecord,
        WorkspaceRuntimeAuthenticationMode, WorkspaceRuntimeBinding,
    },
    worker_source::verify_runtime_request_source_proof_with_store,
};

const WORKSPACE: &str = "019d0000-0000-7000-8000-0000000000aa";
const PATH: &str = "/api/runtime/v1/resources/fetch";
const LIMIT: Duration = Duration::from_secs(8);

#[tokio::test]
async fn sqlite_ticket_writer_prevents_signed_jti_commit_until_release() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("catalog.db");
    let connect = || {
        Arc::new(
            SqliteWorkspaceStore::open(&path)
                .unwrap()
                .with_db_executor(DbExecutor::new(DbExecutorLimits::default()).unwrap()),
        )
    };
    let store = connect();
    store
        .upsert_account(&AccountRecord {
            account_id: "synthetic-owner".into(),
            kind: "user".into(),
            handle: "owner".into(),
            display_name: "Synthetic Owner".into(),
            created_at: "1".into(),
            updated_at: "1".into(),
        })
        .unwrap();
    let workspace = WorkspaceRecord {
        workspace_id: WORKSPACE.into(),
        owner_account_id: "synthetic-owner".into(),
        display_name: "Synthetic Workspace".into(),
        state: "active".into(),
        created_at: "1".into(),
        updated_at: "1".into(),
    };
    store.upsert_workspace(&workspace).await.unwrap();
    let identity = RuntimeIdentityMaterial::generate("synthetic-runtime").unwrap();
    store
        .upsert_workspace_runtime_binding_record(
            WorkspaceRuntimeBinding {
                workspace_id: WORKSPACE.into(),
                runtime_id: "synthetic-runtime".into(),
                display_name: "Synthetic Runtime".into(),
                base_url: "http://127.0.0.1:1".into(),
                public_key: identity.public_key.clone(),
                public_key_fingerprint: String::new(),
                binding_id: String::new(),
                authentication_mode: WorkspaceRuntimeAuthenticationMode::WorkspaceIdentity,
                created_at: "1".into(),
                updated_at: "1".into(),
                revoked_at: None,
            },
            false,
        )
        .await
        .unwrap();
    let mut config = ServerConfig::local_dev(root.path(), workspace);
    config.database_path = path.clone();
    config.data_root = root.path().into();
    config.embedded_runtime_store_root = root.path().join("runtime");
    config.backend_base_url = Some("synthetic-server".into());
    let second = connect();
    let tickets = SqliteTicketBackend::open_verified(&path, WORKSPACE).unwrap();
    let id = tickets
        .create(NewTicket::new("Synthetic ticket"))
        .unwrap()
        .id;
    let read = || tickets.show(TicketIdOrSlug::Id(id.clone())).unwrap();
    let before = read();
    let first = TicketCaseUpdate {
        expected_content_digest: ticket_content_digest(&before),
        expected_state: TicketState::Open,
        expected_closure_operation_key: None,
        operation_key: "synthetic-first".into(),
        action: TicketCaseAction::Close {
            reason: TicketClosureReason::NotPlanned,
        },
        explanation: "Synthetic decision".into(),
        references: Vec::new(),
        author: Some("synthetic-owner".into()),
    };
    let competing = TicketCaseUpdate {
        operation_key: "synthetic-second".into(),
        ..first.clone()
    };
    let lane = DbExecutor::new(DbExecutorLimits {
        workers: 2.try_into().unwrap(),
        queued: 16.try_into().unwrap(),
    })
    .unwrap();
    let (staged, staged_rx) = oneshot::channel();
    let (release, release_rx) = mpsc::channel();
    let gate = Mutex::new(Some((staged, release_rx)));
    let writer = tickets.clone().with_mutation_hook(Arc::new(move |conn, _| {
        assert!(!conn.is_autocommit());
        let fk = conn.execute(
            "INSERT INTO typed_ticket_labels VALUES (?1, 'absent-ticket', 0, 'orphan')",
            [WORKSPACE],
        );
        assert!(matches!(fk, Err(rusqlite::Error::SqliteFailure(code, _))
            if code.extended_code == rusqlite::ffi::SQLITE_CONSTRAINT_FOREIGNKEY));
        let (staged, release_rx) = gate.lock().unwrap().take().unwrap();
        staged
            .send(Instant::now())
            .map_err(|_| TicketError::Conflict("test observer dropped".into()))?;
        release_rx
            .recv_timeout(LIMIT * 2)
            .map_err(|_| TicketError::Conflict("test writer not released".into()))
    }));
    let writer_id = id.clone();
    let writer_lane = lane.clone();
    let writer_job = tokio::spawn(async move {
        writer_lane
            .run(move || {
                let ticket = writer.update_case(&writer_id, first)?;
                Ok::<_, Error>((ticket, Instant::now()))
            })
            .await
    });
    let staged_at = timeout(LIMIT, staged_rx).await.unwrap().unwrap();
    let uncommitted = read();
    assert_eq!(uncommitted.meta.workflow_state, TicketState::Open);
    assert_eq!(uncommitted.case_history.len(), before.case_history.len());

    let observer =
        rusqlite::Connection::open_with_flags(&path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .unwrap();
    let count = || {
        observer
            .query_row(
                "SELECT COUNT(*) FROM worker_mutation_source_proof_jtis",
                [],
                |row| row.get::<_, i64>(0),
            )
            .unwrap()
    };
    let proof = RuntimeRequestSourceSigner::from_identity(&identity)
        .issue(
            "synthetic-server",
            WORKSPACE,
            None,
            BACKEND_RESOURCE_FETCH_PERMISSION,
            "POST",
            PATH,
            b"{}",
            chrono::Utc::now().timestamp(),
            60,
        )
        .unwrap();
    let digest = request_body_digest(b"{}");
    let verify = |store: Arc<SqliteWorkspaceStore>| {
        verify_runtime_request_source_proof_with_store(
            store,
            &config,
            &proof,
            WORKSPACE,
            BACKEND_RESOURCE_FETCH_PERMISSION,
            "POST",
            PATH,
            &digest,
        )
    };
    let submit_at = Instant::now();
    // Wait for the actual verifier error, not the harness timeout. This leg
    // deliberately leaves the default SQLite busy policy in force.
    let blocked = timeout(LIMIT, verify(store.clone()))
        .await
        .unwrap()
        .unwrap_err();
    let blocked_at = Instant::now();
    assert!(blocked.is_availability_error());
    assert_eq!(count(), 0);
    assert!(!writer_job.is_finished());

    let competitor = tickets.clone();
    let competitor_id = id.clone();
    let (entered, entered_rx) = oneshot::channel();
    let loser = tokio::spawn(async move {
        lane.run(move || {
            let _ = entered.send(());
            competitor
                .update_case(&competitor_id, competing)
                .map_err(Error::from)
        })
        .await
    });
    timeout(LIMIT, entered_rx).await.unwrap().unwrap();
    release.send(()).unwrap();
    let (winner, committed_at) = timeout(LIMIT, writer_job).await.unwrap().unwrap().unwrap();
    let loser = timeout(LIMIT, loser).await.unwrap().unwrap();
    assert!(matches!(
        loser,
        Err(Error::Ticket(TicketError::StaleWorkflowState { .. }))
    ));
    let after = read();
    assert_eq!(after.meta.workflow_state, TicketState::Closed);
    assert_eq!(after.case_history.len(), before.case_history.len() + 1);
    assert_eq!(after.closure_operation_key, winner.closure_operation_key);
    assert_eq!(
        after.closure_operation_key.as_deref(),
        Some("synthetic-first")
    );

    // The blocked attempt did not spend the proof. Offer the same signed JTI
    // concurrently to two independently opened Server connections after release.
    let (a, b) = timeout(LIMIT, async { tokio::join!(verify(store), verify(second)) })
        .await
        .unwrap();
    let (accepted, rejected) = match (a, b) {
        (Ok(source), Err(error)) | (Err(error), Ok(source)) => (source, error),
        (a, b) => panic!(
            "expected exactly one authorization: accepted {}, {}",
            a.is_ok(),
            b.is_ok()
        ),
    };
    assert_eq!(accepted.runtime_id, "synthetic-runtime");
    assert!(!rejected.is_availability_error());
    assert_eq!(count(), 1);
    eprintln!(
        "SQLite controlled sample: proof submit to unavailable={:?}; Ticket staged to committed={:?}; Ticket committed to observed JTI race={:?}",
        blocked_at.duration_since(submit_at),
        committed_at.duration_since(staged_at),
        committed_at.elapsed()
    );
}
