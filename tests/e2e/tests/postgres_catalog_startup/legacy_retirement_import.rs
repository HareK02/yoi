//! Exact import and startup checks against an unmodified synthetic archive
//! produced by the SQLite product's normal Worker retirement routes. The
//! successor fixture serves a fresh copy through the legacy filesystem Runtime
//! with ordinary Workspace authentication. The response-loss scenario forwards
//! the one execution but withholds its receipt; no test then resends it.

use std::time::Instant;

use sha2::{Digest, Sha256};
use yoi_workspace_server::worker_source::PostgresCatalog;

use super::{recovery::Listener, workspace_import::endpoint, *};

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires a fenced synthetic SQLite archive with ordinary Worker retirement history"]
async fn raw_sqlite_ordinary_retirement_import() {
    tokio::time::timeout(Duration::from_secs(90), async {
        let source = PathBuf::from(std::env::var_os("YOI_E2E_SQLITE_RETIREMENT_ARCHIVE").unwrap());
        let before = Sha256::digest(fs::read(&source).unwrap());
        let product = Product::new();
        let http = Client::builder().timeout(WAIT).no_proxy().retry(reqwest::retry::never())
            .redirect(reqwest::redirect::Policy::none()).build().unwrap();
        let mut cluster = PgFixture::start().await;
        let pg = cluster.config();
        let config = product.config("retirement-import.toml", &pg, CATALOG_ID);
        let start = Instant::now();
        PostgresCatalog::import_synthetic_sqlite_workspace(&source, endpoint(&pg)).await.unwrap();
        PostgresCatalog::verify_synthetic_sqlite_workspace(&source, endpoint(&pg)).await.unwrap();
        eprintln!("retirement import + independent exact comparison: {} ms", start.elapsed().as_millis());
        let (db, connection) = pg.connect(NoTls).await.unwrap();
        let driver = tokio::spawn(connection);

        // Read only the known synthetic keys and state, never raw receipts,
        // observations, auth material, or archive/diagnostics contents.
        let rows = db.query("SELECT k.resource_key,s.state,r.state,r.failure_category,
            (w.worker_id IS NOT NULL), (a.archive_id IS NOT NULL), (t.operation_id IS NOT NULL),
            s.singleton_generation, g.revoked
          FROM yoi_catalog.worker_create_reservations s
          JOIN yoi_catalog.workspace_resource_keys k ON k.workspace_id=s.workspace_id
             AND k.resource_kind='worker' AND k.resource_id=upper(encode(convert_to(s.runtime_id,'UTF8'),'hex')) || ':' || upper(encode(convert_to(s.worker_id,'UTF8'),'hex'))
          JOIN yoi_catalog.core_worker_execution_grants g ON g.workspace_id=s.workspace_id
             AND g.creation_operation_id=s.allocation_key
          LEFT JOIN yoi_catalog.legacy_worker_removal_operations r ON (r.workspace_id,r.runtime_id,r.worker_id)=(s.workspace_id,s.runtime_id,s.worker_id)
          LEFT JOIN yoi_catalog.worker_registry w ON (w.workspace_id,w.runtime_id,w.worker_id)=(s.workspace_id,s.runtime_id,s.worker_id)
          LEFT JOIN yoi_catalog.legacy_worker_session_archives a ON a.operation_id=r.operation_id
          LEFT JOIN yoi_catalog.legacy_worker_tombstones t ON t.operation_id=r.operation_id
          ORDER BY k.sequence", &[]).await.unwrap();
        assert_eq!(rows.len(), 4);
        for (row, expected) in rows.iter().zip([
            ("W-1", "removed", Some("succeeded"), None, false, true, true, Some(1)),
            ("W-2", "created", Some("failed"), Some("runtime_retention_failed"), true, false, false, None),
            ("W-3", "created", Some("executing"), None, true, false, false, None),
            ("W-4", "created", None, None, true, false, false, Some(2)),
        ]) {
            assert_eq!((row.get::<_, &str>(0), row.get::<_, &str>(1), row.get::<_, Option<&str>>(2),
                row.get::<_, Option<&str>>(3), row.get::<_, bool>(4), row.get::<_, bool>(5),
                row.get::<_, bool>(6), row.get::<_, Option<i64>>(7)), expected);
            assert_eq!(row.get::<_, i32>(8), 0, "preserve the saved revocation bit");
        }
        let sequence: i64 = db.query_one("SELECT next_sequence FROM yoi_catalog.workspace_resource_key_counters
            WHERE resource_kind='worker'", &[]).await.unwrap().get(0);
        assert_eq!(sequence, 5);
        let active: bool = db.query_one("SELECT bool_or(reauthorized) FROM yoi_catalog.legacy_workspace_runtime_bindings", &[])
            .await.unwrap().get(0);
        assert!(!active);
        let start = Instant::now();
        let first = Listener::ready(product.serve(&config, false), &http).await;
        first.fence(false).await;
        let restarted = Listener::ready(product.serve(&config, false), &http).await;
        restarted.fence(false).await;
        PostgresCatalog::verify_synthetic_sqlite_workspace(&source, endpoint(&pg)).await.unwrap();
        assert_eq!(Sha256::digest(fs::read(&source).unwrap()), before);
        eprintln!("retirement startup + restart with shared SQLite blocked + exact reconciliation: {} ms", start.elapsed().as_millis());
        drop(db);
        driver.await.unwrap().unwrap();
        cluster.stop();
        product.finish();
    }).await.expect("retirement import rehearsal deadline exceeded");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires the fenced synthetic SQLite archive, its owner token, signing material and successor fixture"]
async fn raw_sqlite_worker_retires_after_explicit_runtime_replacement() {
    raw_sqlite_retirement_continuation(RemovalOutcome::Deleted).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires an independent fenced synthetic archive and successor configured to lose the one retirement receipt"]
async fn raw_sqlite_worker_retirement_stays_executing_after_receipt_loss() {
    raw_sqlite_retirement_continuation(RemovalOutcome::ReceiptLost).await;
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RemovalOutcome {
    Deleted,
    ReceiptLost,
}

async fn raw_sqlite_retirement_continuation(expected: RemovalOutcome) {
    use std::process::Stdio;
    use tokio::io::{AsyncBufReadExt, BufReader};
    use yoi_workspace_server::workspace_signing_identity::{
        FsWorkspaceSigningMaterialStore, WorkspaceSigningMaterialStore,
    };

    tokio::time::timeout(Duration::from_secs(150), async {
        let fixture_path = |name| PathBuf::from(std::env::var_os(name).unwrap());
        let source = fixture_path("YOI_E2E_SQLITE_RETIREMENT_ARCHIVE");
        // Runtime stores use the Backend issuer origin as part of the Workspace
        // owner identity. The old Server is fenced; reuse that same address,
        // not a different issuer or a rewritten local ownership record.
        let runtime_snapshot: Value = serde_json::from_slice(&fs::read(
            source.parent().unwrap().join("runtime-store/runtime.json"),
        ).unwrap()).unwrap();
        // Unlike graceful process shutdown, the Runtime's management Stop
        // persists a stopped state on reopen. Authenticated reads may still
        // pass but this store cannot execute retirement. Do not start a
        // continuation or edit the snapshot to make it eligible.
        assert_eq!(runtime_snapshot["status"], "running", "fenced store must not be administratively stopped");
        let owners = runtime_snapshot["workspace_owners"].as_object().unwrap();
        assert_eq!(owners.len(), 1);
        let backend = owners.values().next().unwrap().as_str().unwrap();
        let address = backend.strip_prefix("http://").unwrap();
        let socket: std::net::SocketAddr = address.parse().unwrap();
        assert!(socket.ip().is_loopback() && socket.port() != 0);
        let token = fs::read_to_string(fixture_path("YOI_E2E_RETIREMENT_OWNER_FILE")).unwrap();
        let token = token.trim();
        let product = Product::new();
        let mut cluster = PgFixture::start().await;
        let pg = cluster.config();
        let config = product.config("retirement-continuation.toml", &pg, CATALOG_ID);
        let before = Sha256::digest(fs::read(&source).unwrap());
        PostgresCatalog::import_synthetic_sqlite_workspace(&source, endpoint(&pg)).await.unwrap();
        PostgresCatalog::verify_synthetic_sqlite_workspace(&source, endpoint(&pg)).await.unwrap();
        let (db, connection) = pg.connect(NoTls).await.unwrap();
        let driver = tokio::spawn(connection);
        let signing: String = db.query_one("SELECT private_material_ref FROM yoi_catalog.workspace_signing_identities WHERE state='active'", &[]).await.unwrap().get(0);
        let original_material = FsWorkspaceSigningMaterialStore::new(fixture_path("YOI_E2E_RETIREMENT_SIGNING_DIR"));
        let materials = FsWorkspaceSigningMaterialStore::new(product.signing_material_dir(CATALOG_ID));
        let material = original_material.load(&signing).unwrap().unwrap();
        materials.put_if_absent(&signing, &material).unwrap();
        let serve = || product.command(&["serve", "--listen", address, "--catalog-validation", config.to_str().unwrap()]);
        let http = Client::builder().timeout(WAIT).no_proxy().retry(reqwest::retry::never())
            .redirect(reqwest::redirect::Policy::none()).build().unwrap();
        let cold = Listener::ready(serve(), &http).await;
        let mut successor = tokio::process::Command::new(fixture_path("YOI_E2E_RETIREMENT_PYTHON"))
            .arg("-B").arg(fixture_path("YOI_E2E_RETIREMENT_SUCCESSOR"))
            .arg("serve").arg(std::env::var("YOI_E2E_RETIREMENT_CASE").unwrap()).arg(backend)
            .arg("--source-case").arg(source.parent().and_then(Path::file_name).unwrap())
            .stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().unwrap();
        // On failure the private control pipe closes, fencing the fixture. Do
        // not resend an unacknowledged registration or cleanup execution.
        let hold = successor.stdin.take().unwrap();
        let mut stdout = BufReader::new(successor.stdout.take().unwrap());
        let mut line = String::new();
        tokio::time::timeout(Duration::from_secs(20), stdout.read_line(&mut line)).await.unwrap().unwrap();
        let ready: Value = serde_json::from_str(&line).expect("successor did not start");
        assert_eq!(ready["ready"], true);
        let private_json = |file: &str| -> Value {
            serde_json::from_slice(&fs::read(file).unwrap()).unwrap()
        };
        let registration = private_json(ready["registration"].as_str().unwrap());
        let case = private_json(ready["case"].as_str().unwrap());
        let workspace = case["workspace_id"].as_str().unwrap();
        let runtime = case["runtime_id"].as_str().unwrap();
        let runtime_origin = ready["endpoint"].as_str().unwrap();
        let old_binding = registration["expected_binding_id"].as_str().unwrap();
        let saved_key: String = db.query_one("SELECT public_key FROM yoi_catalog.workspace_runtime_bindings WHERE workspace_id=$1 AND runtime_id=$2", &[&workspace,&runtime]).await.unwrap().get(0);
        let register = |payload: &Value| http.post(format!("{backend}/api/w/{workspace}/runtimes")).json(payload);
        assert_eq!(register(&registration).send().await.unwrap().status(), StatusCode::UNAUTHORIZED);
        let mut wrong = registration.clone();
        wrong["public_bundle"]["identity_id"] = json!("unregistered-test-runtime");
        assert_eq!(register(&wrong).bearer_auth(token).send().await.unwrap().status(), StatusCode::NOT_FOUND);
        let mut wrong = registration.clone();
        wrong["expected_binding_id"] = json!("stale-test-generation");
        assert_eq!(register(&wrong).bearer_auth(token).send().await.unwrap().status(), StatusCode::CONFLICT);
        let mut wrong = registration.clone();
        wrong["public_bundle"]["public_key"] = json!(saved_key);
        assert_eq!(register(&wrong).bearer_auth(token).send().await.unwrap().status(), StatusCode::CONFLICT);
        let accepted = register(&registration).bearer_auth(token).send().await.unwrap();
        assert_eq!(accepted.status(), StatusCode::OK);
        let accepted: server_api::WorkspaceRuntimeResource = accepted.json().await.unwrap();
        assert_eq!(accepted.runtime.runtime_id, runtime);
        let observed_binding = accepted.management.binding.unwrap();
        let new_binding = observed_binding.binding_id.as_str();
        assert_ne!(new_binding, old_binding);
        cold.fence(false).await;
        let mut doc = fs::read_to_string(&config).unwrap();
        doc.push_str(&format!("\nisolated_runtime = {:?}\n", runtime_origin.strip_prefix("http://").unwrap()));
        fs::write(&config, doc).unwrap();
        let started = Listener::ready(serve(), &http).await;
        let cleanup = format!("{backend}/api/w/{workspace}/runtimes/{runtime}");
        let plan = || async {
            let response = http.get(format!("{cleanup}/cleanup-plan")).bearer_auth(token).send().await.unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            response.json::<server_api::RuntimeCleanupPlanResponse>().await.unwrap()
        };
        let worker_id = |key| case["worker_ids"][key].as_str().unwrap();
        let check_protected = |plan: &server_api::RuntimeCleanupPlanResponse| {
            assert_eq!(plan.workspace_id, workspace);
            assert_eq!(plan.runtime_id, runtime);
            assert!(plan.workers.iter().all(|w| w.worker_id != worker_id("W-1")));
            for key in ["W-2", "W-3"] {
                let row = plan.workers.iter().find(|w| w.worker_id == worker_id(key)).unwrap();
                assert!(row.blocking_reason.as_deref().unwrap().contains("Historical Worker removal"));
                assert!(row.removal_operation_id.is_none());
            }
        };
        let initial = plan().await;
        check_protected(&initial);
        let w4 = worker_id("W-4");
        let row = initial.workers.iter().find(|w| w.worker_id == w4).unwrap();
        assert!(row.blocking_reason.is_none() && row.removal_operation_id.is_none());
        let result = http.post(format!("{cleanup}/cleanup-executions")).bearer_auth(token)
            .json(&json!({"expected_plan_digest":initial.digest,"worker_target_ids":[&row.target_id]}))
            .send().await.unwrap();
        assert_eq!(result.status(), StatusCode::OK);
        let result: server_api::RuntimeCleanupExecutionResponse = result.json().await.unwrap();
        assert_eq!(result.results.len(), 1);
        assert_eq!(result.results[0].target_id, row.target_id);
        let deleted = expected == RemovalOutcome::Deleted;
        assert_eq!(result.results[0].status, if deleted { "deleted" } else { "unknown" });
        if !deleted {
            assert!(result.results[0].message.contains("worker_removal_outcome_unconfirmed"));
        }
        // Observe the newly admitted operation before restart. No POST is
        // allowed after an unknown result, even to check whether it committed.
        let read_removal = || async {
            db.query_one("SELECT operation_id,state,completion_fingerprint IS NOT NULL
                 FROM yoi_catalog.worker_removal_operations
                 WHERE workspace_id=$1 AND runtime_id=$2 AND worker_id=$3", &[&workspace,&runtime,&w4]).await.unwrap()
        };
        let admitted = read_removal().await;
        let operation: String = admitted.get(0);
        let state = if deleted { "succeeded" } else { "executing" };
        assert_eq!((admitted.get::<_, &str>(1), admitted.get::<_, bool>(2)), (state, deleted));
        started.fence(false).await;
        let restarted = Listener::ready(serve(), &http).await;
        let after = plan().await;
        check_protected(&after);
        let target = after.workers.iter().find(|w| w.worker_id == w4);
        if deleted {
            assert!(target.is_none());
        } else {
            assert_eq!(target.unwrap().removal_operation_id.as_deref(), Some(operation.as_str()));
        }
        let retained = read_removal().await;
        assert_eq!((retained.get::<_, &str>(0), retained.get::<_, &str>(1), retained.get::<_, bool>(2)),
            (operation.as_str(), state, deleted));
        let saved = db.query_one("SELECT r.legacy_launch,r.runtime_binding_id,g.revoked,s.state,
             NOT EXISTS(SELECT 1 FROM yoi_catalog.worker_registry w WHERE (w.workspace_id,w.runtime_id,w.worker_id)=(r.workspace_id,r.runtime_id,r.worker_id)),
             (SELECT count(*) FROM yoi_catalog.legacy_worker_removal_operations),
             (SELECT next_sequence FROM yoi_catalog.workspace_resource_key_counters WHERE workspace_id=$1 AND resource_kind='worker'),
             EXISTS(SELECT 1 FROM yoi_catalog.worker_session_archives a JOIN yoi_catalog.worker_tombstones t
               USING (workspace_id, runtime_id, worker_id, operation_id, archive_id)
               WHERE a.operation_id=r.operation_id AND a.archive_id=r.archive_id),
             EXISTS(SELECT 1 FROM yoi_catalog.worker_singleton_owners l
               WHERE (l.workspace_id,l.runtime_id,l.worker_id,l.singleton_key,l.generation)
                 =(s.workspace_id,s.runtime_id,s.worker_id,s.singleton_key,s.singleton_generation) AND l.generation=2)
             FROM yoi_catalog.worker_removal_operations r
             JOIN yoi_catalog.worker_create_reservations s USING (workspace_id,runtime_id,worker_id)
             JOIN yoi_catalog.core_worker_execution_grants g USING (workspace_id,runtime_id,worker_id)
             WHERE r.workspace_id=$1 AND r.runtime_id=$2 AND r.worker_id=$3", &[&workspace,&runtime,&w4]).await.unwrap();
        assert_eq!((saved.get::<_, bool>(0),saved.get::<_, &str>(1),saved.get::<_, i32>(2),
            saved.get::<_, &str>(3),saved.get::<_, bool>(4),saved.get::<_, i64>(5),saved.get::<_, i64>(6),saved.get::<_, bool>(7)),
            (true,new_binding,i32::from(deleted),if deleted { "removed" } else { "created" },deleted,3,5,deleted));
        if !deleted {
            assert!(saved.get::<_, bool>(8), "unknown result must preserve singleton ownership");
        }
        assert_eq!(Sha256::digest(fs::read(&source).unwrap()), before);
        restarted.fence(false).await;
        drop(hold);
        assert!(tokio::time::timeout(Duration::from_secs(25), successor.wait()).await.unwrap().unwrap().success());
        drop(db);
        driver.await.unwrap().unwrap();
        cluster.stop();
        product.finish();
    }).await.expect("retirement continuation rehearsal deadline exceeded");
}
