//! Real PG store tests, using the same transaction and outbox writer as HTTP.
//! Requires the pinned local PostgreSQL fixture; no running Server is needed.

use std::time::Duration;

use server_api::ActorAuthMethod;
use tokio::time::timeout;
use tokio_postgres::{Client, Config, config::Host};

use super::*;
use crate::worker_source::runtime_request::{
    postgres::{
        PgSession,
        catalog::{CatalogEndpoint, OpenCatalog},
    },
    postgres_tests::{pg_fixture::PgFixture, wait_for_blocker},
};

const A: &str = "ticket-a";
const B: &str = "ticket-b";
const LIMIT: Duration = Duration::from_secs(5);
const AT: &str = "2026-01-01T00:00:00Z";

async fn catalog(config: &Config) -> PostgresCatalog {
    let [Host::Unix(socket_dir)] = config.get_hosts() else {
        panic!("expected a private socket")
    };
    PostgresCatalog::open(
        CatalogEndpoint {
            socket_dir,
            port: config.get_ports()[0],
            database: config.get_dbname().unwrap(),
            user: config.get_user().unwrap(),
            catalog_id: Uuid::from_u128(659),
        },
        OpenCatalog::InitializeEmpty,
    )
    .await
    .unwrap()
}

async fn connect(config: &Config) -> PgSession {
    let db = PgSession::connect(config).await.unwrap();
    db.client
        .batch_execute("SET search_path = yoi_catalog,pg_temp")
        .await
        .unwrap();
    db
}

async fn seed(db: &Client) -> RequestActor {
    db.batch_execute(
        "INSERT INTO accounts VALUES('owner','user','fixture-owner','Owner','1','1');
         INSERT INTO users VALUES('owner-user','owner','fixture-owner','Owner','1','1');
         INSERT INTO workspaces VALUES
           ('ticket-a','Ticket A','active','1','1','owner'),
           ('ticket-b','Ticket B','active','1','1','owner');
         INSERT INTO workspace_resource_key_counters VALUES
           ('ticket-a','ticket',1),('ticket-b','ticket',1);",
    )
    .await
    .unwrap();
    RequestActor {
        user_id: "owner-user".into(),
        account_id: "owner".into(),
        handle: "fixture-owner".into(),
        display_name: "Owner".into(),
        auth_method: ActorAuthMethod::ApiToken,
    }
}

fn new_closed() -> NewTicket {
    let mut input = NewTicket::new("Fixture");
    input.author = Some("workspace-user:[\"owner\",\"owner-user\"]".into());
    input.workflow_state = Some(ticket::TicketState::Closed);
    input
}

#[tokio::test]
#[ignore = "requires the pinned PostgreSQL 17 distribution; run via nix shell .#postgresql-test"]
async fn late_outbox_failure_rolls_back_ticket_number_post_and_closed_history() {
    let mut pg = PgFixture::start().await;
    let config = pg.config();
    let catalog = catalog(&config).await;
    let db = connect(&config).await;
    let actor = seed(&db.client).await;
    db.client.batch_execute(
        "ALTER TABLE typed_ticket_service_outbox ADD CONSTRAINT fixture_reject_source CHECK (FALSE)",
    ).await.unwrap();
    assert!(matches!(
        catalog.create_ticket(A, &actor, new_closed()).await,
        Err(Error::DbExecutorUnavailable)
    ));
    for table in [
        "typed_tickets",
        "workspace_resource_keys",
        "typed_ticket_events",
        "typed_ticket_event_attributes",
        "typed_ticket_case_metadata",
        "typed_ticket_case_history",
        "typed_ticket_service_outbox",
    ] {
        let row = db
            .client
            .query_one(&format!("SELECT count(*) FROM {table}"), &[])
            .await
            .unwrap();
        assert_eq!(row.get::<_, i64>(0), 0, "partial publication to {table}");
    }
    db.client
        .batch_execute(
            "ALTER TABLE typed_ticket_service_outbox DROP CONSTRAINT fixture_reject_source",
        )
        .await
        .unwrap();
    let (first, second) = tokio::join!(
        catalog.create_ticket(A, &actor, new_closed()),
        catalog.create_ticket(A, &actor, new_closed()),
    );
    let first = first.unwrap();
    let second = second.unwrap();
    assert_ne!(first.id, second.id);
    let rows = db.client.query(
        "SELECT k.resource_key,o.ticket_id,o.domain_event_ref,o.content_digest,e.at,h.request_fingerprint
         FROM typed_ticket_service_outbox o JOIN workspace_resource_keys k
           ON (k.workspace_id,k.resource_kind,k.resource_id)=(o.workspace_id,'ticket',o.ticket_id)
         JOIN typed_ticket_events e ON (e.workspace_id,e.ticket_id)=(o.workspace_id,o.ticket_id)
         JOIN typed_ticket_case_history h ON (h.workspace_id,h.ticket_id)=(o.workspace_id,o.ticket_id)
         WHERE o.workspace_id=$1 AND e.event_index=-1 ORDER BY o.sequence",
        &[&A],
    ).await.unwrap();
    assert_eq!(rows.len(), 2);
    for (row, key) in rows.iter().zip(["T-1", "T-2"]) {
        let id: &str = row.get(1);
        let at: &str = row.get(4);
        let expected = TicketCreation::prepare_validated(new_closed(), id.into(), at.into(), None);
        assert_eq!(row.get::<_, &str>(0), key);
        assert_eq!(row.get::<_, &str>(2), format!("{id}:-1"));
        assert_eq!(
            row.get::<_, &str>(3),
            ticket_content_digest(&expected.ticket)
        );
        assert_eq!(row.get::<_, &str>(5), INITIAL_CLOSED_FINGERPRINT);
    }
    pg.stop();
}

#[tokio::test]
#[ignore = "requires the pinned PostgreSQL 17 distribution; run via nix shell .#postgresql-test"]
async fn outbox_never_skips_a_late_commit_and_does_not_lock_another_workspace() {
    let mut pg = PgFixture::start().await;
    let config = pg.config();
    let catalog = catalog(&config).await;
    let observer = connect(&config).await;
    let actor = seed(&observer.client).await;
    let mut first = connect(&config).await;
    let mut second = connect(&config).await;
    let pid = async |c: &Client| {
        c.query_one("SELECT pg_backend_pid()", &[])
            .await
            .unwrap()
            .get::<_, i32>(0)
    };
    let first_pid = pid(&first.client).await;
    let second_pid = pid(&second.client).await;
    let held = first.client.transaction().await.unwrap();
    let digest = "a".repeat(64);
    // A separate producer is already holding the outbox boundary, without the
    // create counter lock. A test relying on only two creates would miss a bad
    // outbox implementation hidden by the counter lock.
    record_changed(&held, A, "older", AT, "older:1", &digest)
        .await
        .unwrap();
    let writer = tokio::spawn(async move {
        let tx = second.client.transaction().await.unwrap();
        record_changed(&tx, A, "newer", AT, "newer:1", &digest)
            .await
            .unwrap();
        tx.commit().await.unwrap();
    });
    wait_for_blocker(&observer.client, second_pid, first_pid, false).await;
    let independent = timeout(LIMIT, catalog.create_ticket(B, &actor, new_closed()))
        .await
        .expect("another Workspace must not await this outbox writer")
        .unwrap();
    assert_eq!(independent.resource_key.as_deref(), Some("T-1"));
    let read_after = async |cursor: i64| {
        observer
            .client
            .query(
                "SELECT sequence,ticket_id FROM typed_ticket_service_outbox
             WHERE workspace_id=$1 AND sequence>$2 ORDER BY sequence LIMIT 1",
                &[&A, &cursor],
            )
            .await
            .unwrap()
    };
    assert!(read_after(0).await.is_empty());
    held.commit().await.unwrap();
    timeout(LIMIT, writer).await.unwrap().unwrap();
    let page = read_after(0).await;
    assert_eq!(page[0].get::<_, &str>(1), "older");
    let page = read_after(page[0].get(0)).await;
    assert_eq!(page[0].get::<_, &str>(1), "newer");
    assert!(read_after(page[0].get(0)).await.is_empty());
    pg.stop();
}
