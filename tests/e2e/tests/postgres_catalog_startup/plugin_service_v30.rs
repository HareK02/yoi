//! Real product startup from the oldest supported catalog to the current one.
//! Run these opt-in cases with the official v30 binary in
//! `YOI_E2E_V30_SERVER_BIN` and the candidate in `YOI_E2E_SERVER_BIN`;
//! neither binary is built here.

use super::*;
use tokio::task::JoinHandle;
use tokio_postgres::Client as PgClient;

const SERVICE_TABLES: &[&str] = &[
    "plugin_service_consumers",
    "plugin_service_retention",
    "plugin_service_released_proofs",
    "plugin_service_recovery_audit",
    "plugin_service_delivery_attempts",
];
const DELIVERY_GUARD: &str = "yoi_catalog.plugin_service_delivery_attempt_guard()";

type PluginSnapshot = Vec<(&'static str, Vec<String>)>;

struct UpgradeFixture {
    product: Product,
    config: PathBuf,
    http: Client,
    pg: PgFixture,
    db: PgClient,
    driver: JoinHandle<Result<(), tokio_postgres::Error>>,
    retained: PluginSnapshot,
}

impl UpgradeFixture {
    async fn from_official_v30() -> Self {
        let v30 = fs::canonicalize(
            std::env::var_os("YOI_E2E_V30_SERVER_BIN")
                .expect("set YOI_E2E_V30_SERVER_BIN to the official v30 yoi-server binary"),
        )
        .expect("resolve the supplied v30 yoi-server binary");
        let product = Product::with_selector(CatalogSelector::Product);
        let pg = PgFixture::start().await;
        let pg_config = pg.config();
        let config = product.config("catalog.toml", &pg_config, CATALOG_ID);
        let drive = product.fixture.root().join("drive");
        fs::create_dir_all(drive.join("server/feature-storage")).unwrap();
        Product::set_drive_root(&config, &drive.canonicalize().unwrap());
        let http = Client::builder().timeout(WAIT).no_proxy().build().unwrap();
        let (mut db, connection) = pg_config.connect(NoTls).await.unwrap();
        let driver = tokio::spawn(connection);

        // Use the same private root, catalog identity, drive root and DB for
        // both binaries. The old process, not test SQL, creates the v30 schema.
        let old = product
            .fixture
            .spawn_private_product(
                &v30,
                &[
                    "serve",
                    "--listen",
                    "127.0.0.1:0",
                    CatalogSelector::Product.flag(),
                    config.to_str().unwrap(),
                    "--initialize-empty-catalog",
                ],
                &product.sqlite_barrier,
            )
            .unwrap();
        ready(&old, &http).await;
        assert_eq!(
            catalog_version(&db).await,
            30,
            "expected a v30 source catalog"
        );
        old.shutdown().unwrap();
        assert_eq!(launch_config_grant_shape(&db).await, [true; 6]);
        assert_eq!(diagnostic_archive_shape(&db).await, [false; 5]);
        assert_eq!(ticket_raw_metadata_column(&db).await, None);
        assert_eq!(legacy_removal_tables(&db).await, [false; 2]);
        assert!(!service_objects(&db).await.is_empty());
        assert_eq!(audit_provenance_column(&db).await, Some(true));
        assert_eq!(subject_deletion_tables(&db).await, [true; 5]);
        seed_retained_plugin_rows(&mut db).await;
        let retained = plugin_snapshot(&db).await;

        Self {
            product,
            config,
            http,
            pg,
            db,
            driver,
            retained,
        }
    }

    async fn assert_current_startup(&self) {
        let current = self.product.serve(&self.config, false);
        ready(&current, &self.http).await;
        assert_eq!(catalog_version(&self.db).await, CURRENT_CATALOG_VERSION);
        assert_combined_catalog_shape(&self.db).await;
        assert_eq!(audit_provenance_column(&self.db).await, Some(true));
        assert_eq!(plugin_snapshot(&self.db).await, self.retained);
        assert_eq!(subject_deletion_tables(&self.db).await, [true; 5]);
        assert!(asset_archives_installed(&self.db).await);
        assert_eq!(passkey_tables(&self.db).await, [true; 3]);
        for table in SERVICE_TABLES {
            let count: i64 = self
                .db
                .query_one(&format!("SELECT count(*) FROM yoi_catalog.{table}"), &[])
                .await
                .unwrap()
                .get(0);
            assert_eq!(count, 0, "new Service owner {table} must start empty");
        }
        let shape = self
            .db
            .query_one(
                "SELECT (SELECT relkind = 'S' FROM pg_class WHERE oid =
                      to_regclass('yoi_catalog.plugin_service_released_proofs_release_sequence_seq')),
                    EXISTS (SELECT FROM pg_trigger
                      WHERE tgrelid = 'yoi_catalog.plugin_service_delivery_attempts'::regclass
                        AND tgname = 'plugin_service_delivery_attempt_guard'
                        AND tgfoid = to_regprocedure($1) AND NOT tgisinternal)",
                &[&DELIVERY_GUARD],
            )
            .await
            .unwrap();
        assert_eq!(shape.get::<_, Option<bool>>(0), Some(true));
        assert!(shape.get::<_, bool>(1));
        current.shutdown().unwrap();
    }

    fn finish(mut self) {
        drop(self.db);
        self.driver.abort();
        self.pg.stop();
        self.product.finish();
    }
}

async fn seed_retained_plugin_rows(db: &mut PgClient) {
    // Like the Plugin catalog fixture, seed realistic retained shapes directly
    // without having to launch a Runtime or execute any Plugin. Keep both text
    // JSON and a bytea response so the snapshot checks payloads, not just keys.
    let tx = db.transaction().await.unwrap();
    let now = chrono::Utc::now().timestamp_millis();
    let expiry = now + 600_000;
    tx.batch_execute(
        r#"SET LOCAL search_path = yoi_catalog, pg_temp;
        INSERT INTO accounts (account_id, kind, handle, display_name, created_at, updated_at)
            VALUES ('fixture-owner', 'user', 'fixture-owner', 'Fixture', '1', '1');
        INSERT INTO workspaces
            (workspace_id, display_name, state, created_at, updated_at, owner_account_id)
            VALUES ('fixture-w', 'Fixture', 'active', '1', '1', 'fixture-owner');
        INSERT INTO plugin_installations
            (workspace_id, installation_id, alias, package_id, last_operation)
            VALUES ('fixture-w', 'fixture-installation', 'fixture', 'fixture.plugin', 'install-1');
        INSERT INTO plugin_artifacts
            (workspace_id, installation_id, artifact_digest, package_digest, version, artifact_size, metadata_json)
            VALUES ('fixture-w', 'fixture-installation', 'sha256:' || repeat('a',64),
                    'sha256:' || repeat('b',64), '0.1.0', 1, '{ "fixture": "artifact" }');
        INSERT INTO plugin_operations
            (workspace_id, operation_id, actor, kind, operation_key, fingerprint, result_json)
            VALUES ('fixture-w', 'install-1', 'fixture-owner', 'install', 'install-key', repeat('c',64),
                    '{ "installation_id": "fixture-installation" }');
        INSERT INTO plugin_execution_plans
            (workspace_id, plan_id, actor, operation_key, fingerprint, plan_json, pin_state)
            VALUES ('fixture-w', 'fixture-plan', 'fixture-owner', 'plan-key', 'sha256:' || repeat('d',64),
                    '{ "fixture": "plan" }', 'released');
        INSERT INTO plugin_data_cells
            (workspace_id, installation_id, ticket_id, collection, schema_id, schema_version,
             cell_key, last_write, value_json)
            VALUES ('fixture-w', 'fixture-installation', 'retained-ticket', 'notes', 'note', '1',
                    'live', 'fixture-put', '{ "note": "retained" }'),
                   ('fixture-w', 'fixture-installation', 'retained-ticket', 'notes', 'note', '1',
                    'deleted', 'fixture-delete', NULL);
        INSERT INTO plugin_references (workspace_id, kind, owner, installation_id, artifact_digest)
            VALUES ('fixture-w', 'data', 'fixture-data', 'fixture-installation', 'sha256:' || repeat('a',64));"#,
    )
    .await
    .unwrap();
    tx.execute(
        r#"INSERT INTO plugin_invocations
            (workspace_id, invocation_id, plan_id, plan_fingerprint, installation_id, runtime_id, worker_id,
             execution_json, consumer_key, consumer_json, created_at_ms, expires_at_ms)
            VALUES ('fixture-w', 'fixture-invocation', 'fixture-plan', 'sha256:' || repeat('d',64),
                    'fixture-installation', 'fixture-runtime', 'fixture-worker',
                    '{"runtime_id":"fixture-runtime","worker_id":"fixture-worker",
                      "principal_id":"worker:fixture-runtime/fixture-worker"}', '["tool_call","fixture-call"]',
                    '{ "kind": "tool_call", "tool_call_id": "fixture-call", "tool_name": "example_echo" }',
                    $1, $2)"#,
        &[&now, &expiry],
    )
    .await
    .unwrap();
    tx.execute(
        r#"INSERT INTO plugin_effect_receipts
            (workspace_id, invocation_id, effect_key, fingerprint, admitted_at_ms, state, native_admission,
             response_status, response_headers, response_body)
            VALUES ('fixture-w', 'fixture-invocation', 'effect-key', 'sha256:' || repeat('e',64), $1,
                    'completed', TRUE, 200, '[]', decode('00017fff','hex'))"#,
        &[&now],
    )
    .await
    .unwrap();
    tx.batch_execute(
        r#"INSERT INTO plugin_data_receipts
            (workspace_id, invocation_id, operation_key, namespace_json, fingerprint,
             mutation_id, result_digest, result_json)
            VALUES ('fixture-w', 'fixture-invocation', 'fixture-put',
                    '{ "installation_id": "fixture-installation" }', 'sha256:' || repeat('f',64),
                    'fixture-put', 'sha256:' || repeat('1',64), '{ "mutation_id": "fixture-put" }');"#,
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
}

async fn plugin_snapshot(db: &PgClient) -> PluginSnapshot {
    let mut snapshot = Vec::new();
    for (table, expected_count) in [
        ("plugin_installations", 1),
        ("plugin_artifacts", 1),
        ("plugin_operations", 1),
        ("plugin_execution_plans", 1),
        ("plugin_invocations", 1),
        ("plugin_effect_receipts", 1),
        ("plugin_data_cells", 2),
        ("plugin_data_receipts", 1),
        ("plugin_references", 1),
    ] {
        // JSON stored in text columns remains a string in this projection:
        // comparison covers its original bytes, including whitespace.
        let rows: Vec<String> = db
            .query(
                &format!(
                    "SELECT to_jsonb(t)::text COLLATE \"C\" FROM yoi_catalog.{table} t ORDER BY 1"
                ),
                &[],
            )
            .await
            .unwrap()
            .into_iter()
            .map(|row| row.get(0))
            .collect();
        assert_eq!(rows.len(), expected_count, "retained rows in {table}");
        snapshot.push((table, rows));
    }
    snapshot
}

async fn asset_archives_installed(db: &PgClient) -> bool {
    db.query_one(
        "SELECT to_regclass('yoi_catalog.workdir_create_legacy_ssh_archives') IS NOT NULL",
        &[],
    )
    .await
    .unwrap()
    .get(0)
}

async fn service_objects(db: &PgClient) -> Vec<String> {
    // Look beyond the version precheck: include indexes, sequences, functions
    // and non-internal triggers as well as the owner tables themselves.
    db.query(
        "SELECT object FROM (
            SELECT 'relation:' || relname FROM pg_class
              WHERE relnamespace = 'yoi_catalog'::regnamespace AND starts_with(relname, 'plugin_service_')
            UNION ALL
            SELECT 'function:' || proname FROM pg_proc
              WHERE pronamespace = 'yoi_catalog'::regnamespace AND starts_with(proname, 'plugin_service_')
            UNION ALL
            SELECT 'trigger:' || tgname FROM pg_trigger JOIN pg_class ON tgrelid = pg_class.oid
              WHERE relnamespace = 'yoi_catalog'::regnamespace AND NOT tgisinternal
                AND starts_with(tgname, 'plugin_service_')
        ) AS objects(object) ORDER BY object",
        &[],
    )
    .await
    .unwrap()
    .into_iter()
    .map(|row| row.get(0))
    .collect()
}

async fn passkey_tables(db: &PgClient) -> [bool; 3] {
    let row = db
        .query_one(
            "SELECT to_regclass('yoi_catalog.auth_challenges') IS NOT NULL,
                to_regclass('yoi_catalog.passkey_addition_codes') IS NOT NULL,
                to_regclass('yoi_catalog.passkey_addition_receipts') IS NOT NULL",
            &[],
        )
        .await
        .unwrap();
    std::array::from_fn(|index| row.get(index))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires pinned PostgreSQL and explicit v30/current yoi-server binaries"]
async fn official_v30_upgrades_to_current_with_retained_plugin_rows() {
    let fixture = UpgradeFixture::from_official_v30().await;
    fixture.assert_current_startup().await;
    fixture.finish();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires pinned PostgreSQL and explicit v30/current yoi-server binaries"]
async fn official_v30_survives_late_removal_receipt_ddl_conflict() {
    let fixture = UpgradeFixture::from_official_v30().await;
    let before = service_objects(&fixture.db).await;
    assert!(asset_archives_installed(&fixture.db).await);
    // The type is invisible to the relation precheck but collides with the
    // second removal table, after diagnostic and Ticket metadata DDL.
    fixture
        .db
        .batch_execute(
            "CREATE TYPE yoi_catalog.legacy_runtime_removal_operations AS ENUM ('fixture')",
        )
        .await
        .unwrap();
    fixture.product.refused(
        fixture.product.serve(&fixture.config, false),
        "DB executor unavailable",
    );
    assert_eq!(catalog_version(&fixture.db).await, 30);
    assert_eq!(launch_config_grant_shape(&fixture.db).await, [true; 6]);
    assert_eq!(diagnostic_archive_shape(&fixture.db).await, [false; 5]);
    assert_eq!(ticket_raw_metadata_column(&fixture.db).await, None);
    assert_eq!(legacy_removal_tables(&fixture.db).await, [false; 2]);
    assert_eq!(audit_provenance_column(&fixture.db).await, Some(true));
    assert_eq!(plugin_snapshot(&fixture.db).await, fixture.retained);
    assert_eq!(service_objects(&fixture.db).await, before);
    assert_eq!(subject_deletion_tables(&fixture.db).await, [true; 5]);
    assert_eq!(passkey_tables(&fixture.db).await, [true; 3]);
    assert!(asset_archives_installed(&fixture.db).await);
    fixture
        .db
        .batch_execute("DROP TYPE yoi_catalog.legacy_runtime_removal_operations")
        .await
        .unwrap();
    fixture.assert_current_startup().await;
    fixture.finish();
}
