//! Synthetic SQLite ingestion through the aggregate owner, including v23 ledger facts.
use super::*;
use crate::plugin_receipt::{self as ledger, EffectAdmission};
use server_api::{PluginConsumer, PluginServiceLease};

fn seed_service(db: &Connection) {
    let plan = ledger::tests::make_plan(
        "plan",
        "config",
        "workspace",
        "runtime",
        "worker",
        "principal",
    );
    db.execute("INSERT INTO plugin_installations VALUES ('workspace','installation','alias','package','operation',1)", []).unwrap();
    db.execute("INSERT INTO plugin_execution_plans VALUES ('workspace','plan','fixture','operation',?1,?2,'released')",
        rusqlite::params![plan.fingerprint, plan.plan.canonical_json().unwrap()]).unwrap();
    let tx = db.unchecked_transaction().unwrap();
    let event_id = "a".repeat(32);
    let mut invocation = ledger::begin(
        &tx,
        &plan,
        "installation",
        &PluginConsumer::Consumer {
            consumer_id: "retained".into(),
            event_id: event_id.clone(),
            export_name: "svc".into(),
        },
        100,
        240,
    )
    .unwrap();
    tx.execute("INSERT INTO plugin_service_consumers
        (workspace_id,consumer_id,runtime_id,worker_id,installation_id,plan_id,service_name,
         subscriptions_json,cursor,drain_through,lease_token,lease_until_ms,pause_reason,current_sequence,
         current_event_id,invocation_id,attempt,next_attempt_ms,last_outcome_json)
        VALUES ('workspace','retained','runtime','worker','installation','plan','svc','[ \"changed\" ]',120,130,
           'current',9223372036854775807,NULL,125,?1,?2,2,140,'{\"version\":99}')",
        rusqlite::params![event_id, invocation.invocation_id]).unwrap();
    invocation.service_lease = Some(PluginServiceLease {
        consumer_id: "retained".into(),
        lease_token: "current".into(),
    });
    assert_eq!(
        ledger::effect_admit(
            &tx,
            &invocation,
            "pending",
            &format!("sha256:{}", "d".repeat(64)),
            110
        )
        .unwrap(),
        EffectAdmission::Dispatch
    );
    tx.execute("UPDATE plugin_service_consumers SET pause_reason='indeterminate' WHERE consumer_id='retained'", []).unwrap();
    tx.execute_batch("INSERT INTO plugin_service_retention VALUES ('workspace', 118);
        INSERT INTO plugin_service_released_proofs (rowid,workspace_id,consumer_id,lease_token,released_at_ms)
          VALUES (3,'workspace','retained','prior-z',99), (7,'workspace','retained','prior-a',10);
        INSERT INTO plugin_service_recovery_audit VALUES
          ('workspace','old-audit','retained','original-fingerprint','actor','reason','{\"kind\":\"resume\"}',77);").unwrap();
    tx.commit().unwrap();
}

#[tokio::test]
#[ignore = "requires the pinned PostgreSQL 17 distribution; run via nix shell .#postgresql-test"]
async fn service_aggregate_preserves_archive_facts_without_minting_attempts() {
    let (_temp, archive) = archive_with(seed_service);
    let original = std::fs::read(&archive).unwrap();
    let mut cluster = pg_fixture::PgFixture::start().await;
    let config = cluster.config();
    PostgresCatalog::import_synthetic_sqlite_workspace(&archive, endpoint(&config))
        .await
        .unwrap();
    PostgresCatalog::verify_synthetic_sqlite_workspace(&archive, endpoint(&config))
        .await
        .unwrap();
    assert_eq!(std::fs::read(&archive).unwrap(), original);
    let (db, conn) = config.connect(NoTls).await.unwrap();
    let driver = tokio::spawn(conn);
    let row = db.query_one("SELECT
        (SELECT array_agg(lease_token ORDER BY release_sequence) FROM yoi_catalog.plugin_service_released_proofs),
        (SELECT last_value FROM yoi_catalog.plugin_service_released_proofs_release_sequence_seq),
        (SELECT last_value FROM yoi_catalog.typed_ticket_service_outbox_sequence_seq),
        (SELECT count(*) FROM yoi_catalog.plugin_service_delivery_attempts),
        c.lease_token,c.pause_reason,c.last_outcome_json,r.state,r.native_admission
        FROM yoi_catalog.plugin_service_consumers c
        JOIN yoi_catalog.plugin_effect_receipts r USING (workspace_id, invocation_id)
        WHERE c.consumer_id='retained' AND r.effect_key='pending'", &[]).await.unwrap();
    assert_eq!(row.get::<_, Vec<String>>(0), ["prior-z", "prior-a"]);
    assert_eq!(row.get::<_, i64>(1), 8);
    assert_eq!(row.get::<_, i64>(2), 131);
    assert_eq!(row.get::<_, i64>(3), 0);
    assert_eq!(row.get::<_, &str>(4), "current");
    assert_eq!(row.get::<_, &str>(5), "indeterminate");
    assert_eq!(row.get::<_, &str>(6), "{\"version\":99}");
    assert_eq!(row.get::<_, &str>(7), "pending");
    assert!(!row.get::<_, bool>(8));
    drop(db);
    driver.abort();
    cluster.stop();
}
