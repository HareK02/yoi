//! The fixture driver may use test support, but both commands run the supplied
//! separately built distribution binary with no inherited Host environment.

use super::*;
use crate::workspace_signing_identity::{
    FsWorkspaceSigningMaterialStore, WorkspaceSigningMaterialStore,
    WorkspaceSigningPrivateMaterial, public_key_fingerprint,
};
use sha2::{Digest, Sha256};
use std::{fs, path::Path, time::Duration};
use yoi_e2e::ProcessFixture;

const WAIT: Duration = Duration::from_secs(20);
const TOKEN: &str = "synthetic-rehearsal-consumed-token";
const WAL_TITLE: &str = "durable ticket title present only in the stopped WAL";

struct Product {
    fixture: ProcessFixture,
    binary: PathBuf,
    config: PathBuf,
    barrier: PathBuf,
}

impl Product {
    fn new(config: &tokio_postgres::Config, var: &str) -> Self {
        let fixture = ProcessFixture::new("fully-populated-catalog-import").unwrap();
        let binary =
            fs::canonicalize(std::env::var_os(var).expect("supply a product binary")).unwrap();
        let barrier = fixture.root().join("no-legacy-sqlite");
        fs::write(&barrier, b"not a directory").unwrap();
        let [Host::Unix(socket)] = config.get_hosts() else {
            panic!("not a private socket")
        };
        let signing = fixture.root().join("signing");
        let path = fixture.root().join("catalog.toml");
        let doc = toml::toml! {
            socket_dir = (socket.to_str().unwrap())
            port = (i64::from(config.get_ports()[0]))
            user = (config.get_user().unwrap())
            database = (config.get_dbname().unwrap())
            catalog_id = (endpoint(config).catalog_id.to_string())
            signing_material_dir = (signing.to_str().unwrap())
        };
        fs::write(&path, doc.to_string()).unwrap();
        Self {
            fixture,
            binary,
            config: path,
            barrier,
        }
    }

    fn bind_host(&self, root: &Path) {
        let mut doc: toml::Table = fs::read_to_string(&self.config).unwrap().parse().unwrap();
        doc.insert("drive_data_root".into(), root.to_str().unwrap().into());
        fs::write(&self.config, doc.to_string()).unwrap();
    }

    fn command(&self, args: &[&str]) -> yoi_e2e::ProductCliProcess {
        let mut args = args.to_vec();
        args.extend(["--postgres-catalog", self.config.to_str().unwrap()]);
        self.fixture
            .spawn_private_product(&self.binary, &args, &self.barrier)
            .unwrap()
    }

    fn import(&self, source: &Path) -> std::process::Output {
        self.command(&["import-sqlite", "--source", source.to_str().unwrap()])
            .collect_private_output(WAIT)
            .unwrap()
    }

    fn assert_serve_refused(&self, expected: &str) {
        let result = self
            .command(&["serve", "--listen", "127.0.0.1:0"])
            .collect_private_output(WAIT)
            .unwrap();
        let reason = String::from_utf8_lossy(&result.stderr);
        assert_eq!(result.status.code(), Some(1), "{reason}");
        assert!(reason.contains(expected), "expected {expected}: {reason}");
        eprintln!("Product startup refusal: {}", reason.trim());
    }
}

fn signing_and_read_fixture(db: &Connection, signing_root: &Path) {
    let key = WorkspaceSigningPrivateMaterial::generate("workspace", "WK-fixture").unwrap();
    let public = key
        .validate_and_public_key("workspace", "WK-fixture")
        .unwrap();
    let fingerprint = public_key_fingerprint(&public).unwrap();
    FsWorkspaceSigningMaterialStore::new(signing_root.into())
        .put_if_absent("fixture-signer-ref", &key)
        .unwrap();
    db.execute(
        "UPDATE workspace_signing_identities SET public_key=?1,public_key_fingerprint=?2",
        (&public, &fingerprint),
    )
    .unwrap();
    db.execute(
        "UPDATE workspace_signing_identity_audit SET public_key_fingerprint=?1",
        [&fingerprint],
    )
    .unwrap();
    // Exactly the existing token record, usable for these synthetic readbacks.
    db.execute(
        "UPDATE api_tokens SET expires_at=NULL WHERE token_id='authority-token-consumed'",
        [],
    )
    .unwrap();
}

const WORKDIR_REQUEST_ID: &str = "product-rehearsal-pending-workdir";
const OPT_IN_REQUEST_ID: &str = "product-rehearsal-legacy-opt-in";
const OPT_IN_WORKDIR: &str = "storage-legacy-opt-in";
const WORKDIR_REASON: &str = "test removal";

fn seed_workdir_receipt(db: &Connection) -> (String, String) {
    let account: String = db
        .query_row(
            "SELECT owner_account_id FROM workspaces WHERE workspace_id='workspace'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    let actor = format!("account:{account}");
    let mut record = crate::store::WorkdirRegistryRecord {
        workspace_id: "workspace".into(),
        workdir_id: "storage-removing".into(),
        display_name: None,
        source: crate::store::WorkdirRegistrySource::Repository {
            runtime_id: "external".into(),
            repository_id: "storage-repository".into(),
        },
        creation_selector: None,
        creation_ref: None,
        creation_tree: None,
        current_selector: None,
        current_ref: None,
        current_tree: None,
        observed_at_epoch_seconds: None,
        materialization_status: "present".into(),
        cleanliness: "unknown".into(),
        created_at: "t0".into(),
        updated_at: "t4".into(),
    };
    let intent = crate::workdir_removal::workdir_removal_intent(
        &record,
        &actor,
        WORKDIR_REASON,
        WORKDIR_REQUEST_ID,
    )
    .unwrap();
    assert_eq!(
        db.execute(
            "UPDATE workdir_removal_operations SET operation_id=?1,request_fingerprint=?2,
        materialization_fingerprint=?3,source_actor=?4 WHERE operation_id='storage-remove-pending'",
            (
                &intent.operation_id,
                &intent.request_fingerprint,
                &intent.materialization_fingerprint,
                &intent.source_actor
            )
        )
        .unwrap(),
        1
    );
    assert_eq!(
        db.execute(
            "INSERT INTO workdir_registry
            (workspace_id,workdir_id,source_kind,runtime_id,repository_id,
             materialization_status,cleanliness,created_at,updated_at)
         SELECT workspace_id,?1,source_kind,runtime_id,repository_id,
                materialization_status,cleanliness,created_at,updated_at
         FROM workdir_registry WHERE workspace_id='workspace' AND workdir_id='storage-removing'",
            [OPT_IN_WORKDIR],
        )
        .unwrap(),
        1
    );
    record.workdir_id = OPT_IN_WORKDIR.into();
    let current_intent = crate::workdir_removal::workdir_removal_intent(
        &record,
        &actor,
        WORKDIR_REASON,
        OPT_IN_REQUEST_ID,
    )
    .unwrap();
    // The removed option extended the historical request preimage, not the
    // operation-ID namespace. Encode the genuine old fingerprint only in the
    // fixture; no product parser or replay path accepts the option.
    let old_bytes = serde_json::to_vec(&serde_json::json!([
        record.workspace_id,
        record.workdir_id,
        record.source,
        current_intent.materialization_fingerprint,
        actor,
        WORKDIR_REASON,
        "discard_partial"
    ]))
    .unwrap();
    let old_fingerprint: String = Sha256::digest(old_bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    assert_ne!(old_fingerprint, current_intent.request_fingerprint);
    assert_eq!(db.execute(
        "INSERT INTO workdir_removal_operations
            (workspace_id,operation_id,request_fingerprint,workdir_id,runtime_id,repository_id,
             materialization_fingerprint,source_actor,reason,state,attempt_id,retryable,
             attempt_owner_pid,attempt_owner_start_marker,created_at,updated_at)
         SELECT workspace_id,?1,?2,?3,runtime_id,repository_id,?4,source_actor,reason,
                state,'legacy-opt-in-attempt',retryable,attempt_owner_pid,attempt_owner_start_marker,created_at,updated_at
         FROM workdir_removal_operations WHERE workspace_id='workspace' AND operation_id=?5",
        rusqlite::params![current_intent.operation_id, old_fingerprint, OPT_IN_WORKDIR,
                         current_intent.materialization_fingerprint, intent.operation_id],
    ).unwrap(), 1);
    (current_intent.operation_id, old_fingerprint)
}

async fn workdir_pending_snapshot(db: &tokio_postgres::Client) -> String {
    let saved = db.query_one("SELECT row_to_json(r)::text,r.state,r.attempt_id,r.operation_origin,r.completed_at
        FROM yoi_catalog.workdir_removal_operations r WHERE workspace_id='workspace' AND workdir_id='storage-removing'", &[]).await.unwrap();
    assert_eq!(saved.get::<_, &str>(1), "pending");
    assert_eq!(saved.get::<_, &str>(2), "pending-attempt");
    assert_eq!(saved.get::<_, &str>(3), "sqlite");
    assert_eq!(saved.get::<_, Option<&str>>(4), None);
    saved.get(0)
}

// Inspect the imported row with an explicit read-only transaction. The caller
// is the authorized owner of this isolated destination. Assert the exact
// old request and attempt, and compare the complete saved row after startup.
async fn legacy_opt_in_snapshot(
    db: &mut tokio_postgres::Client,
    evidence: &(String, String),
) -> String {
    let tx = db
        .build_transaction()
        .read_only(true)
        .start()
        .await
        .unwrap();
    let row = tx
        .query_one(
            "SELECT row_to_json(r)::text, workdir_id, request_fingerprint, state, attempt_id,
                operation_origin, attempt_owner_pid, attempt_owner_start_marker, completed_at
         FROM yoi_catalog.workdir_removal_operations r WHERE workspace_id=$1 AND operation_id=$2",
            &[&"workspace", &evidence.0],
        )
        .await
        .unwrap();
    assert_eq!(row.get::<_, &str>(1), OPT_IN_WORKDIR);
    assert_eq!(row.get::<_, &str>(2), evidence.1);
    assert_eq!(row.get::<_, &str>(3), "pending");
    assert_eq!(row.get::<_, &str>(4), "legacy-opt-in-attempt");
    assert_eq!(row.get::<_, &str>(5), "sqlite");
    assert_eq!(row.get::<_, i64>(6), 17);
    assert_eq!(row.get::<_, i64>(7), 4_294_967_298);
    assert_eq!(row.get::<_, Option<&str>>(8), None);
    tx.rollback().await.unwrap();
    row.get(0)
}

async fn check_legacy_opt_in_refused(http: &reqwest::Client, address: &str) {
    use reqwest::StatusCode;
    let url = format!("http://{address}/api/w/workspace/working-directories/{OPT_IN_WORKDIR}");
    let send = |body| http.delete(&url).bearer_auth(TOKEN).json(&body).send();
    let old_form = send(serde_json::json!({
        "operation_id": OPT_IN_REQUEST_ID, "reason": WORKDIR_REASON, "discard_partial": true,
    }))
    .await
    .unwrap();
    let status = old_form.status();
    let body = old_form.text().await.unwrap();
    assert!(
        matches!(
            status,
            StatusCode::BAD_REQUEST | StatusCode::UNPROCESSABLE_ENTITY
        ),
        "{status}: {body}"
    );
    assert!(body.contains("discard_partial"), "{body}");
    for (id, reason) in [
        (
            OPT_IN_REQUEST_ID,
            "request ID was reused with different input",
        ),
        (
            "competing-legacy-opt-in",
            "Another Workdir removal is already pending",
        ),
    ] {
        let refused = send(serde_json::json!({"operation_id": id, "reason": WORKDIR_REASON}))
            .await
            .unwrap();
        let status = refused.status();
        let body = refused.text().await.unwrap();
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert!(body.contains(reason), "{body}");
    }
}

async fn check_imported_workdir_replay(http: &reqwest::Client, address: &str) {
    let url = format!("http://{address}/api/w/workspace/working-directories/storage-removing");
    let send = |id, reason| {
        http.delete(&url)
            .bearer_auth(TOKEN)
            .json(&serde_json::json!({"operation_id":id,"reason":reason}))
            .send()
    };
    let result = send(WORKDIR_REQUEST_ID, WORKDIR_REASON).await.unwrap();
    let status = result.status();
    let body = result.text().await.unwrap();
    assert!(status.is_success(), "{status}: {body}");
    let saved: server_api::WorkingDirectoryRemovalResponse = serde_json::from_str(&body).unwrap();
    assert_eq!(saved.working_directory_id, "storage-removing");
    assert_eq!(
        saved.disposition,
        server_api::WorkingDirectoryRemovalDisposition::AttentionRequired
    );
    assert!(saved.retryable);
    for result in [
        send(WORKDIR_REQUEST_ID, "changed input").await.unwrap(),
        send("competing-removal", WORKDIR_REASON).await.unwrap(),
    ] {
        assert_eq!(result.status(), reqwest::StatusCode::CONFLICT);
    }
}

fn sqlite_files(path: &Path) -> Vec<Option<(Vec<u8>, u64, u128)>> {
    use std::os::unix::fs::MetadataExt;
    ["", "-wal", "-shm", "-journal"]
        .iter()
        .map(|suffix| {
            let mut file = path.as_os_str().to_owned();
            file.push(suffix);
            match fs::metadata(&file) {
                Ok(meta) => Some((
                    fs::read(file).unwrap(),
                    meta.ino(),
                    meta.modified()
                        .unwrap()
                        .duration_since(std::time::UNIX_EPOCH)
                        .unwrap()
                        .as_nanos(),
                )),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
                Err(e) => panic!("cannot observe fixture: {e}"),
            }
        })
        .collect()
}

// Import already compares retained rows with the source. Observe them again
// across ordinary requests and restart, without rerunning import or recovery.
async fn deletion_evidence(db: &tokio_postgres::Client) -> Vec<Vec<String>> {
    let mut evidence = Vec::new();
    for table in [
        "legacy_subject_deletions",
        "legacy_subject_deletion_workers",
        "legacy_subject_deletion_jobs",
        "legacy_subject_deletion_allocations",
        "legacy_subject_deletion_removals",
        "legacy_repository_unregistration_receipts",
        "legacy_runtime_removal_operations",
    ] {
        let rows = db
            .query(
                &format!(
                    "SELECT row_to_json(r)::text AS row FROM yoi_catalog.{table} r ORDER BY row"
                ),
                &[],
            )
            .await
            .unwrap();
        assert!(!rows.is_empty(), "missing {table}");
        evidence.push(rows.iter().map(|row| row.get(0)).collect());
    }
    let row = db.query_one(
        "SELECT l.state, NOT EXISTS (SELECT 1 FROM yoi_catalog.worker_removal_operations n
                                    WHERE n.operation_id=l.operation_id),
                EXISTS (SELECT 1 FROM yoi_catalog.workspace_runtime_bindings
                        WHERE workspace_id='workspace' AND runtime_id='storage-removal-runtime'
                          AND binding_id='storage-removal-generation'),
                NOT EXISTS (SELECT 1 FROM yoi_catalog.repositories
                            WHERE workspace_id='workspace' AND repository_id='storage-retired-repository')
         FROM yoi_catalog.legacy_worker_removal_operations l
         WHERE l.operation_id='rehearsal-subject-pinned-removal'", &[],
    ).await.unwrap();
    assert_eq!(row.get::<_, &str>(0), "executing");
    for column in 1..=3 {
        assert!(
            row.get::<_, bool>(column),
            "deletion evidence invariant {column}"
        );
    }
    evidence
}

async fn check_subject_deletion_replay(
    http: &reqwest::Client,
    address: &str,
    subject: &str,
    operation: &str,
    completed: bool,
) {
    let url = format!("http://{address}/api/w/workspace/subjektiv/subjects/{subject}");
    let send = |operation| {
        http.delete(&url)
            .bearer_auth(TOKEN)
            .json(&serde_json::json!({"operation_id": operation}))
            .send()
    };
    let response = send(operation).await.unwrap();
    let status = response.status();
    let body = response.text().await.unwrap();
    assert!(status.is_success(), "{status}: {body}");
    let saved: server_api::SubjektivSubjectDeleteResponse = serde_json::from_str(&body).unwrap();
    assert_eq!(saved.subject_id, subject);
    assert_eq!(saved.operation_id, operation);
    assert_eq!(saved.completed, completed);
    assert!(saved.removal_lookup.is_none());
    assert_eq!(
        send("different-deletion-operation").await.unwrap().status(),
        reqwest::StatusCode::CONFLICT
    );
}

async fn check_removal_receipts(http: &reqwest::Client, address: &str) {
    let repo = format!("http://{address}/api/w/workspace/repositories/storage-repo/unregister");
    let exact = serde_json::json!({
        "operation_key": "storage-unregister", "expected_registration_id": "storage-retired-repository"
    });
    let unauthorized = http.post(&repo).json(&exact).send().await.unwrap();
    assert_eq!(unauthorized.status(), reqwest::StatusCode::UNAUTHORIZED);
    for (registration, expected) in [
        ("storage-retired-repository", "unregistered"),
        ("other-registration", "conflict"),
    ] {
        let mut request = exact.clone();
        request["expected_registration_id"] = registration.into();
        let result: serde_json::Value = http
            .post(&repo)
            .bearer_auth(TOKEN)
            .json(&request)
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(result["outcome"], expected);
        assert_eq!(result["registration_id"], registration);
        assert_eq!(result["operation_key"], "storage-unregister");
    }
    let runtime = format!("http://{address}/api/w/workspace/runtimes/storage-removal-runtime");
    let request = |generation| {
        http.delete(&runtime)
            .bearer_auth(TOKEN)
            .json(&serde_json::json!({
                "operation_id": "storage-runtime-pending", "expected_binding_id": generation,
            }))
    };
    let saved: server_api::RuntimeRemovalOperationResponse = request("storage-removal-generation")
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(saved.operation_id, "storage-runtime-pending");
    assert_eq!(saved.runtime_id, "storage-removal-runtime");
    assert_eq!(
        saved.state,
        server_api::RuntimeRemovalOperationState::Pending
    );
    assert!(!saved.binding_removed);
    assert_eq!(saved.runtime_registration_removed, None);
    assert_eq!(saved.completed_at, None);
    assert_eq!(
        request("different-generation")
            .send()
            .await
            .unwrap()
            .status(),
        reqwest::StatusCode::CONFLICT
    );
}

#[tokio::test]
#[ignore = "requires PostgreSQL 17 and YOI_E2E_SERVER_BASELINE_BIN built at 7cb3fa649"]
async fn baseline_refuses_each_ordinary_lifecycle_history_independently() {
    let mut pg = pg_fixture::PgFixture::start().await;
    let product = Product::new(&pg.config(), "YOI_E2E_SERVER_BASELINE_BIN");
    for (keep_offer, reason) in [
        (
            true,
            "unsupported nonempty SQLite table: worker_lifecycle_scan_offers",
        ),
        (false, "unsupported notification source role/scope"),
    ] {
        let (_dir, source) = archive_with(|db| {
            seed_worker(db, |db| {
                if keep_offer {
                    db.execute("INSERT INTO worker_lifecycle_scan_offers VALUES ('workspace','live',7,NULL,NULL)", []).unwrap();
                } else {
                    seed_lifecycle_decision(db, "baseline-ordinary-source");
                }
            })
        });
        let original = sqlite_files(&source);
        let refused = product.import(&source);
        let text = String::from_utf8_lossy(&refused.stderr);
        assert_eq!(refused.status.code(), Some(1), "{text}");
        assert!(text.contains(reason), "expected {reason}: {text}");
        assert_eq!(sqlite_files(&source), original);
        eprintln!(
            "7cb3fa649 product --source, offer_only={keep_offer}: {}",
            text.trim()
        );
    }
    pg.stop();
    product.fixture.cleanup().unwrap();
}

#[tokio::test]
#[ignore = "requires PostgreSQL 17 and a separately built default yoi-server in YOI_E2E_SERVER_BIN"]
async fn default_product_imports_and_serves_fully_populated_stopped_source() {
    let mut pg = pg_fixture::PgFixture::start().await;
    let config = pg.config();
    let product = Product::new(&config, "YOI_E2E_SERVER_BIN");
    let signing = product.fixture.root().join("signing");
    let mut delivery_ids = None;
    let mut legacy_opt_in = None;
    let CombinedFixture {
        host: _host,
        storage,
        root,
        original,
        subject_store,
        pending_subject,
        completed_subject,
        archive,
        id,
        target,
        ..
    } = prepare_combined(true, |db, successor, key, id, target| {
        signing_and_read_fixture(db, &signing);
        legacy_opt_in = Some(seed_workdir_receipt(db));
        // A valid new binding may coexist with historical success for a
        // different binding generation of the same Runtime ID.
        db.execute(
            "INSERT INTO workspace_runtime_bindings VALUES
            ('workspace','storage-gone-runtime','New generation','http://127.0.0.1:0','public-new',
             'fp-new','storage-new-generation','workspace_identity','t6','t6',NULL)",
            [],
        )
        .unwrap();
        // The default data-only fixture uses opaque fingerprints. Use a real
        // caller fingerprint here so the public API can replay this exact input.
        let fingerprint = crate::server::runtime_removal_fingerprint(
            "workspace",
            "storage-removal-runtime",
            "storage-removal-generation",
        );
        assert_eq!(db.execute(
            "UPDATE runtime_removal_operations SET request_fingerprint=?1 WHERE operation_id='storage-runtime-pending'",
            [&fingerprint],
        ).unwrap(), 1);
        db.execute(
            "INSERT INTO notification_acknowledgements VALUES ('workspace',?1,?2)",
            (id, target),
        )
        .unwrap();
        let (unknown, _) = seed_prepared_lifecycle(
            db,
            successor,
            key,
            "run:product:unknown",
            CONTENT,
            "original",
        );
        let unprepared = seed_lifecycle_decision(db, "run:product:unprepared");
        db.execute(
            "UPDATE worker_lifecycle_scan_offers SET run_cursor_json=?1 WHERE grant_id='live'",
            [r#"{"cursor":"synthetic"}"#],
        )
        .unwrap();
        delivery_ids = Some((unknown, unprepared));
    });
    let (unknown, unprepared) = delivery_ids.unwrap();
    let legacy_opt_in = legacy_opt_in.unwrap();
    let pending_subject = pending_subject.unwrap();
    let completed_subject = completed_subject.unwrap();
    assert!(
        !subject_store
            .subject_deletion(&pending_subject)
            .unwrap()
            .unwrap()
            .completed
    );
    assert!(
        subject_store
            .subject_deletion(&completed_subject)
            .unwrap()
            .unwrap()
            .completed
    );
    assert!(
        fully_populated_rehearsal::Coverage::read(&archive)
            .unresolved()
            .is_empty()
    );
    drop(subject_store);
    drop(storage);
    let (mut db, connection) = config.connect(NoTls).await.unwrap();
    let driver = tokio::spawn(connection);
    let (_fault_dir, fault, fault_id, _) = prepared_archive(
        &WorkerRef::new(WorkerId::parse("018f0000-0000-7000-8000-000000000001").unwrap()),
        &WorkerRef::new(WorkerId::parse("018f0000-0000-7000-8000-000000000002").unwrap()),
        &RuntimeIdentityMaterial::generate(RUNTIME)
            .unwrap()
            .public_key,
        "product-mismatched-ack",
        CONTENT,
        "original",
    );
    let sqlite = Connection::open(&fault).unwrap();
    sqlite
        .execute(
            "INSERT INTO notification_acknowledgements VALUES ('workspace',?1,'{}')",
            [&fault_id],
        )
        .unwrap();
    sqlite.close().unwrap();
    let invalid_source = sqlite_files(&fault);
    let refusal = product.import(&fault);
    let reason = String::from_utf8_lossy(&refusal.stderr);
    assert_eq!(refusal.status.code(), Some(1), "{reason}");
    assert!(
        reason.contains("indeterminate Worker lifecycle delivery acceptance"),
        "{reason}"
    );
    assert_eq!(sqlite_files(&fault), invalid_source);
    assert!(
        db.query_one("SELECT to_regnamespace('yoi_catalog') IS NULL", &[])
            .await
            .unwrap()
            .get::<_, bool>(0)
    );
    eprintln!(
        "Contradictory ACK rejected before target admission: {}",
        reason.trim()
    );

    let (_fault_dir, runtime_fault) = archive_with(|db| {
        let fingerprint = crate::server::runtime_removal_fingerprint(
            "workspace",
            "embedded-worker-runtime",
            "generation-2",
        );
        db.execute("INSERT INTO runtime_removal_operations
            (operation_id,workspace_id,runtime_id,request_fingerprint,expected_binding_id,
             config_digest,state,binding_removed,runtime_registration_removed,created_at,updated_at,completed_at)
            VALUES ('contradictory-success','workspace','embedded-worker-runtime',$1,'generation-2',
                'fixture-config','succeeded',1,1,'t1','t2','t2')", [&fingerprint]).unwrap();
    });
    let invalid_runtime_source = sqlite_files(&runtime_fault);
    let refused = product.import(&runtime_fault);
    let reason = String::from_utf8_lossy(&refused.stderr);
    assert_eq!(refused.status.code(), Some(1), "{reason}");
    assert!(
        reason
            .contains("SQLite Runtime removal receipt has inconsistent state or binding identity"),
        "{reason}"
    );
    assert_eq!(sqlite_files(&runtime_fault), invalid_runtime_source);
    assert!(
        db.query_one("SELECT to_regnamespace('yoi_catalog') IS NULL", &[])
            .await
            .unwrap()
            .get::<_, bool>(0)
    );
    eprintln!("Contradictory Runtime success rejected: {}", reason.trim());

    // An owned Feature store is bound to its canonical legacy catalog by
    // physical identity. Construct an independent stopped source with the
    // contradictory receipt instead of copying a database to a new name.
    let pinned_fault = prepare_combined(true, |db, _, _, _, _| {
        assert_eq!(db.execute(
            "UPDATE subject_deletion_removals SET completed=1 WHERE operation_id='rehearsal-subject-pinned-removal'",
            [],
        ).unwrap(), 1);
    });
    drop(pinned_fault.subject_store);
    drop(pinned_fault.storage);
    product.bind_host(&pinned_fault.root);
    let pinned_fault_path = &pinned_fault.original;
    let fault_before = sqlite_files(pinned_fault_path);
    let refused = product.import(pinned_fault_path);
    let reason = String::from_utf8_lossy(&refused.stderr);
    assert_eq!(refused.status.code(), Some(1), "{reason}");
    assert!(
        reason.contains("pinned request or receipt does not match retained Worker removal"),
        "{reason}"
    );
    assert_eq!(sqlite_files(pinned_fault_path), fault_before);
    assert!(
        db.query_one("SELECT to_regnamespace('yoi_catalog') IS NULL", &[])
            .await
            .unwrap()
            .get::<_, bool>(0)
    );
    eprintln!(
        "Contradictory Subject completion rejected: {}",
        reason.trim()
    );
    let erased_job_fault = prepare_combined(true, |db, _, _, _, _| {
        assert_eq!(
            db.execute(
                "INSERT INTO subject_deletion_jobs (workspace_id,subject_id,job_id)
             SELECT workspace_id,subject_id,'retained-recording' FROM subject_deletions
             WHERE workspace_id='workspace' AND operation_id=?1 AND jobs_erased=1",
                [COMPLETED_SUBJECT_DELETE],
            )
            .unwrap(),
            1
        );
    });
    drop(erased_job_fault.subject_store);
    drop(erased_job_fault.storage);
    product.bind_host(&erased_job_fault.root);
    let fault_before = sqlite_files(&erased_job_fault.original);
    let refused = product.import(&erased_job_fault.original);
    let reason = String::from_utf8_lossy(&refused.stderr);
    assert_eq!(refused.status.code(), Some(1), "{reason}");
    assert!(reason.contains("Subject deletion Job erasure"), "{reason}");
    assert_eq!(sqlite_files(&erased_job_fault.original), fault_before);
    assert!(
        db.query_one("SELECT to_regnamespace('yoi_catalog') IS NULL", &[])
            .await
            .unwrap()
            .get::<_, bool>(0)
    );
    eprintln!(
        "Contradictory Job erasure rejected before target admission: {}",
        reason.trim()
    );

    product.bind_host(&root);
    let sqlite = Connection::open(&original).unwrap();
    sqlite.pragma_update(None, "journal_mode", "WAL").unwrap();
    sqlite.pragma_update(None, "wal_autocheckpoint", 0).unwrap();
    sqlite
        .set_db_config(
            rusqlite::config::DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE,
            true,
        )
        .unwrap();
    sqlite.execute("UPDATE typed_tickets SET title=?1 WHERE workspace_id='workspace' AND ticket_id='ticket'", [WAL_TITLE]).unwrap();
    sqlite.close().unwrap();
    let before = sqlite_files(&original);
    let contains_title = |file: usize| {
        before[file]
            .as_ref()
            .unwrap()
            .0
            .windows(WAL_TITLE.len())
            .any(|w| w == WAL_TITLE.as_bytes())
    };
    assert!(!contains_title(0) && contains_title(1) && before[2].is_some());
    let output = product.import(&original);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("independently verified"), "{stdout}");
    eprintln!("Product --source: {}", stdout.trim());
    assert_eq!(sqlite_files(&original), before);

    let pending_workdir = workdir_pending_snapshot(&db).await;
    let old_opt_in = legacy_opt_in_snapshot(&mut db, &legacy_opt_in).await;
    let retained_deletions = deletion_evidence(&db).await;
    let http = reqwest::Client::builder()
        .timeout(WAIT)
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();
    for turn in 1..=2 {
        let mut child = product.command(&["serve", "--listen", "127.0.0.1:0"]);
        let address = child
            .wait_for_address("catalog listening on ", WAIT)
            .unwrap();
        let response = http
            .get(format!("http://{address}/api/w/workspace/tickets/T-2"))
            .bearer_auth(TOKEN)
            .send()
            .await
            .unwrap();
        let status = response.status();
        let body = response.text().await.unwrap();
        assert!(status.is_success(), "{status}: {body}");
        assert!(
            body.contains(WAL_TITLE) && body.contains("current body") && body.contains("ticket:-1"),
            "{body}"
        );
        let rows = db.query(
            "SELECT d.delivery_id, r.content, r.target_json, a.delivery_id IS NOT NULL, a.accepted_session_id, a.accepted_segment_id, s.input_event_id
             FROM yoi_catalog.notification_sources s
             JOIN yoi_catalog.notification_decisions d ON d.source_sequence=s.sequence
             LEFT JOIN yoi_catalog.worker_lifecycle_notification_requests r ON (r.workspace_id,r.delivery_id)=(d.workspace_id,d.delivery_id)
             LEFT JOIN yoi_catalog.worker_lifecycle_notification_acknowledgements a ON (a.workspace_id,a.delivery_id)=(d.workspace_id,d.delivery_id)
             WHERE s.role='worker_lifecycle'", &[],
        ).await.unwrap();
        assert_eq!(rows.len(), 3);
        for row in rows {
            let delivery: &str = row.get(0);
            assert_eq!(row.get::<_, &str>(6), delivery);
            let (request, ack) = if delivery == id {
                (true, true)
            } else if delivery == unknown {
                (true, false)
            } else {
                assert_eq!(delivery, unprepared);
                (false, false)
            };
            assert_eq!(row.get::<_, Option<&str>>(1), request.then_some(CONTENT));
            assert_eq!(
                row.get::<_, Option<&str>>(2),
                request.then_some(target.as_str())
            );
            assert_eq!(row.get::<_, bool>(3), ack);
            assert_eq!(row.get::<_, Option<&str>>(4), None);
            assert_eq!(row.get::<_, Option<&str>>(5), None);
        }
        let scan = db.query_one("SELECT last_offered,run_cursor_json,stop_after FROM yoi_catalog.worker_lifecycle_scan_offers WHERE grant_id='live'", &[]).await.unwrap();
        assert_eq!(
            (
                scan.get::<_, i64>(0),
                scan.get::<_, &str>(1),
                scan.get::<_, &str>(2)
            ),
            (7, r#"{"cursor":"synthetic"}"#, "before-checkpoint")
        );
        check_removal_receipts(&http, &address).await;
        check_subject_deletion_replay(
            &http,
            &address,
            &pending_subject,
            PENDING_SUBJECT_DELETE,
            false,
        )
        .await;
        check_subject_deletion_replay(
            &http,
            &address,
            &completed_subject,
            COMPLETED_SUBJECT_DELETE,
            true,
        )
        .await;
        let histories = db.query_one("SELECT
                EXISTS(SELECT 1 FROM yoi_catalog.workspace_configuration_policies WHERE workspace_id='workspace' AND subject_id=$1),
                EXISTS(SELECT 1 FROM yoi_catalog.subject_create_recoveries WHERE workspace_id='workspace' AND operation_id=$2 AND singleton_key='subjektiv:'||$3),
                EXISTS(SELECT 1 FROM yoi_catalog.subject_worker_releases WHERE workspace_id='workspace' AND operation_id=$4 AND singleton_key='subjektiv:'||$3)",
            &[&pending_subject, &COMPLETED_SUBJECT_RECOVERY, &completed_subject, &COMPLETED_SUBJECT_RELEASE]).await.unwrap();
        assert!((0..3).all(|i| histories.get::<_, bool>(i)));
        check_imported_workdir_replay(&http, &address).await;
        check_legacy_opt_in_refused(&http, &address).await;
        assert_eq!(
            legacy_opt_in_snapshot(&mut db, &legacy_opt_in).await,
            old_opt_in
        );
        assert_eq!(workdir_pending_snapshot(&db).await, pending_workdir);
        assert_eq!(deletion_evidence(&db).await, retained_deletions);
        child.assert_running().unwrap();
        child.shutdown().unwrap();
        assert_eq!(sqlite_files(&original), before);
        eprintln!(
            "Product serve #{turn}: retained Ticket body/ID and WAL title over HTTP; 3 lifecycle decisions, 2 exact requests, 1 saved ACK, scan checkpoint unchanged"
        );
    }
    // Independently exercise startup against contradictions introduced only in
    // the disposable PostgreSQL destination after testing the stopped source.
    for generation in ["storage-gone-generation", "storage-new-generation"] {
        assert_eq!(
            db.execute(
                "UPDATE yoi_catalog.workspace_runtime_bindings SET binding_id=$1
            WHERE (workspace_id,runtime_id)=('workspace','storage-gone-runtime')",
                &[&generation]
            )
            .await
            .unwrap(),
            1
        );
        if generation == "storage-gone-generation" {
            product
                .assert_serve_refused("retained Runtime removal contradicts its binding identity");
        }
    }
    // Separate the surviving Job body from the surviving notification.
    // The notice-only control uses a Job ID with no live body; neither
    // contradiction may be hidden by the matching retained parent receipt.
    let notice_only_job = "contradictory-erased-notice";
    let repair_notice = db
        .query_one(
            "SELECT facts_json FROM yoi_catalog.notification_sources
        WHERE workspace_id='workspace' AND role='backend_job' AND input_event_id='fixed-delivery'",
            &[],
        )
        .await
        .unwrap()
        .get::<_, String>(0);
    let mut altered_notice: serde_json::Value = serde_json::from_str(&repair_notice).unwrap();
    altered_notice["backend_job"]["job_id"] = serde_json::json!(notice_only_job);
    for job in ["retained-recording", notice_only_job] {
        assert_eq!(db.execute("INSERT INTO yoi_catalog.legacy_subject_deletion_jobs (workspace_id,subject_id,job_id)
            VALUES ('workspace',$1,$2)", &[&completed_subject, &job]).await.unwrap(), 1);
        if job == notice_only_job {
            assert_eq!(db.execute("UPDATE yoi_catalog.notification_sources SET facts_json=$1
                WHERE workspace_id='workspace' AND role='backend_job' AND input_event_id='fixed-delivery'",
                &[&altered_notice.to_string()]).await.unwrap(), 1);
        }
        product.assert_serve_refused("retained Subject deletion marks Jobs erased");
        if job == notice_only_job {
            assert_eq!(db.execute("UPDATE yoi_catalog.notification_sources SET facts_json=$1
                WHERE workspace_id='workspace' AND role='backend_job' AND input_event_id='fixed-delivery'",
                &[&repair_notice]).await.unwrap(), 1);
        }
        assert_eq!(
            db.execute(
                "DELETE FROM yoi_catalog.legacy_subject_deletion_jobs
            WHERE (workspace_id,subject_id,job_id)=('workspace',$1,$2)",
                &[&completed_subject, &job]
            )
            .await
            .unwrap(),
            1
        );
    }
    db.batch_execute(
        "INSERT INTO yoi_catalog.legacy_subject_deletions
            VALUES ('workspace','contradictory-progress','invalid-progress',0,1);
        INSERT INTO yoi_catalog.legacy_subject_deletion_workers
            VALUES ('workspace','contradictory-progress','external','no-worker-proof',1,NULL,0);",
    )
    .await
    .unwrap();
    product.assert_serve_refused(
        "retained Subject deletion contradicts saved Worker removal evidence",
    );
    assert_eq!(sqlite_files(&original), before);

    drop(db);
    driver.await.unwrap().unwrap();
    pg.stop();
    product.fixture.cleanup().unwrap();
}
