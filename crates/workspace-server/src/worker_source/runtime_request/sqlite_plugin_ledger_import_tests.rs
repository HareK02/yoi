//! Real aggregate import of receipts, without starting either product server.
use super::*;
use crate::plugin_receipt::{self as ledger, postgres::InvocationLedger};
use server_api::{
    PluginConsumer, PluginEffectObservation, PluginHostErrorCode, PluginHttpResponse,
};

const FP: &str = "sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
const NOW: i64 = 100;
const RETENTION: i64 = 50;

fn consumer(call: &str) -> PluginConsumer {
    PluginConsumer::ToolCall {
        tool_call_id: call.into(),
        tool_name: "example_echo".into(),
    }
}

pub(super) fn seed_retired_plugin(db: &Connection) -> crate::plugin_plan::StoredPluginPlan {
    let plan = ledger::tests::make_plan(
        "plan",
        "config",
        "workspace",
        "runtime",
        "worker",
        "principal",
    );
    // The old installation and plan are already retired; their historical
    // invocation rows have no dependency on a surviving artifact file.
    db.execute("INSERT INTO plugin_installations VALUES ('workspace','installation','alias','package','operation',1)", []).unwrap();
    let saved = server_api::PluginOperationResponse {
        operation_id: "operation".into(),
        kind: server_api::PluginOperationKind::Uninstall,
        installation: crate::plugin_catalog::load_installation(db, "workspace", "installation")
            .unwrap(),
    };
    db.execute(
        "INSERT INTO plugin_operations VALUES ('workspace','operation','[\"fixture-account\",\"fixture-user\"]',
            'uninstall','uninstall-key',?1,?2)",
        rusqlite::params!["a".repeat(64), serde_json::to_string(&saved).unwrap()],
    )
    .unwrap();
    db.execute("INSERT INTO plugin_execution_plans VALUES ('workspace','plan','fixture','operation',?1,?2,'released')",
        rusqlite::params![plan.fingerprint, plan.plan.canonical_json().unwrap()]).unwrap();
    plan
}

fn seed(db: &Connection) {
    let plan = seed_retired_plugin(db);
    let tx = db.unchecked_transaction().unwrap();
    let expired = ledger::begin(
        &tx,
        &plan,
        "installation",
        &consumer("old"),
        NOW - 80,
        RETENTION,
    )
    .unwrap();
    let active = ledger::begin(
        &tx,
        &plan,
        "installation",
        &consumer("active"),
        NOW,
        RETENTION,
    )
    .unwrap();
    assert_eq!(
        ledger::effect_admit(&tx, &expired, "old-key", FP, NOW - 75).unwrap(),
        ledger::EffectAdmission::Dispatch
    );
    ledger::cancel(&tx, "workspace", &expired.invocation_id).unwrap();
    assert_eq!(ledger::prune(&tx, "workspace", NOW).unwrap(), 1);
    for key in ["pending", "binary", "empty"] {
        assert_eq!(
            ledger::effect_admit(&tx, &active, key, FP, NOW).unwrap(),
            ledger::EffectAdmission::Dispatch
        );
    }
    for (key, body) in [("binary", vec![0, 255, 128]), ("empty", vec![])] {
        ledger::effect_complete(
            &tx,
            &active,
            key,
            FP,
            &Ok(PluginHttpResponse {
                status: 503,
                headers: vec![("x-r".into(), "a".into()), ("x-r".into(), "b".into())],
                body,
            }),
        )
        .unwrap();
    }
    tx.commit().unwrap();
}

#[test]
fn archive_rejects_ledger_cross_row_mismatch() {
    // Keep source shape and per-row checks intact but violate a cross-row fact.
    let (_dir, file) = archive_with(|db| {
        seed(db);
        db.execute(
            "UPDATE plugin_invocations SET expired=1 WHERE NOT expired",
            [],
        )
        .unwrap();
    });
    assert!(
        matches!(Snapshot::read(&file), Err(Error::Config(message)) if message.contains("Plugin invocation ledger"))
    );
}

#[tokio::test]
#[ignore = "requires the pinned PostgreSQL 17 distribution; run via nix shell .#postgresql-test"]
async fn plugin_ledger_aggregate_round_trip_preserves_rows_and_blocks_pending_redispatch() {
    let (_dir, file) = archive_with(seed);
    let original = std::fs::read(&file).unwrap();
    let sqlite = Connection::open(&file).unwrap();
    let (id, stored_unknown): (String, String) = sqlite.query_row(
        "SELECT invocation_id, error_json FROM plugin_effect_receipts WHERE effect_key='pending'", [],
        |row| Ok((row.get(0)?, row.get(1)?)),
    ).unwrap();
    drop(sqlite);
    let mut fixture = pg_fixture::PgFixture::start().await;
    let config = fixture.config();
    let end = endpoint(&config);
    PostgresCatalog::import_synthetic_sqlite_workspace(&file, end)
        .await
        .unwrap();
    PostgresCatalog::verify_synthetic_sqlite_workspace(&file, endpoint(&config))
        .await
        .unwrap();
    assert_eq!(std::fs::read(&file).unwrap(), original);
    let (mut pg, connection) = config.connect(NoTls).await.unwrap();
    let driver = tokio::spawn(connection);
    pg.batch_execute("SET search_path=yoi_catalog,pg_temp")
        .await
        .unwrap();
    let rows = pg.query("SELECT effect_key,state,response_body,response_status,error_json FROM plugin_effect_receipts ORDER BY effect_key", &[]).await.unwrap();
    assert_eq!(rows.len(), 4);
    assert_eq!(rows[0].get::<_, &str>(0), "binary");
    assert_eq!(rows[0].get::<_, Vec<u8>>(2), [0, 255, 128]);
    assert_eq!(rows[1].get::<_, &str>(0), "empty");
    assert_eq!(rows[1].get::<_, Option<Vec<u8>>>(2), Some(vec![]));
    assert_eq!(rows[2].get::<_, &str>(1), "expired");
    assert_eq!(rows[2].get::<_, Option<Vec<u8>>>(2), None);
    assert_eq!(rows[2].get::<_, Option<i32>>(3), None);
    assert_eq!(rows[3].get::<_, &str>(4), stored_unknown);

    let tx = pg.transaction().await.unwrap();
    let owner = InvocationLedger::new(&tx).await.unwrap();
    let invocation = owner.lookup("workspace", &id).await.unwrap();
    assert_eq!(invocation.expires_at_ms, NOW + RETENTION);
    let replay = owner
        .effect_admit(&invocation, "pending", FP, || NOW)
        .await
        .unwrap();
    assert!(matches!(replay, ledger::EffectAdmission::Replay(Err(error))
        if error.code == PluginHostErrorCode::Indeterminate && error.effect == PluginEffectObservation::Indeterminate));
    assert!(matches!(
        owner
            .effect_complete(
                &invocation,
                "pending",
                FP,
                &Ok(PluginHttpResponse {
                    status: 200,
                    headers: vec![],
                    body: vec![],
                })
            )
            .await,
        Err(Error::PluginHost(error))
            if error.code == PluginHostErrorCode::Indeterminate
                && error.effect == PluginEffectObservation::Indeterminate
    ));
    tx.rollback().await.unwrap();
    let tx = pg.transaction().await.unwrap();
    let owner = InvocationLedger::new(&tx).await.unwrap();
    assert!(matches!(
        owner.effect_admit(&invocation, "unused", FP, || NOW).await,
        Ok(ledger::EffectAdmission::Dispatch)
    ));
    tx.rollback().await.unwrap();
    PostgresCatalog::verify_synthetic_sqlite_workspace(&file, endpoint(&config))
        .await
        .unwrap();
    drop(pg);
    driver.abort();
    fixture.stop();
}

#[tokio::test]
#[ignore = "requires the pinned PostgreSQL 17 distribution; run via nix shell .#postgresql-test"]
async fn plugin_ledger_reconciliation_mismatch_rolls_back_catalog() {
    let (_dir, file) = archive_with(seed);
    let mut fixture = pg_fixture::PgFixture::start().await;
    let config = fixture.config();
    let err = Snapshot::read(&file).unwrap().import(endpoint(&config), async |tx| {
        tx.batch_execute("ALTER TABLE yoi_catalog.plugin_effect_receipts DISABLE TRIGGER plugin_effect_receipt_guard;
            UPDATE yoi_catalog.plugin_effect_receipts SET response_body='\\x01'::bytea WHERE effect_key='empty';")
            .await.map_err(unavailable)
    }).await.unwrap_err();
    assert!(
        matches!(err, Error::Config(message) if message.contains("comparison mismatch in plugin_effect_receipts"))
    );
    let (pg, connection) = config.connect(NoTls).await.unwrap();
    let driver = tokio::spawn(connection);
    assert!(
        pg.query_one("SELECT to_regnamespace('yoi_catalog') IS NULL", &[])
            .await
            .unwrap()
            .get::<_, bool>(0)
    );
    drop(pg);
    driver.abort();
    fixture.stop();
}
