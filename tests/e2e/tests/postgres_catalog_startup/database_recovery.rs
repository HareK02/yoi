//! Only the test admits requests, and only its owned PG fixture is stopped.
//! The two backups are restored offline into separate empty private clusters.

use std::{collections::BTreeMap, time::Instant};

use tokio_postgres::IsolationLevel;
use yoi_workspace_server::worker_source::PostgresCatalog;

use super::{
    recovery::{Legacy, Listener},
    workspace_import::{self, CONTROL_WS, GRANT, MEMBER},
    *,
};

const REMOVE: &str = "recovery-member-remove";
const READD: &str = "recovery-member-readd";
const TITLE: &str = "Committed before PostgreSQL outage";
const BODY: &str = "Retain this confirmed Ticket and closure";
const RETENTION: &str = "workspace_worker_retention_policies";
const RETENTION_PINS: &str = "workspace_worker_retention_policy_snapshots";
const OUTBOX: &str = "typed_ticket_service_outbox_sequence_seq";

struct Snapshot {
    tables: BTreeMap<String, Vec<String>>,
    sequences: BTreeMap<String, (i64, bool)>,
}

impl Snapshot {
    fn rows(&self, table: &str) -> Vec<Value> {
        self.tables[table]
            .iter()
            .map(|row| serde_json::from_str(row).unwrap())
            .collect()
    }

    fn next_ticket(&self, workspace: &str) -> i64 {
        self.rows("workspace_resource_key_counters")
            .iter()
            .find(|row| row["workspace_id"] == workspace && row["resource_kind"] == "ticket")
            .unwrap()["next_sequence"]
            .as_i64()
            .unwrap()
    }
}

async fn observe(pg: &Config) -> Snapshot {
    let (mut client, conn) = pg.connect(NoTls).await.unwrap();
    let driver = tokio::spawn(conn);
    // All write callers are fenced/drained. In particular there are no
    // concurrent sequence advances (sequence state is not MVCC).
    let tx = client
        .build_transaction()
        .isolation_level(IsolationLevel::RepeatableRead)
        .read_only(true)
        .start()
        .await
        .unwrap();
    tx.batch_execute("SET LOCAL statement_timeout = '3s'")
        .await
        .unwrap();
    let mut snapshot = Snapshot {
        tables: BTreeMap::new(),
        sequences: BTreeMap::new(),
    };
    let relations = tx
        .query(
            "SELECT relname::text, quote_ident(relname), relkind::text
             FROM pg_class JOIN pg_namespace ON pg_namespace.oid = relnamespace
             WHERE nspname = 'yoi_catalog' AND relkind IN ('r','S')",
            &[],
        )
        .await
        .unwrap();
    for rel in relations {
        let name: String = rel.get(0);
        let quoted: &str = rel.get(1);
        if rel.get::<_, &str>(2) == "S" {
            let row = tx
                .query_one(
                    &format!("SELECT last_value,is_called FROM yoi_catalog.{quoted}"),
                    &[],
                )
                .await
                .unwrap();
            snapshot.sequences.insert(name, (row.get(0), row.get(1)));
        } else {
            let rows = tx.query(&format!("SELECT to_jsonb(r)::text COLLATE \"C\" AS v FROM yoi_catalog.{quoted} r ORDER BY v"), &[]).await.unwrap();
            snapshot
                .tables
                .insert(name, rows.iter().map(|row| row.get(0)).collect());
        }
    }
    let identity = snapshot.rows("catalog_identity");
    assert_eq!(identity.len(), 1);
    assert_eq!(identity[0]["catalog_id"], CATALOG_ID);
    assert_eq!(identity[0]["schema_version"], CURRENT_CATALOG_VERSION);
    tx.commit().await.unwrap();
    drop(client);
    driver.await.unwrap().unwrap();
    snapshot
}

// A match is a necessary check on a known, independently established commit
// boundary in this sealed rehearsal. It is not a proof of unknown admissions.
fn reconcile(expected: &Snapshot, observed: &Snapshot) -> Result<(), String> {
    if !expected.tables.keys().eq(observed.tables.keys()) {
        return Err("relation inventory differs".into());
    }
    for (name, rows) in &expected.tables {
        if *rows != observed.tables[name] {
            return Err(format!("recovery differs in {name}"));
        }
    }
    if expected.sequences != observed.sequences {
        return Err("sequence state differs".into());
    }
    Ok(())
}

fn stamp(stage: &str, start: Instant) {
    eprintln!(
        "PG database recovery {stage}: {} ms",
        start.elapsed().as_millis()
    );
}

async fn create_ticket(
    http: &Client,
    tickets: &str,
    token: &str,
    title: &str,
    body: &str,
    state: &str,
) -> Value {
    // The independent import slice has no repository registration.
    workspace_json(
        http.post(tickets).bearer_auth(token).json(&json!({
            "title":title,"body":body,"workflow_state":state,"kind":"task","priority":"P2",
            "labels":[],"risk_flags":[],"targets":[]
        })),
        StatusCode::OK,
    )
    .await
}

async fn run() {
    let product = Product::new();
    let sqlite = Legacy::new();
    let (archive, owner, member, outsider) = workspace_import::control_archive(&product, &sqlite);
    let owner = owner["access_token"].as_str().unwrap();
    let http = Client::builder()
        .timeout(WAIT)
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();
    let mut source = PgFixture::start().await;
    let pg = source.config();
    let start = Instant::now();
    PostgresCatalog::import_synthetic_sqlite_workspace(&archive, workspace_import::endpoint(&pg))
        .await
        .unwrap();
    PostgresCatalog::verify_synthetic_sqlite_workspace(&archive, workspace_import::endpoint(&pg))
        .await
        .unwrap();
    let imported = observe(&pg).await;
    assert_eq!(
        imported.rows("workspace_membership_operations")[0]["operation_key"],
        GRANT
    );
    assert_eq!(
        imported.rows("worker_mutation_source_proof_jtis")[0]["jti"],
        "fixture-consumed"
    );
    assert_eq!(imported.sequences[OUTBOX], (11, false));
    stamp("supported import + independent verification", start);

    let start = Instant::now();
    let stale = source.backup();
    stamp("backup before accepted writes", start);
    let config = product.config("source.toml", &pg, CATALOG_ID);
    let first = Listener::ready(product.serve(&config, false), &http).await;
    workspace_import::check_scoped_reads(&http, &first.url, owner, &member, &outsider).await;
    let remove = |url: &str| {
        http.delete(format!(
            "{url}/api/w/{CONTROL_WS}/members/{}",
            member.account
        ))
        .bearer_auth(owner)
        .json(&json!({"operation_key": REMOVE, "expected_membership_key": GRANT}))
    };
    let removed = workspace_json(remove(&first.url), StatusCode::OK).await;
    assert_eq!(removed["present"], false);
    assert_eq!(removed["replayed"], false);
    let readded = workspace_json(
        http.post(format!("{}/api/w/{CONTROL_WS}/members", first.url))
            .bearer_auth(owner)
            .json(
                &json!({"operation_key": READD, "expected_membership_change_key": REMOVE,
                          "account_handle": MEMBER}),
            ),
        StatusCode::OK,
    )
    .await;
    assert_eq!(readded["membership_key"], READD);
    assert_eq!(readded["replayed"], false);
    let tickets = workspace_import::ticket_collection(&first.url, CONTROL_WS);
    let confirmed = create_ticket(&http, &tickets, &member.token, TITLE, BODY, "closed").await;
    assert_eq!(confirmed["resource_key"], "T-5");
    let ticket_id = confirmed["id"].as_str().unwrap();
    let closure_key = format!("create-closed:{ticket_id}");

    // PG v5 normally creates a retention policy and a pinned snapshot for a
    // new Workspace. Check these nonempty PG-native rows too, without making
    // any claim about importing unsupported legacy SQLite policy rows.
    let new_workspace = workspace_json(
        http.post(format!("{}{WORKSPACES}", first.url))
            .bearer_auth(owner)
            .json(&json!({"operation_key":"pg-recovery-retention", "display_name":"PG-native retention control"})),
        StatusCode::CREATED,
    ).await;
    let new_workspace = &new_workspace["workspace"];
    let new_workspace_id = new_workspace["workspace_id"].as_str().unwrap();

    // The sole caller has drained every request including authorizations.
    // Leave the Server up, but submit no further requests before the DB fault.
    let start = Instant::now();
    let committed = observe(&pg).await;
    assert!(committed.tables["api_tokens"] != imported.tables["api_tokens"]);
    let operations = committed.rows("workspace_membership_operations");
    assert_eq!(operations.len(), 3);
    for key in [GRANT, REMOVE, READD] {
        assert!(operations.iter().any(|op| op["operation_key"] == key));
    }
    assert_eq!(
        committed.rows("typed_ticket_case_history")[0]["operation_key"],
        closure_key
    );
    assert_eq!(committed.next_ticket(CONTROL_WS), 6);
    assert_eq!(committed.next_ticket(new_workspace_id), 1);
    assert_eq!(committed.sequences[OUTBOX], (11, true));
    let policies = committed.rows(RETENTION);
    let current_policy = policies
        .iter()
        .find(|row| row["workspace_id"] == new_workspace_id)
        .unwrap();
    let pins = committed.rows(RETENTION_PINS);
    let pinned = pins
        .iter()
        .find(|row| row["workspace_id"] == new_workspace_id)
        .unwrap();
    assert_eq!(current_policy["policy_id"], pinned["policy_id"]);
    assert_eq!(current_policy["policy_digest"], pinned["policy_digest"]);
    let current = source.backup();
    stamp(
        "committed separate read + backup after accepted writes",
        start,
    );

    let outage = Instant::now();
    source.stop_immediately();
    assert!(pg.connect(NoTls).await.is_err(), "failed PG still connects");
    for request in [
        http.get(format!("{}{ACCESS}", first.url))
            .bearer_auth(owner),
        http.get(format!("{tickets}/T-5"))
            .bearer_auth(&member.token),
    ] {
        let failure = workspace_json(request, StatusCode::SERVICE_UNAVAILABLE).await;
        assert!(failure.get("initial_post").is_none());
        assert!(!failure.to_string().contains(BODY));
    }
    first.fence(false).await;
    // The failed cluster stays stopped from here on. The original SQLite
    // data was never served and isn't a recovery candidate after admission.
    stamp(
        "PG immediate stop, fail-closed HTTP and Server fence",
        outage,
    );

    let start = Instant::now();
    let mut candidate = PgFixture::start().await;
    candidate.restore(&stale);
    let stale_state = observe(&candidate.config()).await;
    // A valid archive, same catalog and schema, but it predates confirmed
    // writes. Keep both listeners closed and never even probe with a bearer.
    reconcile(&imported, &stale_state).unwrap();
    assert!(
        reconcile(&committed, &stale_state).is_err(),
        "stale backup passed the reconciliation gate"
    );
    for table in [
        "api_tokens",
        "workspace_membership_operations",
        "typed_ticket_case_history",
        "typed_ticket_service_outbox",
        "workspace_resource_key_counters",
        RETENTION,
        RETENTION_PINS,
    ] {
        assert!(
            stale_state.tables[table] != committed.tables[table],
            "stale backup should lack committed {table}"
        );
    }
    assert_ne!(stale_state.sequences, committed.sequences);
    candidate.stop();
    stamp("stale restore + reconciliation => HOLD (no Server)", start);
    stamp(
        "PG fault to HOLD decision and stale candidate stopped",
        outage,
    );

    let start = Instant::now();
    let mut restored = PgFixture::start().await;
    restored.restore(&current);
    let restored_pg = restored.config();
    stamp("new cluster and current backup restore", start);
    let start = Instant::now();
    // Only a match with the independently established confirmed state can
    // release this sealed caller; driver/restore errors panic before startup.
    reconcile(&committed, &observe(&restored_pg).await).unwrap();
    stamp("independent pre-start reconciliation", start);
    let config = product.config("restored.toml", &restored_pg, CATALOG_ID);
    let resumed = Listener::ready(product.serve(&config, false), &http).await;
    reconcile(&committed, &observe(&restored_pg).await).unwrap();
    let resume = Instant::now();
    let tickets = workspace_import::ticket_collection(&resumed.url, CONTROL_WS);
    let view = workspace_json(
        http.get(format!("{tickets}/T-5"))
            .bearer_auth(&member.token),
        StatusCode::OK,
    )
    .await;
    stamp("first authorized response after reconciliation", outage);
    assert_eq!(view["id"], ticket_id);
    assert_eq!(view["record_source"], "postgres_yoi_ticket");
    assert_eq!(view["initial_post"]["body"], BODY);
    assert_eq!(view["current_closure"]["operation_key"], closure_key);
    assert_eq!(view["closure_history"][0]["operation_key"], closure_key);
    workspace_import::check_scoped_reads(&http, &resumed.url, owner, &member, &outsider).await;

    let workspaces = workspace_json(
        http.get(format!("{}{WORKSPACES}", resumed.url))
            .bearer_auth(owner),
        StatusCode::OK,
    )
    .await;
    assert!(workspaces.as_array().unwrap().contains(new_workspace));

    let mut receipt = removed;
    receipt["replayed"] = json!(true);
    assert_eq!(
        workspace_json(remove(&resumed.url), StatusCode::OK).await,
        receipt
    );
    let replayed_grant = workspace_json(
        http.post(format!("{}/api/w/{CONTROL_WS}/members", resumed.url))
            .bearer_auth(owner)
            .json(&workspace_import::membership_intent()),
        StatusCode::OK,
    )
    .await;
    assert_eq!(replayed_grant["membership_key"], GRANT);
    assert_eq!(replayed_grant["replayed"], true);
    let replayed = observe(&restored_pg).await;
    for table in [
        "workspace_members",
        "workspace_membership_changes",
        "workspace_membership_operations",
    ] {
        assert_eq!(replayed.tables[table], committed.tables[table]);
    }

    let next = create_ticket(
        &http,
        &tickets,
        &member.token,
        "Next recovered Ticket",
        "After restore",
        "open",
    )
    .await;
    assert_eq!(next["resource_key"], "T-6");
    let resulting = observe(&restored_pg).await;
    assert_eq!(resulting.next_ticket(CONTROL_WS), 7);
    assert_eq!(resulting.next_ticket(new_workspace_id), 1);
    assert_eq!(resulting.sequences[OUTBOX], (12, true));
    let outbox = resulting.rows("typed_ticket_service_outbox");
    assert_eq!(outbox.len(), 3);
    assert!(
        outbox
            .iter()
            .any(|row| row["ticket_id"] == next["id"] && row["sequence"] == 12)
    );
    assert!(
        pg.connect(NoTls).await.is_err(),
        "failed source was reopened"
    );
    stamp(
        "resumed product reads, exact replays and next allocation",
        resume,
    );
    resumed.fence(false).await;
    restored.stop();
    sqlite.fixture.cleanup().unwrap();
    product.finish();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pg_failure_rejects_stale_backup_and_resumes_from_verified_backup() {
    tokio::time::timeout(Duration::from_secs(120), run())
        .await
        .expect("PostgreSQL backup recovery rehearsal deadline exceeded");
}

#[test]
fn backup_cli_rejects_host_lists_and_pins_private_credential_files() {
    use std::os::unix::fs::PermissionsExt;

    let fixture = ProcessFixture::new("pg-cli-isolation").unwrap();
    let root = fixture.root().canonicalize().unwrap();
    for tool in ["pg_dump", "pg_restore"] {
        let home = root.join(tool);
        fs::create_dir(&home).unwrap();
        let passfile = home.join("empty.pgpass");
        // No child process is created even if the two components are absolute.
        let split = format!(
            "{},{}",
            root.join("one").display(),
            root.join("two").display()
        );
        let error = pg_fixture::database_tool_command(Path::new(tool), Path::new(&split), &home)
            .expect_err("libpq host lists cannot be used as private sockets");
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
        assert!(!passfile.exists());

        let socket = root.join("single-socket");
        let cmd = pg_fixture::database_tool_command(Path::new(tool), &socket, &home).unwrap();
        let env = cmd.get_envs().collect::<BTreeMap<_, _>>();
        assert_eq!(env[std::ffi::OsStr::new("HOME")], Some(home.as_os_str()));
        assert_eq!(
            env[std::ffi::OsStr::new("PGPASSFILE")],
            Some(passfile.as_os_str())
        );
        let meta = fs::metadata(&passfile).unwrap();
        assert_eq!(meta.permissions().mode() & 0o777, 0o600);
        assert_eq!(meta.len(), 0);
        let args = cmd.get_args().collect::<Vec<_>>();
        let i = args.iter().position(|arg| *arg == "--host").unwrap();
        assert_eq!(args[i + 1], socket.as_os_str());
    }
    fixture.cleanup().unwrap();
}
