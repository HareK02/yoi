//! Existing Drive HTTP and feature store on independent PG Server processes.
//! Fixture DB connections control lock/fault timing and observe state;
//! membership changes use the ordinary product API.

use super::*;
use sha2::{Digest, Sha256};
use tokio_postgres::Client as PgClient;

pub(super) async fn wait_for_pg_lock(db: &PgClient, query: &str) -> i32 {
    tokio::time::timeout(Duration::from_secs(4), async {
        loop {
            if let Some(row) = db.query_opt("SELECT pid FROM pg_stat_activity WHERE pid<>pg_backend_pid() AND wait_event_type='Lock' AND query LIKE $1 LIMIT 1", &[&query]).await.unwrap() {
                return row.get(0);
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
    }).await.expect("product reached the expected PG authority lock")
}

#[cfg(feature = "postgres-catalog-validation")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn product_drive_files_keep_local_commit_and_pg_revocation_order() {
    assert_drive_files_keep_local_commit_and_pg_revocation_order(CatalogSelector::Validation).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn postgres_selection_drive_files_keep_local_commit_and_pg_revocation_order() {
    assert_drive_files_keep_local_commit_and_pg_revocation_order(CatalogSelector::Product).await;
}

async fn assert_drive_files_keep_local_commit_and_pg_revocation_order(selector: CatalogSelector) {
    let mut pg = PgFixture::start().await;
    let pg_config = pg.config();
    let (db, driver) = pg_config.connect(NoTls).await.unwrap();
    let driver = tokio::spawn(driver);
    let (locker, lock_driver) = pg_config.connect(NoTls).await.unwrap();
    let lock_driver = tokio::spawn(lock_driver);
    let product = Product::with_selector(selector);
    let config = product.config("drive.toml", &pg_config, CATALOG_ID);
    let other_config = product.config("drive-second-process.toml", &pg_config, CATALOG_ID);
    let drive_fixture = ProcessFixture::new("drive-local-storage").unwrap();
    let drive_root = drive_fixture.root().canonicalize().unwrap();
    let storage = drive_root.join("server/feature-storage");
    fs::create_dir_all(&storage).unwrap();
    Product::set_drive_root(&config, &drive_root);
    Product::set_drive_root(&other_config, &drive_root);
    let http = Client::builder().timeout(WAIT).no_proxy().build().unwrap();
    let primary = product.serve(&config, true);
    let url = ready(&primary, &http).await;
    let secondary = product.serve(&other_config, false);
    let other = ready(&secondary, &http).await;
    let owner = product.hosting_admin(&config, "drive-file-owner");
    let owner_token = owner["access_token"].as_str().unwrap();
    let member = product.hosting_admin(&config, "drive-file-member");
    let member_token = member["access_token"].as_str().unwrap();
    let member_id = member["user"]["account_id"].as_str().unwrap();
    let workspace = workspace_json(
        http.post(format!("{url}{WORKSPACES}"))
            .bearer_auth(owner_token)
            .json(&json!({"operation_key":"drive-ws","display_name":"Drive files"})),
        StatusCode::CREATED,
    )
    .await;
    let workspace = workspace["workspace"]["workspace_id"].as_str().unwrap();
    let scope = format!("/api/w/{workspace}");
    let route = format!("{url}{scope}/drive");
    workspace_json(
        http.get(format!("{route}/root")).bearer_auth(member_token),
        StatusCode::FORBIDDEN,
    )
    .await;
    workspace_json(http.post(format!("{url}{scope}/members")).bearer_auth(owner_token)
        .json(&json!({"operation_key":"let-in","expected_membership_change_key":null,"account_handle":"drive-file-member"})), StatusCode::OK).await;
    let root = workspace_json(
        http.get(format!("{route}/root")).bearer_auth(member_token),
        StatusCode::OK,
    )
    .await;
    let root = &root["entry"];
    let root_id = root["node_id"].as_str().unwrap();
    workspace_json(
        http.get(format!("{route}/root"))
            .bearer_auth(owner_token)
            .header("x-yoi-worker-id", "fixture"),
        StatusCode::FORBIDDEN,
    )
    .await;
    let mutate = |token: &str, id: &str, mutation: Value| {
        http.post(format!("{route}/mutate"))
            .bearer_auth(token)
            .json(&json!({"request_id":id,"mutation":mutation}))
    };
    let folder = |name: &str| json!({"operation":"create_folder","parent":root,"name":name});
    let sub = workspace_json(
        mutate(member_token, "folder", folder("Sub")),
        StatusCode::OK,
    )
    .await;
    let sub = &sub["entry"]["entry"];
    let bytes = b"initial drive text";
    let mut upload_url = reqwest::Url::parse(&format!("{route}/upload")).unwrap();
    let sha256: String = Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    upload_url.query_pairs_mut().extend_pairs([
        ("operation", "create"),
        ("request_id", "upload"),
        ("entry_workspace_id", workspace),
        ("parent_id", root_id),
        ("name", "Original.txt"),
        ("content_type", "text/plain"),
        ("size", &bytes.len().to_string()),
        ("sha256", &sha256),
    ]);
    let uploaded = workspace_json(
        http.put(upload_url)
            .bearer_auth(member_token)
            .body(bytes.as_slice()),
        StatusCode::OK,
    )
    .await;
    let file = &uploaded["entry"]["entry"];
    let id = file["node_id"].as_str().unwrap();
    let observed = workspace_json(
        http.get(format!(
            "{route}/metadata?entry_workspace_id={workspace}&id={id}"
        ))
        .bearer_auth(owner_token),
        StatusCode::OK,
    )
    .await;
    assert_eq!(observed, uploaded["entry"]);
    let download = http
        .get(format!("{url}{}", observed["latest_url"].as_str().unwrap()))
        .bearer_auth(owner_token)
        .send()
        .await
        .unwrap();
    assert_eq!(download.status(), StatusCode::OK);
    assert_eq!(download.bytes().await.unwrap().as_ref(), bytes);
    let search = workspace_json(
        http.get(format!(
            "{route}/search?include_text=true&query=initial%20drive"
        ))
        .bearer_auth(owner_token),
        StatusCode::OK,
    )
    .await;
    assert_eq!(search["entries"][0]["entry"], *file);
    let change = |text: &str| json!({"operation":"update_text","id":file,"expected_mutation_id":"upload","content_type":"text/plain","text":text});
    let first = mutate(member_token, "update-a", change("next a")).send();
    let second = mutate(owner_token, "update-b", change("next b")).send();
    let (first, second) = tokio::join!(first, second);
    let (first, second) = (first.unwrap().status(), second.unwrap().status());
    assert!(matches!(
        (first, second),
        (StatusCode::OK, StatusCode::CONFLICT) | (StatusCode::CONFLICT, StatusCode::OK)
    ));
    let winner = if first.is_success() {
        "update-a"
    } else {
        "update-b"
    };
    let moved = workspace_json(
        mutate(
            owner_token,
            "move",
            json!({"operation":"relocate","id":file,
        "expected_mutation_id":winner,"parent":sub,"name":"New.txt"}),
        ),
        StatusCode::OK,
    )
    .await;
    assert_eq!(moved["entry"]["entry"], *file);
    let nested = sub["node_id"].as_str().unwrap();
    let listed = workspace_json(
        http.get(format!(
            "{route}/list?entry_workspace_id={workspace}&id={nested}"
        ))
        .bearer_auth(owner_token),
        StatusCode::OK,
    )
    .await;
    assert_eq!(listed["entries"].as_array().unwrap().len(), 1);

    let scope_lock = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(storage.join(".lifecycle").join(format!("{workspace}.lock")))
        .unwrap();
    let sqlite = rusqlite::Connection::open_with_flags(
        storage
            .join(workspace)
            .join("features/workspace-drive.sqlite"),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE,
    )
    .unwrap();
    sqlite.execute_batch("CREATE TRIGGER cannot_save_receipt BEFORE INSERT ON drive_receipts WHEN NEW.request_id='sqlite-fail'
        BEGIN SELECT RAISE(ABORT,'fixture receipt failure'); END;").unwrap();
    workspace_json(
        mutate(owner_token, "sqlite-fail", folder("Not published")),
        StatusCode::SERVICE_UNAVAILABLE,
    )
    .await;
    let exists = |id: &str| {
        sqlite
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM drive_receipts WHERE request_id=?1)",
                [id],
                |r| r.get::<_, bool>(0),
            )
            .unwrap()
    };
    assert!(!exists("sqlite-fail"));

    let revoke = |operation_key: &'static str| {
        http.delete(format!("{other}{scope}/members/{member_id}"))
            .bearer_auth(owner_token)
            .json(&json!({"operation_key":operation_key,"expected_membership_key":"let-in"}))
    };
    // Stop a real Drive request at the in-scope authority read. The other
    // Server cannot revoke membership while that request owns the lease.
    locker.batch_execute("BEGIN").await.unwrap();
    locker
        .query_one(
            "SELECT 1 FROM yoi_catalog.accounts WHERE account_id=$1 FOR NO KEY UPDATE",
            &[&member_id],
        )
        .await
        .unwrap();
    let interrupted =
        tokio::spawn(mutate(member_token, "disconnect", folder("Do not publish")).send());
    let pid = wait_for_pg_lock(&db, "SELECT account_id FROM accounts WHERE%FOR SHARE").await;
    assert!(matches!(
        scope_lock.try_lock(),
        Err(fs::TryLockError::WouldBlock)
    ));
    workspace_json(revoke("blocked-by-drive"), StatusCode::SERVICE_UNAVAILABLE).await;
    assert!(db.query_one("SELECT EXISTS(SELECT 1 FROM yoi_catalog.workspace_members WHERE workspace_id=$1 AND account_id=$2)", &[&workspace, &member_id]).await.unwrap().get::<_, bool>(0));
    // Losing the PG authority connection at this point must not publish.
    assert!(
        db.query_one("SELECT pg_terminate_backend($1)", &[&pid])
            .await
            .unwrap()
            .get::<_, bool>(0)
    );
    locker.batch_execute("ROLLBACK").await.unwrap();
    assert_eq!(
        interrupted.await.unwrap().unwrap().status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert!(!exists("disconnect"));

    // In the reverse order hold PG long enough to observe a real revoke that
    // already acquired the exclusive local lease in another Server process.
    locker.batch_execute("BEGIN").await.unwrap();
    locker
        .query_one(
            "SELECT 1 FROM yoi_catalog.workspaces WHERE workspace_id=$1 FOR SHARE",
            &[&workspace],
        )
        .await
        .unwrap();
    let revoking = tokio::spawn(revoke("take-out").send());
    wait_for_pg_lock(&db, "SELECT 1 FROM workspaces WHERE%FOR NO KEY UPDATE").await;
    assert!(matches!(
        scope_lock.try_lock_shared(),
        Err(fs::TryLockError::WouldBlock)
    ));
    let late_write =
        tokio::spawn(mutate(member_token, "after-revoke", folder("Stale grant")).send());
    locker.batch_execute("COMMIT").await.unwrap();
    assert_eq!(revoking.await.unwrap().unwrap().status(), StatusCode::OK);
    assert_eq!(
        late_write.await.unwrap().unwrap().status(),
        StatusCode::FORBIDDEN
    );
    assert!(!exists("after-revoke"));
    workspace_json(
        http.get(format!("{route}/requests/upload"))
            .bearer_auth(member_token),
        StatusCode::FORBIDDEN,
    )
    .await;

    secondary.shutdown().unwrap();
    primary.shutdown().unwrap();

    // With an established placement, neither omitting the root nor pointing at
    // a different, empty root may start a Server or relocate the Drive store.
    let placement = async || {
        let row = db
            .query_one(
                "SELECT data_directory, feature_directory FROM yoi_catalog.drive_storage_placement",
                &[],
            )
            .await
            .unwrap();
        (row.get::<_, String>(0), row.get::<_, String>(1))
    };
    let placed = placement().await;
    let unconfigured = product.config("drive-no-root.toml", &pg_config, CATALOG_ID);
    let wrong = product.config("drive-wrong-root.toml", &pg_config, CATALOG_ID);
    let wrong_root = product.fixture.root().canonicalize().unwrap().join("wrong");
    let wrong_storage = wrong_root.join("server/feature-storage");
    fs::create_dir_all(&wrong_storage).unwrap();
    Product::set_drive_root(&wrong, &wrong_root);
    for rejected in [&unconfigured, &wrong] {
        let failed = product
            .serve(rejected, false)
            .collect_private_output(WAIT)
            .unwrap();
        assert_eq!(failed.status.code(), Some(1), "{rejected:?}");
        assert!(!String::from_utf8_lossy(&failed.stderr).contains("catalog listening"));
        assert_eq!(placement().await, placed);
    }
    assert!(!wrong_root.join("drives").exists());
    assert!(fs::read_dir(&wrong_storage).unwrap().next().is_none());

    let restarted = product.serve(&config, false);
    let url = ready(&restarted, &http).await;
    let route = format!("{url}{scope}/drive");
    workspace_json(
        http.get(format!("{route}/root")).bearer_auth(member_token),
        StatusCode::FORBIDDEN,
    )
    .await;
    let read_url = format!("{route}/read-text?entry_workspace_id={workspace}&id={id}");
    workspace_json(
        http.get(&read_url).bearer_auth(member_token),
        StatusCode::FORBIDDEN,
    )
    .await;
    let read = workspace_json(http.get(read_url).bearer_auth(owner_token), StatusCode::OK).await;
    assert_eq!(
        read["text"],
        if winner == "update-a" {
            "next a"
        } else {
            "next b"
        }
    );
    assert_eq!(read["entry"], moved["entry"]);
    let move_receipt = workspace_json(
        http.get(format!("{route}/requests/move"))
            .bearer_auth(owner_token),
        StatusCode::OK,
    )
    .await;
    assert_eq!(move_receipt["response"], moved);
    let deleted = workspace_json(http.post(format!("{route}/mutate")).bearer_auth(owner_token).json(&json!({
        "request_id":"delete","mutation":{"operation":"delete","id":file,"expected_mutation_id":"move"}
    })), StatusCode::OK).await;
    assert!(deleted["entry"].is_null());
    let receipt = workspace_json(
        http.get(format!("{route}/requests/delete"))
            .bearer_auth(owner_token),
        StatusCode::OK,
    )
    .await;
    assert_eq!(receipt["response"], deleted);
    workspace_json(
        http.get(format!(
            "{route}/metadata?entry_workspace_id={workspace}&id={id}"
        ))
        .bearer_auth(owner_token),
        StatusCode::NOT_FOUND,
    )
    .await;
    assert!(product.sqlite_barrier.is_file());
    restarted.shutdown().unwrap();
    drop(sqlite);
    drop(locker);
    lock_driver.abort();
    drop(db);
    driver.abort();
    pg.stop();
    assert_no_sqlite(&drive_root);
    drive_fixture.cleanup().unwrap();
    product.finish();
}

#[cfg(all(
    target_os = "linux",
    feature = "postgres-catalog-validation",
    feature = "fixture-support"
))]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn product_drive_cutover_keeps_legacy_file_receipt_and_physical_root() {
    assert_drive_cutover(true).await;
}

#[cfg(all(
    target_os = "linux",
    feature = "postgres-catalog-validation",
    feature = "fixture-support"
))]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn product_drive_cutover_allows_first_use_on_the_original_unused_root() {
    assert_drive_cutover(false).await;
}

#[cfg(all(
    target_os = "linux",
    feature = "postgres-catalog-validation",
    feature = "fixture-support"
))]
async fn assert_drive_cutover(preexisting_drive: bool) {
    use std::os::unix::fs::MetadataExt;

    use super::{recovery::Legacy, workspace_import};

    let product = Product::with_selector(super::CatalogSelector::Product);
    let legacy = Legacy::new();
    let http = Client::builder().timeout(WAIT).no_proxy().build().unwrap();
    let mut pg = PgFixture::start().await;
    let admin = pg.config();
    cutover_admin_sql(&admin, PROVISION_CUTOVER_ROLE).await;
    let mut pg_config = admin.clone();
    pg_config.user("fixture_cutover");
    let source = workspace_import::stop_and_archive_source(
        &product,
        &legacy,
        &http,
        Some(preexisting_drive),
    )
    .await;
    let digest = source.archive_digest();
    let id = &source.id;
    let config = product.config("drive-cutover.toml", &pg_config, CATALOG_ID);
    let copied_config = source.drive_root.join("server/drive-cutover.toml");
    let mut doc: toml::Table = fs::read_to_string(config).unwrap().parse().unwrap();
    doc.insert(
        "signing_material_dir".into(),
        toml::Value::String(
            source
                .drive_root
                .join("server/workspace-signing-identities")
                .to_str()
                .unwrap()
                .into(),
        ),
    );
    fs::write(&copied_config, doc.to_string()).unwrap();
    let config = copied_config;
    let wrong = product.config("drive-wrong-root.toml", &pg_config, CATALOG_ID);
    let unconfigured = product.config("drive-no-root.toml", &pg_config, CATALOG_ID);
    let wrong_root = product.fixture.root().canonicalize().unwrap().join("wrong");
    fs::create_dir_all(wrong_root.join("server/feature-storage")).unwrap();
    Product::set_drive_root(&wrong, &wrong_root);
    Product::set_drive_root(&config, &source.drive_root);
    let [Host::Unix(socket)] = pg_config.get_hosts() else {
        panic!("expected one private PostgreSQL socket directory");
    };
    let socket_identity = || {
        let metadata = fs::metadata(socket).unwrap();
        (metadata.dev(), metadata.ino())
    };
    let original_socket = socket_identity();
    let config_bytes = fs::read(&config).unwrap();
    let assert_same_endpoint = |pg: &PgFixture| {
        assert_eq!(socket_identity(), original_socket);
        assert_eq!(pg.config(), admin);
        assert_eq!(fs::read(&config).unwrap(), config_bytes);
    };
    let refuses = |path: &Path| {
        let failed = product
            .serve(path, false)
            .collect_private_output(WAIT)
            .unwrap();
        assert!(!failed.status.success());
    };
    let import = |path: &Path, config: &Path, verify: bool| {
        let mut args = vec![
            "import-sqlite",
            "--source",
            path.to_str().unwrap(),
            "--postgres-catalog",
            config.to_str().unwrap(),
        ];
        if verify {
            args.push("--verify-only");
        }
        product.command(&args)
    };
    let canonical = source.drive_root.join("server/server.db");
    const WAL_TITLE: &str = "In-place Drive cutover WAL-only Ticket";
    let db = rusqlite::Connection::open(&canonical).unwrap();
    db.pragma_update(None, "journal_mode", "WAL").unwrap();
    db.set_db_config(
        rusqlite::config::DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE,
        true,
    )
    .unwrap();
    db.pragma_update(None, "wal_autocheckpoint", 0).unwrap();
    assert_eq!(
        db.execute(
            "UPDATE typed_tickets SET title=?1 WHERE workspace_id=?2 AND ticket_id=(SELECT resource_id FROM workspace_resource_keys WHERE workspace_id=?2 AND resource_kind='ticket' AND resource_key='T-1')",
            [WAL_TITLE, id]
        )
        .unwrap(),
        1
    );
    db.close().unwrap();
    let before = workspace_import::sqlite_files(&canonical);
    let contains_title = |bytes: &[u8]| {
        bytes
            .windows(WAL_TITLE.len())
            .any(|w| w == WAL_TITLE.as_bytes())
    };
    assert!(!contains_title(&before[0].as_ref().unwrap().0));
    assert!(contains_title(&before[1].as_ref().unwrap().0));
    assert!(before[2].is_some());
    // The original path without a transfer is still not PG admission. The
    // preexisting archive is used only as a decoy, never by the success path.
    product.refused(
        product.serve(&config, false),
        "park the stopped SQLite Server database",
    );
    product.refused(
        import(&source.path, &config, false),
        "canonical legacy catalog path",
    );
    assert_eq!(workspace_import::sqlite_files(&canonical), before);
    let marker = source
        .drive_root
        .join("server/feature-storage/.scope-locks/_host_catalog.lock");
    if !preexisting_drive {
        let before_marker = fs::read(&marker).unwrap_or_else(|error| {
            assert_eq!(error.kind(), std::io::ErrorKind::NotFound);
            Vec::new()
        });
        product.refused(
            import(&canonical, &config, false),
            "cannot read PostgreSQL physical database identity",
        );
        assert_eq!(fs::read(&marker).unwrap_or_default(), before_marker);
        assert_eq!(workspace_import::sqlite_files(&canonical), before);
    }
    cutover_admin_sql(&admin, GRANT_CUTOVER_IDENTITY).await;
    let imported = import(&canonical, &config, false)
        .collect_private_output(WAIT)
        .unwrap();
    assert!(
        imported.status.success(),
        "{}",
        String::from_utf8_lossy(&imported.stderr)
    );
    assert_eq!(workspace_import::sqlite_files(&canonical), before);
    let legacy_home = source.drive_root.parent().unwrap();
    let legacy_config = legacy.fixture.root().join("server.toml");
    let refuse_old = || {
        let output = legacy
            .command(
                &product,
                legacy_home,
                &[
                    "serve",
                    "--listen",
                    "127.0.0.1:0",
                    "--config",
                    legacy_config.to_str().unwrap(),
                ],
            )
            .collect_private_output(WAIT)
            .unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(1), "{stderr}");
        assert!(stderr.contains("undergoing maintenance"), "{stderr}");
        assert!(output.stdout.is_empty());
    };
    refuse_old();
    let completed = fs::read_to_string(&marker).unwrap();
    let original_system = cutover_system_id(&pg_config, id, WAL_TITLE).await;
    if preexisting_drive {
        let mut other = PgFixture::start().await;
        // Even the same configured UUID on another dedicated PG cluster must
        // not let that target import or start on this one physical Host root.
        let other_config = product.config("drive-other-pg.toml", &other.config(), CATALOG_ID);
        Product::set_drive_root(&other_config, &source.drive_root);
        product.refused(
            import(&canonical, &other_config, false),
            "already has a transfer",
        );
        product.refused(
            product.serve(&other_config, false),
            "no verified transfer for this PostgreSQL destination",
        );
        product.refused(
            product.serve(&other_config, true),
            "cannot initialize a transferred Host storage root",
        );
        other.stop();
    } else {
        // Model a committed PG result whose local verified receipt was not yet
        // published. The fixture is still stopped; verify-only must reconcile
        // the exact destination before releasing only its admissions.
        let pending = completed.replace("\"verified\":true", "\"verified\":false");
        assert_ne!(pending, completed);
        fs::write(&marker, &pending).unwrap();
        refuse_old();
        product.refused(
            product.serve(&config, false),
            "no verified transfer for this PostgreSQL destination",
        );
        product.refused(import(&canonical, &config, false), "already has a transfer");
        // Before any HTTP reads can change the imported catalog, put its exact
        // logical image on B. A matching logical dump alone cannot finish the
        // pending reservation.
        let backup = pg.backup();
        pg.start_logical_replacement(&backup, async || {
            cutover_admin_sql(&admin, PROVISION_CUTOVER_ROLE).await;
            cutover_admin_sql(&admin, GRANT_CUTOVER_IDENTITY).await;
        })
        .await;
        assert_same_endpoint(&pg);
        assert_ne!(
            cutover_system_id(&pg_config, id, WAL_TITLE).await,
            original_system
        );
        refuses_physical_database(import(&canonical, &config, true));
        assert_eq!(fs::read_to_string(&marker).unwrap(), pending);
        pg.restart_original().await;
        assert_same_endpoint(&pg);
        assert_eq!(
            cutover_system_id(&pg_config, id, WAL_TITLE).await,
            original_system
        );
        cutover_admin_sql(&admin, REVOKE_CUTOVER_IDENTITY).await;
        product.refused(
            import(&canonical, &config, true),
            "cannot read PostgreSQL physical database identity",
        );
        assert_eq!(fs::read_to_string(&marker).unwrap(), pending);
        cutover_admin_sql(&admin, GRANT_CUTOVER_IDENTITY).await;
        let verified = import(&canonical, &config, true)
            .collect_private_output(WAIT)
            .unwrap();
        assert!(
            verified.status.success(),
            "{}",
            String::from_utf8_lossy(&verified.stderr)
        );
        assert_eq!(fs::read_to_string(&marker).unwrap(), completed);
    }
    assert_eq!(workspace_import::sqlite_files(&canonical), before);
    let mut file = source
        .drive
        .as_ref()
        .map(|(saved, _)| saved["entry"]["entry"].clone());
    let mut pg_receipt = None;
    for restart in [false, true] {
        if restart && !preexisting_drive {
            pg.restart().await;
        }
        refuses(&wrong);
        assert!(!wrong_root.join("drives").exists());
        assert_eq!(
            fs::read_dir(wrong_root.join("server/feature-storage"))
                .unwrap()
                .count(),
            0
        );
        let server = product.serve(&config, false);
        let url = ready(&server, &http).await;
        let route = format!("{url}/api/w/{id}/drive");
        let member = &source.member.token;
        let ticket = workspace_json(
            http.get(format!(
                "{}/T-1",
                workspace_import::ticket_collection(&url, id)
            ))
            .bearer_auth(member),
            StatusCode::OK,
        )
        .await;
        assert_eq!(ticket["title"], WAL_TITLE);
        workspace_json(
            http.get(format!("{route}/root"))
                .bearer_auth(&source.outsider.token),
            StatusCode::FORBIDDEN,
        )
        .await;
        if let Some((_, old_receipt)) = &source.drive {
            let receipt = workspace_json(
                http.get(format!("{route}/requests/legacy-drive-file"))
                    .bearer_auth(member),
                StatusCode::OK,
            )
            .await;
            assert_eq!(&receipt, old_receipt);
        } else if !restart {
            assert!(!source.drive_root.join("drives").exists());
            let root = workspace_json(
                http.get(format!("{route}/root")).bearer_auth(member),
                StatusCode::OK,
            )
            .await;
            let saved = workspace_json(http.post(format!("{route}/mutate")).bearer_auth(member).json(&json!({
                "request_id":"first-use","mutation":{"operation":"create_text","parent":root["entry"],
                "name":"First.txt","text":"prior bytes","content_type":"text/plain"}
            })), StatusCode::OK).await;
            file = Some(saved["entry"]["entry"].clone());
        }
        let file = file.as_ref().unwrap();
        let node = file["node_id"].as_str().unwrap();
        let read_file = || {
            http.get(format!(
                "{route}/read-text?entry_workspace_id={id}&id={node}"
            ))
            .bearer_auth(member)
        };
        let read = workspace_json(read_file(), StatusCode::OK).await;
        assert_eq!(&read["entry"]["entry"], file);
        if !restart {
            assert_eq!(read["text"], "prior bytes");
            let saved = workspace_json(http.post(format!("{route}/mutate")).bearer_auth(member).json(&json!({
                "request_id":"update-after-cutover","mutation":{"operation":"update_text","id":file,
                "expected_mutation_id":read["entry"]["last_mutation_id"],"text":"PG-authorized bytes","content_type":"text/plain"}
            })), StatusCode::OK).await;
            pg_receipt = Some(saved);
            if preexisting_drive {
                // Keep this Server alive through A's clean stop and B's
                // logical restore. Both startup and a new pooled connection
                // must reject B even though the endpoint and data match.
                let backup = pg.backup();
                pg.start_logical_replacement(&backup, async || {
                    cutover_admin_sql(&admin, PROVISION_CUTOVER_ROLE).await;
                    cutover_admin_sql(&admin, GRANT_CUTOVER_IDENTITY).await;
                })
                .await;
                assert_same_endpoint(&pg);
                assert_ne!(
                    cutover_system_id(&pg_config, id, WAL_TITLE).await,
                    original_system
                );
                refuses_physical_database(product.serve(&config, false));
                workspace_json(read_file(), StatusCode::SERVICE_UNAVAILABLE).await;
                assert_eq!(fs::read_to_string(&marker).unwrap(), completed);
                pg.restart_original().await;
                assert_same_endpoint(&pg);
                assert_eq!(
                    cutover_system_id(&pg_config, id, WAL_TITLE).await,
                    original_system
                );
                let recovered = workspace_json(read_file(), StatusCode::OK).await;
                assert_eq!(recovered["text"], "PG-authorized bytes");
                super::external_workdir_lifecycle::assert_cutover_provider_requires_fresh_db_identity(
                    &http,
                    &url,
                    id,
                    source.owner_token(),
                    &admin,
                )
                .await;
                assert_eq!(fs::read_to_string(&marker).unwrap(), completed);
            }
        } else {
            assert_eq!(read["text"], "PG-authorized bytes");
            assert_eq!(read["entry"]["last_mutation_id"], "update-after-cutover");
            let receipt = workspace_json(
                http.get(format!("{route}/requests/update-after-cutover"))
                    .bearer_auth(member),
                StatusCode::OK,
            )
            .await;
            assert_eq!(Some(&receipt["response"]), pg_receipt.as_ref());
        }
        assert_eq!(workspace_import::sqlite_files(&canonical), before);
        assert!(product.sqlite_barrier.is_file());
        server.shutdown().unwrap();
    }
    refuses(&unconfigured);
    refuse_old();
    assert_eq!(workspace_import::sqlite_files(&canonical), before);
    assert_eq!(source.archive_digest(), digest);
    pg.stop();
    legacy.fixture.cleanup().unwrap();
    product.finish();
}

#[cfg(all(
    target_os = "linux",
    feature = "postgres-catalog-validation",
    feature = "fixture-support"
))]
async fn cutover_system_id(config: &Config, workspace_id: &str, title: &str) -> String {
    tokio::time::timeout(WAIT, async {
        let (db, connection) = config.connect(NoTls).await.unwrap();
        let params: [&(dyn tokio_postgres::types::ToSql + Sync); 2] = [&workspace_id, &title];
        tokio::select! {
            result = db.query_one(
                "SELECT system_identifier::text, EXISTS(
                     SELECT 1 FROM yoi_catalog.typed_tickets WHERE workspace_id=$1 AND title=$2
                 ) FROM pg_catalog.pg_control_system()",
                &params,
            ) => {
                let row = result.unwrap();
                assert!(row.get::<_, bool>(1), "the endpoint must contain the imported Ticket");
                row.get(0)
            }
            result = connection => panic!("fixture database connection closed: {result:?}"),
        }
    })
    .await
    .expect("fixture database identity observation timed out")
}

#[cfg(all(
    target_os = "linux",
    feature = "postgres-catalog-validation",
    feature = "fixture-support"
))]
const PROVISION_CUTOVER_ROLE: &str = "CREATE ROLE fixture_cutover LOGIN NOSUPERUSER;
    ALTER DATABASE fixture_db OWNER TO fixture_cutover;
    REVOKE EXECUTE ON FUNCTION pg_catalog.pg_control_system() FROM PUBLIC";
#[cfg(all(
    target_os = "linux",
    feature = "postgres-catalog-validation",
    feature = "fixture-support"
))]
pub(super) const GRANT_CUTOVER_IDENTITY: &str =
    "GRANT EXECUTE ON FUNCTION pg_catalog.pg_control_system() TO fixture_cutover";
#[cfg(all(
    target_os = "linux",
    feature = "postgres-catalog-validation",
    feature = "fixture-support"
))]
pub(super) const REVOKE_CUTOVER_IDENTITY: &str =
    "REVOKE EXECUTE ON FUNCTION pg_catalog.pg_control_system() FROM fixture_cutover";

#[cfg(all(
    target_os = "linux",
    feature = "postgres-catalog-validation",
    feature = "fixture-support"
))]
async fn cutover_admin_sql(config: &Config, sql: &str) {
    tokio::time::timeout(WAIT, async {
        let (db, connection) = config.connect(NoTls).await.unwrap();
        tokio::select! {
            result = db.batch_execute(sql) => result.unwrap(),
            result = connection => panic!("fixture admin connection closed: {result:?}"),
        }
    })
    .await
    .expect("fixture role provisioning timed out");
}

#[cfg(all(
    target_os = "linux",
    feature = "postgres-catalog-validation",
    feature = "fixture-support"
))]
fn refuses_physical_database(process: ProductCliProcess) {
    let output = process.collect_private_output(WAIT).unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(1), "{stderr}");
    assert!(
        output.stdout.is_empty(),
        "a rejected command must not publish a result"
    );
    assert!(!stderr.contains("catalog listening"), "{stderr}");
    assert!(
        stderr.contains(
            "PostgreSQL physical database identity does not match the Host catalog transfer"
        ),
        "{stderr}"
    );
}
