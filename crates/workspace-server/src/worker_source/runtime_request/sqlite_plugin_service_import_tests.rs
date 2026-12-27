use super::*;
use crate::{
    plugin_service::recovery_fingerprint,
    worker_source::runtime_request::postgres_tests::pg_fixture::PgFixture,
};
use server_api::{PluginServicePauseReason, PluginServiceRecoveryAction};
use tokio_postgres::NoTls;

const PAUSE: PluginServicePauseReason = PluginServicePauseReason::QueueFull;
const ACTION: PluginServiceRecoveryAction = PluginServiceRecoveryAction::Resume;
const ACTOR: &str = r#"["owner","user"]"#;
const REASON: &str = "retry the saved decision";

fn source() -> Connection {
    let db = Connection::open_in_memory().unwrap();
    db.execute_batch(
        "PRAGMA foreign_keys=ON;
         CREATE TABLE workspaces(workspace_id TEXT PRIMARY KEY);
         CREATE TABLE plugin_installations(workspace_id TEXT, installation_id TEXT, PRIMARY KEY (workspace_id,installation_id));
         CREATE TABLE plugin_execution_plans(workspace_id TEXT,plan_id TEXT,PRIMARY KEY (workspace_id,plan_id));
         INSERT INTO workspaces VALUES ('w');
         INSERT INTO plugin_installations VALUES ('w','installation');
         INSERT INTO plugin_execution_plans VALUES ('w','plan');",
    ).unwrap();
    db.execute_batch(include_str!("../../plugin_service_schema.sql"))
        .unwrap();
    db.execute_batch("ALTER TABLE plugin_service_consumers ADD COLUMN last_outcome_json TEXT;")
        .unwrap();
    db
}

fn seed(db: &Connection) -> String {
    db.execute_batch(r#"
        INSERT INTO plugin_service_consumers (workspace_id,consumer_id,runtime_id,worker_id,
            installation_id,plan_id,service_name,subscriptions_json,cursor,drain_through,lease_token,
            lease_until_ms,pause_reason,current_sequence,current_event_id,invocation_id,attempt,
            next_attempt_ms,last_ack_event_id,last_outcome_json)
          VALUES ('w','consumer','runtime','worker','installation','plan','service','[ "deleted", "changed" ]',
            24,25,'active-token',9223372036854775807,'authorization',30,'retained-event',
            'opaque-invocation',3,123,'ack-event','{ "version" : 300, "unknown" : "opaque" }');
        INSERT INTO plugin_service_retention VALUES ('w',20);
        INSERT INTO plugin_service_released_proofs (_rowid_,workspace_id,consumer_id,lease_token,released_at_ms)
          VALUES (3,'w','consumer','z-older',100),(13,'w','consumer','a-later',20);
    "#).unwrap();
    // A saved recovery's original pause is not the consumer's present pause.
    let fingerprint = recovery_fingerprint("consumer", PAUSE, &ACTION, ACTOR, REASON).unwrap();
    db.execute(
        "INSERT INTO plugin_service_recovery_audit VALUES ('w','recover-key','consumer',?1,?2,?3,?4,42)",
        rusqlite::params![&fingerprint, ACTOR, REASON, r#"{ "kind" : "resume" }"#],
    ).unwrap();
    fingerprint
}

#[test]
fn sealed_positions_do_not_get_reused_when_outbox_is_empty() {
    let db = source();
    let empty = ServiceState::read(&db).unwrap();
    assert_eq!(empty.outbox_next(None).unwrap(), 1);
    assert_eq!(empty.outbox_next(Some(39)).unwrap(), 40);
    seed(&db);
    let state = ServiceState::read(&db).unwrap();
    assert_eq!(state.outbox_next(Some(28)).unwrap(), 31);
    assert_eq!(state.outbox_next(Some(50)).unwrap(), 51);
    assert_eq!(state.allocator().1, 14);

    // Test each independent bound with the other frontiers lower.
    for (update, next) in [
        ("UPDATE plugin_service_consumers SET drain_through=34", 35),
        ("UPDATE plugin_service_consumers SET cursor=37", 38),
        ("UPDATE plugin_service_retention SET removed_through=40", 41),
    ] {
        db.execute_batch(update).unwrap();
        assert_eq!(
            ServiceState::read(&db)
                .unwrap()
                .outbox_next(Some(28))
                .unwrap(),
            next
        );
    }
    db.execute_batch("UPDATE plugin_service_retention SET removed_through=9223372036854775807")
        .unwrap();
    assert!(
        ServiceState::read(&db)
            .unwrap()
            .outbox_next(Some(28))
            .is_err()
    );
}

#[test]
fn unsupported_or_contradictory_proof_state_is_not_rewritten() {
    let db = source();
    seed(&db);
    for update in [
        "UPDATE plugin_service_consumers SET lease_token='a-later'",
        "INSERT INTO plugin_service_released_proofs (_rowid_,workspace_id,consumer_id,lease_token,released_at_ms)
           VALUES (9223372036854775807,'w','consumer','exhausted',1)",
    ] {
        db.execute_batch("BEGIN").unwrap();
        db.execute_batch(update).unwrap();
        assert!(ServiceState::read(&db).is_err());
        db.execute_batch("ROLLBACK").unwrap();
    }
    assert!(ServiceState::read(&db).is_ok());
}

#[tokio::test]
#[ignore = "requires the pinned PostgreSQL 17 distribution; run via nix shell .#postgresql-test"]
async fn imported_rows_and_order_reconcile_and_replay_without_new_invocation_authority() {
    let db = source();
    let fp = seed(&db);
    let state = ServiceState::read(&db).unwrap();
    let pg = PgFixture::start().await;
    let (mut client, conn) = pg.config().connect(NoTls).await.unwrap();
    let driver = tokio::spawn(conn);
    client
        .batch_execute("CREATE SCHEMA yoi_catalog; SET search_path = yoi_catalog, pg_catalog;")
        .await
        .unwrap();
    let tx = client.transaction().await.unwrap();
    tx.batch_execute(include_str!("postgres_authority_schema.sql"))
        .await
        .unwrap();
    tx.batch_execute(include_str!("postgres_proof_schema.sql"))
        .await
        .unwrap();
    tx.batch_execute(
        "CREATE TABLE legacy_workspace_runtime_bindings (workspace_id TEXT,runtime_id TEXT,reauthorized BOOLEAN);
         CREATE TABLE plugin_installations(workspace_id TEXT,installation_id TEXT,PRIMARY KEY (workspace_id,installation_id));
         CREATE TABLE plugin_execution_plans(workspace_id TEXT,plan_id TEXT,PRIMARY KEY (workspace_id,plan_id));
         INSERT INTO accounts VALUES ('owner','user','owner','Owner','1','1');
         INSERT INTO workspaces VALUES ('w','Fixture','active','1','1','owner');
         INSERT INTO plugin_installations VALUES ('w','installation');
         INSERT INTO plugin_execution_plans VALUES ('w','plan');
         INSERT INTO workspace_runtime_bindings (workspace_id,runtime_id,display_name,base_url,public_key,
             public_key_fingerprint,binding_id,authentication_mode,created_at,updated_at)
           VALUES ('w','runtime','Fixture','http://example.invalid','key','fingerprint','binding','workspace_identity','1','1');",
    ).await.unwrap();
    let (_, outbox) = include_str!("postgres_catalog_v3.sql")
        .split_once("CREATE TABLE typed_ticket_service_outbox (")
        .unwrap();
    let (outbox, _) = outbox.split_once("\n);\n").unwrap();
    tx.batch_execute(&format!(
        "CREATE TABLE typed_ticket_service_outbox ({outbox}\n);"
    ))
    .await
    .unwrap();
    tx.batch_execute(include_str!("postgres_plugin_service.sql"))
        .await
        .unwrap();
    tx.batch_execute(crate::plugin_receipt::postgres::SCHEMA_SQL)
        .await
        .unwrap();
    tx.batch_execute(include_str!("postgres_plugin_service_delivery.sql"))
        .await
        .unwrap();
    state.insert(&tx).await.unwrap();
    let (release_seq, release_next, _) = state.allocator();
    let outbox_next = state.outbox_next(Some(28)).unwrap();
    tx.batch_execute(&format!(
        "ALTER SEQUENCE {release_seq} RESTART WITH {release_next};
         ALTER SEQUENCE typed_ticket_service_outbox_sequence_seq RESTART WITH {outbox_next};"
    ))
    .await
    .unwrap();
    state.reconcile(&tx).await.unwrap();
    tx.commit().await.unwrap();

    let (mut reader, conn) = pg.config().connect(NoTls).await.unwrap();
    let read_driver = tokio::spawn(conn);
    reader
        .batch_execute("SET search_path = yoi_catalog, pg_catalog;")
        .await
        .unwrap();
    let mut tx = reader.transaction().await.unwrap();
    state.reconcile(&tx).await.unwrap();
    let last: String = tx.query_one(
        "SELECT lease_token FROM plugin_service_released_proofs ORDER BY release_sequence DESC LIMIT 1", &[],
    ).await.unwrap().get(0);
    assert_eq!(last, "a-later");
    let cursor: i64 = tx
        .query_one(
            "SELECT (plugin_service_fence('w','consumer','active-token')).cursor",
            &[],
        )
        .await
        .unwrap()
        .get(0);
    assert_eq!(cursor, 24);
    tx.query_one(
        "SELECT plugin_service_recover('w','consumer','queue_full','{\"kind\":\"resume\"}',
            'recover-key',$1,$2,$3)",
        &[&fp, &ACTOR, &REASON],
    )
    .await
    .unwrap();
    state.reconcile(&tx).await.unwrap();

    let divergent = recovery_fingerprint("consumer", PAUSE, &ACTION, ACTOR, "changed").unwrap();
    let conflict = tx.transaction().await.unwrap();
    let err = conflict
        .query_one(
            "SELECT plugin_service_recover('w','consumer','queue_full','{\"kind\":\"resume\"}',
            'recover-key',$1,$2,'changed')",
            &[&divergent, &ACTOR],
        )
        .await
        .unwrap_err();
    assert_eq!(err.code().map(|code| code.code()), Some("YS409"));
    conflict.rollback().await.unwrap();
    state.reconcile(&tx).await.unwrap();

    // The ordinary release allocator must follow imported rowids, not clocks.
    tx.query_one(
        "SELECT plugin_service_release('w','consumer','active-token','runtime','worker','binding')",
        &[],
    )
    .await
    .unwrap();
    let order: i64 = tx.query_one(
        "SELECT release_sequence FROM plugin_service_released_proofs WHERE lease_token='active-token'", &[],
    ).await.unwrap().get(0);
    assert_eq!(order, 14);
    assert!(state.reconcile(&tx).await.is_err());
    let sequence: i64 = tx.query_one(
        "INSERT INTO typed_ticket_service_outbox (event_id,workspace_id,ticket_id,event_type,occurred_at,
            domain_event_ref,content_digest,correlation_id,causation_id)
         VALUES (repeat('a',32),'w','ticket','changed','2026-01-01T00:00:00Z','ticket:0',repeat('d',64),'corr','cause')
         RETURNING sequence", &[],
    ).await.unwrap().get(0);
    assert_eq!(sequence, 31);
    let err = tx
        .query_one(
            "SELECT plugin_service_recover('w','consumer','authorization','{\"kind\":\"resume\"}',
            'fresh',$1,$2,$3)",
            &[&fp, &ACTOR, &REASON],
        )
        .await
        .unwrap_err();
    assert_eq!(err.code().map(|code| code.code()), Some("YS503"));
    tx.rollback().await.unwrap();
    read_driver.abort();
    driver.abort();
}
