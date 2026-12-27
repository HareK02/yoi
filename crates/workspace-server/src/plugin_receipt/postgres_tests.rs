//! Use a private Unix-socket PostgreSQL fixture. The minimal Data table stands
//! in for key ownership only; these are not runtime, lease or Data-owner tests.

use super::*;
use crate::plugin_receipt::postgres::{self, InvocationLedger};
use tokio_postgres::{Client, NoTls};

#[allow(dead_code)]
#[path = "../worker_source/runtime_request/pg_fixture.rs"]
mod pg_fixture;
use pg_fixture::PgFixture;

async fn connect(pg: &PgFixture) -> Client {
    let (client, connection) = pg.config().connect(NoTls).await.unwrap();
    tokio::spawn(async move {
        let _ = connection.await;
    });
    client
        .batch_execute("SET search_path=yoi_catalog,pg_temp")
        .await
        .unwrap();
    client
}

async fn setup() -> (PgFixture, Client, StoredPluginPlan) {
    let pg = PgFixture::start().await;
    let client = connect(&pg).await;
    client.batch_execute(
        "CREATE SCHEMA yoi_catalog; CREATE TABLE workspaces (workspace_id TEXT PRIMARY KEY);
         CREATE TABLE plugin_installations (workspace_id TEXT REFERENCES workspaces ON DELETE CASCADE,
           installation_id TEXT, PRIMARY KEY(workspace_id, installation_id));
         CREATE TABLE plugin_execution_plans (workspace_id TEXT REFERENCES workspaces ON DELETE CASCADE,
           plan_id TEXT, PRIMARY KEY(workspace_id, plan_id));
         INSERT INTO workspaces VALUES ('a'), ('b');
         INSERT INTO plugin_installations VALUES ('a', 'installation');
         INSERT INTO plugin_execution_plans VALUES ('a', 'plan');",
    ).await.unwrap();
    client.batch_execute(postgres::SCHEMA_SQL).await.unwrap();
    let plan = make_plan("plan", "config", "a", "runtime", "worker", "principal");
    (pg, client, plan)
}

async fn data_namespace(client: &Client) {
    client.batch_execute(
        "CREATE TABLE plugin_data_receipts (workspace_id TEXT, invocation_id TEXT, operation_key TEXT,
           PRIMARY KEY(workspace_id, invocation_id, operation_key),
           FOREIGN KEY(workspace_id, invocation_id) REFERENCES plugin_invocations ON DELETE CASCADE);",
    ).await.unwrap();
}

async fn saved_begin(client: &mut Client, plan: &StoredPluginPlan, now: i64) -> InvocationRecord {
    let tx = client.transaction().await.unwrap();
    let record = InvocationLedger::new(&tx)
        .await
        .unwrap()
        .begin(plan, INSTALLATION, &consumer("call"), now, RETENTION)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    record
}

async fn admit(
    client: &mut Client,
    record: &InvocationRecord,
    key: &str,
    fp: &str,
) -> Result<EffectAdmission> {
    let tx = client.transaction().await.unwrap();
    let admission = InvocationLedger::new(&tx)
        .await
        .unwrap()
        .effect_admit(record, key, fp, || NOW)
        .await?;
    tx.commit().await.unwrap();
    Ok(admission)
}

fn code<T: std::fmt::Debug>(result: Result<T>, expected: PluginHostErrorCode) {
    assert!(matches!(result.unwrap_err(), Error::PluginHost(err) if err.code == expected));
}

#[tokio::test]
#[ignore = "requires the pinned PostgreSQL 17 distribution; run via nix shell .#postgresql-test"]
async fn one_committed_begin_and_effect_across_connections() {
    let (mut pg, mut a, plan) = setup().await;
    let mut b = connect(&pg).await;
    data_namespace(&a).await;
    let (one, two) = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(
            saved_begin(&mut a, &plan, NOW),
            saved_begin(&mut b, &plan, NOW + 1)
        )
    })
    .await
    .unwrap();
    assert_eq!(one, two);
    assert_eq!(saved_begin(&mut b, &plan, NOW + 2).await, one);

    let fp = fingerprint("same");
    // Treat one committed admission as lost to instead test only the repeat's
    // durable result. No transport is constructed in this fixture.
    let (first, second) = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(
            admit(&mut a, &one, "key", &fp),
            admit(&mut b, &one, "key", &fp)
        )
    })
    .await
    .unwrap();
    let unknown = match (first.unwrap(), second.unwrap()) {
        (EffectAdmission::Dispatch, EffectAdmission::Replay(Err(error)))
        | (EffectAdmission::Replay(Err(error)), EffectAdmission::Dispatch) => error,
        other => panic!("expected one reservation: {other:?}"),
    };
    assert_eq!(unknown.code, PluginHostErrorCode::Indeterminate);
    assert_eq!(unknown.effect, PluginEffectObservation::Indeterminate);
    drop(a);
    drop(b);
    pg.restart().await;
    let mut c = connect(&pg).await;
    assert_eq!(
        admit(&mut c, &one, "key", &fp).await.unwrap(),
        EffectAdmission::Replay(Err(unknown))
    );
    code(
        admit(&mut c, &one, "key", &fingerprint("different")).await,
        PluginHostErrorCode::Conflict,
    );
}

#[tokio::test]
#[ignore = "requires the pinned PostgreSQL 17 distribution; run via nix shell .#postgresql-test"]
async fn bounded_completion_cancellation_and_irreversible_pruning() {
    let (_pg, mut client, plan) = setup().await;
    let one = saved_begin(&mut client, &plan, NOW).await;
    let fp = fingerprint("one");
    assert!(matches!(
        admit(&mut client, &one, "key", &fp).await,
        Err(Error::DbExecutorUnavailable)
    ));
    data_namespace(&client).await;
    client
        .execute(
            "INSERT INTO plugin_data_receipts VALUES ('a',$1,'data-key')",
            &[&one.invocation_id],
        )
        .await
        .unwrap();
    code(
        admit(&mut client, &one, "data-key", &fp).await,
        PluginHostErrorCode::Conflict,
    );
    assert_eq!(
        admit(&mut client, &one, "key", &fp).await.unwrap(),
        EffectAdmission::Dispatch
    );
    let tx = client.transaction().await.unwrap();
    let ledger = InvocationLedger::new(&tx).await.unwrap();
    code(
        ledger.lookup("b", &one.invocation_id).await,
        PluginHostErrorCode::NotFound,
    );
    let huge = Ok(PluginHttpResponse {
        status: 200,
        headers: vec![],
        body: vec![0; MAX_RESPONSE_BYTES + 1],
    });
    code(
        ledger.effect_complete(&one, "key", &fp, &huge).await,
        PluginHostErrorCode::QuotaExceeded,
    );
    assert!(matches!(
        ledger.effect_admit(&one, "key", &fp, || NOW).await.unwrap(),
        EffectAdmission::Replay(Err(_))
    ));
    let response = response();
    ledger
        .effect_complete(&one, "key", &fp, &response)
        .await
        .unwrap();
    ledger
        .effect_complete(&one, "key", &fp, &response)
        .await
        .unwrap();
    assert_eq!(
        ledger.effect_admit(&one, "key", &fp, || NOW).await.unwrap(),
        EffectAdmission::Replay(response.clone())
    );
    ledger.cancel(&one).await.unwrap();
    ledger.cancel(&one).await.unwrap();
    code(
        ledger.effect_admit(&one, "unused", &fp, || NOW).await,
        PluginHostErrorCode::Cancelled,
    );
    assert_eq!(ledger.prune("a", one.expires_at_ms).await.unwrap(), 1);
    assert_eq!(ledger.prune("a", one.expires_at_ms).await.unwrap(), 0);
    code(
        ledger.effect_complete(&one, "key", &fp, &response).await,
        PluginHostErrorCode::ReceiptExpired,
    );
    code(
        ledger.effect_admit(&one, "unused", &fp, || NOW).await,
        PluginHostErrorCode::ReceiptExpired,
    );
    tx.commit().await.unwrap();
    let recovered = saved_begin(&mut client, &plan, NOW).await;
    assert!(recovered.expired && recovered.cancelled);
    assert_eq!(recovered.invocation_id, one.invocation_id);
    assert_eq!(recovered.expires_at_ms, one.expires_at_ms);
    let row = client.query_one("SELECT state, fingerprint, response_body IS NULL AND response_headers IS NULL
          AND response_status IS NULL AND error_json IS NULL AS scrubbed FROM plugin_effect_receipts", &[]).await.unwrap();
    assert_eq!(row.get::<_, &str>(0), "expired");
    assert_eq!(row.get::<_, &str>(1), fp);
    assert!(row.get::<_, bool>(2));
    assert!(
        client
            .execute("DELETE FROM plugin_effect_receipts", &[])
            .await
            .is_err()
    );
    client
        .execute("DELETE FROM workspaces WHERE workspace_id='a'", &[])
        .await
        .unwrap();
    assert_eq!(
        client
            .query_one("SELECT count(*) FROM plugin_effect_receipts", &[])
            .await
            .unwrap()
            .get::<_, i64>(0),
        0
    );
}

#[tokio::test]
#[ignore = "requires the pinned PostgreSQL 17 distribution; run via nix shell .#postgresql-test"]
async fn retained_service_history_does_not_enable_live_writes() {
    let (_pg, mut client, plan) = setup().await;
    let tx = client
        .build_transaction()
        .isolation_level(tokio_postgres::IsolationLevel::RepeatableRead)
        .start()
        .await
        .unwrap();
    assert!(matches!(
        InvocationLedger::new(&tx).await,
        Err(Error::DbExecutorUnavailable)
    ));
    tx.rollback().await.unwrap();
    let consumer = PluginConsumer::Consumer {
        consumer_id: "service".into(),
        event_id: "event".into(),
        export_name: "export".into(),
    };
    let fp = fingerprint("old request");
    let tx = client.transaction().await.unwrap();
    let ledger = InvocationLedger::new(&tx).await.unwrap();
    code(
        ledger
            .begin(&plan, INSTALLATION, &consumer, NOW, RETENTION)
            .await,
        PluginHostErrorCode::Denied,
    );
    // Stand in for a validated archive; no registration or live admission is
    // implied by the existence of the old invocation/terminal response.
    tx.execute(
        "INSERT INTO plugin_invocations(workspace_id, invocation_id, plan_id, plan_fingerprint,
            installation_id, runtime_id, worker_id, execution_json, consumer_key, consumer_json,
            created_at_ms, expires_at_ms) VALUES('a','retained','plan',$1,'installation','runtime',
            'worker',$2,$3,$4,1000,1500)",
        &[
            &plan.fingerprint,
            &encode(plan.plan.execution()).unwrap(),
            &consumer_key(&consumer).unwrap(),
            &encode(&consumer).unwrap(),
        ],
    )
    .await
    .unwrap();
    tx.execute(
        "INSERT INTO plugin_effect_receipts(workspace_id, invocation_id, effect_key, fingerprint,
            admitted_at_ms, state, response_status, response_headers, response_body)
         VALUES('a','retained','key',$1,1001,'completed',200,'[]',decode('00ff','hex'))",
        &[&fp],
    )
    .await
    .unwrap();
    let record = ledger.lookup("a", "retained").await.unwrap();
    assert_eq!(record.consumer, consumer);
    assert_eq!(record.expires_at_ms, NOW + RETENTION);
    code(
        ledger.effect_admit(&record, "key", &fp, || NOW + 1).await,
        PluginHostErrorCode::Denied,
    );
    code(ledger.cancel(&record).await, PluginHostErrorCode::Denied);
    tx.commit().await.unwrap();
}
