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
    open_catalog(config, OpenCatalog::InitializeEmpty).await
}

async fn open_catalog(config: &Config, mode: OpenCatalog) -> PostgresCatalog {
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
        mode,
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

#[tokio::test]
#[ignore = "requires the pinned PostgreSQL 17 distribution; run via nix shell .#postgresql-test"]
async fn ticket_core_reopens_with_current_workspace_scope_and_persisted_initial_post() {
    let mut pg = PgFixture::start().await;
    let config = pg.config();
    let catalog = catalog(&config).await;
    let db = connect(&config).await;
    let former_owner = seed(&db.client).await;
    db.client
        .batch_execute(
            "INSERT INTO accounts VALUES
           ('successor','user','fixture-successor','Successor','1','1'),
           ('reader','user','fixture-reader','Reader','1','1');
         INSERT INTO users VALUES
           ('successor-user','successor','fixture-successor','Successor','1','1'),
           ('reader-user','reader','fixture-reader','Reader','1','1');
         INSERT INTO workspace_members (workspace_id,account_id,membership_key)
           VALUES ('ticket-a','reader','reader-grant');
         INSERT INTO repositories (workspace_id,repository_id,repository_key,kind,provider,uri,
             created_at,updated_at,source_kind,source_uri,source_fingerprint)
         VALUES ('ticket-a','repo-a','fixture','git','git','https://example.test/ticket.git',
             '1','1','remote_url','https://example.test/ticket.git','fixture');",
        )
        .await
        .unwrap();
    let reader = RequestActor {
        user_id: "reader-user".into(),
        account_id: "reader".into(),
        handle: "fixture-reader".into(),
        display_name: "Reader".into(),
        auth_method: ActorAuthMethod::ApiToken,
    };
    let mut first = new_closed();
    first.body = ticket::MarkdownText::new("A: persisted initial post");
    first.targets = vec![TicketTarget {
        repository_key: "fixture".into(),
        ref_selector: None,
        access: ticket::TicketTargetAccess::ReadWrite,
    }];
    let targets = first.targets.clone();
    let a = catalog
        .create_ticket(A, &former_owner, first)
        .await
        .unwrap();
    let mut second = new_closed();
    second.body = ticket::MarkdownText::new("B: different initial post");
    let b = catalog
        .create_ticket(B, &former_owner, second)
        .await
        .unwrap();
    assert_eq!(a.resource_key.as_deref(), Some("T-1"));
    assert_eq!(b.resource_key.as_deref(), Some("T-1"));
    drop(catalog);

    // A synthetic ownership change while the catalog is stopped. The original
    // author no longer has access to A; the reader retained their membership.
    db.client
        .execute(
            "UPDATE workspaces SET owner_account_id='successor' WHERE workspace_id=$1",
            &[&A],
        )
        .await
        .unwrap();
    let reopened = open_catalog(&config, OpenCatalog::Existing).await;
    let visible = reopened.read_ticket_core(A, &reader, "T-1").await.unwrap();
    assert_eq!(visible.id, a.id);
    assert_eq!(visible.state, ticket::TicketState::Closed);
    assert_eq!(visible.targets, targets);
    assert_eq!(visible.initial_post.body, "A: persisted initial post");
    assert_eq!(visible.initial_post.event_ref, format!("{}:-1", a.id));
    assert_eq!(
        visible.initial_post.attributes["source_account_id"],
        "owner"
    );
    assert_eq!(visible.case_history.len(), 1);
    assert_eq!(
        visible.closure_operation_key.as_deref(),
        Some(visible.case_history[0].operation_key.as_str())
    );
    assert!(visible.events.is_empty());
    assert!(matches!(
        reopened.read_ticket_core(A, &former_owner, "T-1").await,
        Err(Error::WorkspacePermissionDenied(_))
    ));
    assert!(matches!(
        reopened.read_ticket_core(B, &reader, "T-1").await,
        Err(Error::WorkspacePermissionDenied(_))
    ));
    let other = reopened
        .read_ticket_core(B, &former_owner, "T-1")
        .await
        .unwrap();
    assert_eq!(other.id, b.id);
    assert_eq!(other.initial_post.body, "B: different initial post");
    assert!(matches!(
        reopened.read_ticket_core(A, &reader, "T-2").await,
        Err(Error::Ticket(TicketError::NotFound(_)))
    ));

    // A Repository with the same key in B must not repair a broken A target.
    db.client
        .batch_execute(
            "UPDATE repositories SET workspace_id='ticket-b' WHERE repository_id='repo-a'",
        )
        .await
        .unwrap();
    assert!(matches!(
        reopened.read_ticket_core(A, &reader, "T-1").await,
        Err(Error::UnknownRepository(key)) if key == "fixture"
    ));
    db.client
        .batch_execute(
            "UPDATE repositories SET workspace_id='ticket-a' WHERE repository_id='repo-a'",
        )
        .await
        .unwrap();

    // Observe revocation while this catalog is live. The membership writer
    // owns the same Workspace row lock as the real PG membership mutations.
    let mut gate = connect(&config).await;
    let blocker: i32 = gate
        .client
        .query_one("SELECT pg_backend_pid()", &[])
        .await
        .unwrap()
        .get(0);
    let waiter = reopened.authority().backend_pid().await.unwrap();
    let change = gate.client.transaction().await.unwrap();
    change
        .query_one(
            "SELECT 1 FROM workspaces WHERE workspace_id=$1 FOR NO KEY UPDATE",
            &[&A],
        )
        .await
        .unwrap();
    change
        .execute(
            "DELETE FROM workspace_members WHERE workspace_id=$1 AND account_id='reader'",
            &[&A],
        )
        .await
        .unwrap();
    let mut pending = Box::pin(reopened.read_ticket_core(A, &reader, "T-1"));
    tokio::select! {
        _ = &mut pending => panic!("Ticket read bypassed the Workspace lock"),
        () = wait_for_blocker(&db.client, waiter, blocker, false) => {},
    }
    change.commit().await.unwrap();
    assert!(matches!(
        pending.await,
        Err(Error::WorkspacePermissionDenied(_))
    ));
    db.client.execute(
        "INSERT INTO workspace_members (workspace_id,account_id,membership_key) VALUES ($1,'reader','restored-grant')",
        &[&A],
    ).await.unwrap();

    // A broken dependency is not an empty list or an absent Ticket.
    db.client
        .batch_execute("ALTER TABLE typed_ticket_targets RENAME TO broken_targets")
        .await
        .unwrap();
    assert!(matches!(
        reopened.read_ticket_core(A, &reader, "T-1").await,
        Err(Error::DbExecutorUnavailable)
    ));
    assert!(matches!(
        reopened.read_ticket_core(A, &former_owner, "T-1").await,
        Err(Error::WorkspacePermissionDenied(_))
    ));
    pg.stop();
}

#[tokio::test]
#[ignore = "requires the pinned PostgreSQL 17 distribution; run via nix shell .#postgresql-test"]
async fn ticket_graph_reopens_from_forward_relations_parent_observation_and_active_tags() {
    let mut pg = PgFixture::start().await;
    let config = pg.config();
    let catalog = catalog(&config).await;
    let db = connect(&config).await;
    let actor = seed(&db.client).await;
    let subject = catalog
        .create_ticket(A, &actor, NewTicket::new("Subject"))
        .await
        .unwrap();
    let blocker = catalog
        .create_ticket(A, &actor, NewTicket::new("Blocker"))
        .await
        .unwrap();
    let parent = catalog
        .create_ticket(A, &actor, new_closed())
        .await
        .unwrap();
    let other = catalog
        .create_ticket(B, &actor, NewTicket::new("Unrelated Workspace"))
        .await
        .unwrap();
    let empty = catalog
        .read_ticket_core(A, &actor, &subject.id)
        .await
        .unwrap();
    assert_eq!(
        empty.parent_link.observation,
        ticket::TicketParentObservation::default()
    );
    assert!(empty.parent_link.parent.is_none());
    assert!(empty.tags.is_empty());
    assert!(empty.relations().outgoing.is_empty());
    assert!(empty.initial_post.references.is_empty());
    assert!(empty.artifacts.is_empty());

    // Populate the canonical source rows, not a browser detail receipt. Public
    // writes for these features remain outside the create/read slice.
    db.client
        .execute(
            "INSERT INTO typed_ticket_relations VALUES
            ($1,$2,'depends_on',$3,'Open prerequisite','fixture',$5),
            ($1,$4,'related',$2,'Parent relation','fixture',$5)",
            &[&A, &subject.id, &blocker.id, &parent.id, &AT],
        )
        .await
        .unwrap();
    db.client
        .execute(
            "INSERT INTO typed_ticket_parent_links VALUES ($1,$2,$3,'parent-set')",
            &[&A, &subject.id, &parent.id],
        )
        .await
        .unwrap();
    db.client
        .batch_execute(
            "INSERT INTO workspace_tags VALUES
            ('ticket-a','tag-1','Visible tag','visible tag','tag-rename',FALSE),
            ('ticket-a','tag-2','Deleted tag','deleted tag','tag-delete',TRUE),
            ('ticket-b','tag-1','Other workspace tag','other workspace tag','tag-create-b',FALSE)",
        )
        .await
        .unwrap();
    db.client
        .execute(
            "INSERT INTO typed_ticket_tags VALUES ($1,$2,'tag-1'),($1,$2,'tag-2'),($3,$4,'tag-1')",
            &[&A, &subject.id, &B, &other.id],
        )
        .await
        .unwrap();
    db.client
        .execute(
            "INSERT INTO typed_ticket_event_references VALUES ($1,$2,-1,0,'ticket',$3)",
            &[&A, &subject.id, &blocker.id],
        )
        .await
        .unwrap();
    db.client
        .execute(
            "INSERT INTO typed_ticket_artifacts VALUES ($1,$2,'fixture.txt',decode('61','hex'))",
            &[&A, &subject.id],
        )
        .await
        .unwrap();
    drop(catalog);

    let reopened = open_catalog(&config, OpenCatalog::Existing).await;
    let detail = reopened.read_ticket_core(A, &actor, "T-1").await.unwrap();
    assert_eq!(detail.id, subject.id);
    assert_eq!(detail.tags.len(), 1);
    assert_eq!(detail.tags[0].name, "Visible tag");
    assert_eq!(detail.tags[0].last_operation_key, "tag-rename");
    assert_eq!(detail.artifacts, ["fixture.txt"]);
    assert_eq!(detail.initial_post.references[0].target, blocker.id);
    assert_eq!(
        detail.parent_link.observation.last_operation_key.as_deref(),
        Some("parent-set")
    );
    let parent_detail = detail.parent_link.parent.unwrap();
    assert_eq!(parent_detail.id, parent.id);
    assert_eq!(parent_detail.resource_key, "T-3");
    assert_eq!(parent_detail.state, ticket::TicketState::Closed);
    let shared_parent = reopened.read_ticket_core(A, &actor, "T-3").await.unwrap();
    let ticket::TicketCaseAction::Close { reason } = &shared_parent.case_history[0].action else {
        panic!("closed parent must have the retained judgment");
    };
    assert_eq!(parent_detail.closure_reason.as_ref(), Some(reason));
    let edges = reopened
        .read_ticket_core(A, &actor, "T-1")
        .await
        .unwrap()
        .relations();
    assert_eq!(edges.outgoing.len(), 1);
    assert_eq!(
        edges.outgoing[0].target_resource_key.as_deref(),
        Some("T-2")
    );
    assert_eq!(edges.incoming.len(), 1);
    assert_eq!(
        edges.incoming[0].source_resource_key.as_deref(),
        Some("T-3")
    );
    assert_eq!(edges.blockers.len(), 1);
    assert_eq!(edges.blockers[0].blocking_ticket, blocker.id);
    assert_eq!(edges.blockers[0].blocking_state, "open");
    let other_detail = reopened.read_ticket_core(B, &actor, "T-1").await.unwrap();
    assert_eq!(other_detail.id, other.id);
    assert_eq!(other_detail.tags[0].name, "Other workspace tag");
    assert!(other_detail.relations().blockers.is_empty());
    assert!(other_detail.parent_link.parent.is_none());

    db.client.execute(
        "UPDATE typed_ticket_parent_links SET parent_ticket_id=NULL,last_operation_key='parent-unlink'
         WHERE workspace_id=$1 AND ticket_id=$2", &[&A,&subject.id],
    ).await.unwrap();
    let unlinked = reopened.read_ticket_core(A, &actor, "T-1").await.unwrap();
    assert!(unlinked.parent_link.parent.is_none());
    assert_eq!(
        unlinked
            .parent_link
            .observation
            .last_operation_key
            .as_deref(),
        Some("parent-unlink")
    );

    db.client
        .batch_execute("ALTER TABLE typed_ticket_relations RENAME TO fixture_unavailable_relations")
        .await
        .unwrap();
    assert!(matches!(
        reopened.read_ticket_core(A, &actor, "T-1").await,
        Err(Error::DbExecutorUnavailable)
    ));
    db.client
        .batch_execute("UPDATE workspaces SET state='deleting' WHERE workspace_id='ticket-a'")
        .await
        .unwrap();
    assert!(matches!(
        reopened.read_ticket_core(A, &actor, "T-1").await,
        Err(Error::Ticket(TicketError::Conflict(_)))
    ));
    pg.stop();
}

#[tokio::test]
#[ignore = "requires the pinned PostgreSQL 17 distribution; run via nix shell .#postgresql-test"]
async fn ticket_worker_evidence_is_bounded_and_does_not_depend_on_liveness() {
    let mut pg = PgFixture::start().await;
    let config = pg.config();
    let catalog = catalog(&config).await;
    let db = connect(&config).await;
    let actor = seed(&db.client).await;
    let a = catalog
        .create_ticket(A, &actor, NewTicket::new("Has participation"))
        .await
        .unwrap();
    let b = catalog
        .create_ticket(B, &actor, NewTicket::new("No participation"))
        .await
        .unwrap();
    db.client
        .execute(
            "INSERT INTO typed_ticket_related_workers
          (workspace_id,record_id,ticket_id,runtime_id,worker_id,actor,at,provenance_json)
         SELECT $1,'record-' || lpad(n::text, 3, '0'),$2,'r',CASE WHEN n=1 THEN 'w' ELSE 'gone' END,
                'fixture',$3,'{\"kind\":\"historical\"}' FROM generate_series(1,51) n",
            &[&A, &a.id, &AT],
        )
        .await
        .unwrap();
    db.client
        .batch_execute(
            "INSERT INTO workspace_resource_keys VALUES
         ('ticket-a','worker','72:77',1,'W-1','1'),
         ('ticket-b','worker','72:676F6E65',1,'W-2','1')",
        )
        .await
        .unwrap();
    let result = catalog
        .read_ticket_core(A, &actor, &a.id)
        .await
        .unwrap()
        .related_workers;
    assert_eq!(result.items.len(), 50);
    assert_eq!(result.items[0].record.record_id, "record-001");
    assert_eq!(result.items[0].worker_resource_key.as_deref(), Some("W-1"));
    assert_eq!(result.items[1].record.worker_id, "gone");
    assert!(result.items[1].worker_resource_key.is_none());
    assert!(matches!(
        result.items[1].record.provenance,
        ticket::TicketRelatedWorkerProvenance::Historical
    ));
    let cursor: serde_json::Value =
        serde_json::from_str(result.next_cursor.as_deref().unwrap()).unwrap();
    assert_eq!(
        cursor,
        serde_json::json!({"workspace_id": A, "ticket_id": a.id, "after_record_id": "record-050"})
    );
    let empty = catalog
        .read_ticket_core(B, &actor, &b.id)
        .await
        .unwrap()
        .related_workers;
    assert!(empty.items.is_empty());
    assert!(empty.next_cursor.is_none());

    db.client
        .batch_execute(
            "ALTER TABLE typed_ticket_related_workers RENAME TO unavailable_worker_evidence",
        )
        .await
        .unwrap();
    assert!(matches!(
        catalog.read_ticket_core(A, &actor, "T-1").await,
        Err(Error::DbExecutorUnavailable)
    ));
    pg.stop();
}

#[tokio::test]
#[ignore = "requires the pinned PostgreSQL 17 distribution; run via nix shell .#postgresql-test"]
async fn objective_origin_key_is_only_a_workspace_local_fallback_for_ticket_detail() {
    let mut pg = PgFixture::start().await;
    let config = pg.config();
    let catalog = catalog(&config).await;
    let db = connect(&config).await;
    let owner = seed(&db.client).await;
    let migrated = catalog
        .create_ticket(A, &owner, NewTicket::new("Migrated Ticket"))
        .await
        .unwrap();
    db.client
        .execute(
            "INSERT INTO ticket_objective_origins
                (workspace_id,objective_id,ticket_id,resource_key,state,created_at,updated_at)
             VALUES ($1,'retired-id',$2,'O-18','open',$3,$3)",
            &[&A, &migrated.id, &AT],
        )
        .await
        .unwrap();
    let read = |workspace, reference| {
        catalog.read_ticket_detail(workspace, &owner, reference, Default::default())
    };
    let alias = read(A, "O-18").await.unwrap();
    assert_eq!(alias.id, migrated.id);
    assert_eq!(alias.migration_origin.unwrap().resource_key, "O-18");
    for (workspace, reference) in [(B, "O-18"), (A, "retired-id")] {
        assert!(matches!(
            read(workspace, reference).await,
            Err(Error::Ticket(TicketError::NotFound(_)))
        ));
    }

    let mut input = NewTicket::new("Ordinary candidate");
    input.slug = Some("O-18".into());
    let ordinary = catalog.create_ticket(A, &owner, input).await.unwrap();
    let selected = read(A, "O-18").await.unwrap();
    assert_eq!(selected.id, ordinary.id);
    assert!(selected.migration_origin.is_none());

    let second = catalog
        .create_ticket(A, &owner, NewTicket::new("Second ordinary candidate"))
        .await
        .unwrap();
    // Two ordinary candidates must still fail rather than defer to the fallback.
    db.client
        .execute(
            "UPDATE typed_tickets SET slug='O-18' WHERE workspace_id=$1 AND ticket_id=$2",
            &[&A, &second.id],
        )
        .await
        .unwrap();
    assert!(matches!(
        read(A, "O-18").await,
        Err(Error::Ticket(TicketError::NotFound(_)))
    ));
    pg.stop();
}

// Exercise the installed MR notification triggers and the real Ticket reader.
#[tokio::test]
#[ignore = "requires the pinned PostgreSQL 17 distribution; run via nix shell .#postgresql-test"]
async fn mr_catalog_fragments_capture_owner_and_rollback_without_changing_ticket_projection() {
    let mut fixture = PgFixture::start().await;
    let config = fixture.config();
    timeout(Duration::from_secs(20), async {
        let catalog = catalog(&config).await;
        let mut db = connect(&config).await;
        let actor = seed(&db.client).await;
        let ticket = catalog
            .create_ticket(A, &actor, NewTicket::new("Synthetic MR link"))
            .await
            .unwrap();
        let tx = db.client.transaction().await.unwrap();
        tx.execute(
            "INSERT INTO repositories(workspace_id,repository_id,repository_key,kind,uri,created_at,updated_at,source_kind,source_uri,source_fingerprint)
             VALUES ($1,'synthetic-repo','fixture','git','fixture-repo.git',$2,$2,'local','fixture-repo.git','fixture')",
            &[&A, &AT],
        ).await.unwrap();
        tx.execute(
            "INSERT INTO merge_requests(workspace_id,merge_request_id,repository_id,selector_from,selector_to,created_at,updated_at)
             VALUES ($1,'synthetic-mr','synthetic-repo','fixture-source','fixture-target',$2,$2)",
            &[&A, &AT],
        ).await.unwrap();
        tx.execute(
            "INSERT INTO merge_request_ticket_relations VALUES ($1,'synthetic-mr',$2,'implements',$3)",
            &[&A, &ticket.id, &AT],
        ).await.unwrap();
        let owner = merge_request::WorkerAssignedEvent {
            event_id: "assigned".into(),
            sequence: 1,
            operation_id: "owner-op".into(),
            previous_operation_id: None,
            worker: Some(merge_request::WorkerIdentity {
                runtime_id: "fixture-runtime".into(),
                worker_id: "fixture-worker".into(),
            }),
            assigned_by: merge_request::WorkerIdentity {
                runtime_id: "fixture-runtime".into(),
                worker_id: "fixture-assigner".into(),
            },
            created_at: AT.parse().unwrap(),
        };
        tx.execute(
            "INSERT INTO merge_request_thread_events VALUES ($1,'synthetic-mr','assigned',1,'worker_assigned',$2,'owner-op',$3)",
            &[&A,&serde_json::to_string(&owner).unwrap(),&AT],
        ).await.unwrap();
        // The thread writer captures the notification explicitly in this transaction.
        tx.query_one(
            "SELECT emit_merge_request_notification(
                $1,'synthetic-mr','mr-event:synthetic-mr:assigned','mr_worker_assigned',$2)",
            &[&A,&"worker:fixture-runtime/fixture-assigner"],
        ).await.unwrap();
        tx.execute(
            "INSERT INTO merge_request_source_observations(workspace_id,merge_request_id,subject_ref,previous_subject_ref,observed_at)
             VALUES ($1,'synthetic-mr','before',NULL,$2), ($1,'synthetic-mr','after','before',$2)",
            &[&A,&AT],
        ).await.unwrap();
        tx.commit().await.unwrap();

        // A capture error is not an ignorable duplicate. Fail at the existing
        // notification ledger after a Ticket post has also been written.
        db.client.batch_execute(
            "ALTER TABLE notification_sources ADD CHECK (kind <> 'mr_comment')",
        ).await.unwrap();
        let tx = db.client.transaction().await.unwrap();
        tx.execute(
            "INSERT INTO typed_ticket_events(workspace_id,ticket_id,event_index,kind,heading,body,event_ref)
             VALUES ($1,$2,50,'comment','fixture','must roll back','fixture-fault')",
            &[&A,&ticket.id],
        ).await.unwrap();
        tx.execute(
            "INSERT INTO merge_request_thread_events VALUES ($1,'synthetic-mr','rejected',2,'comment','{}','comment-op',$2)",
            &[&A,&AT],
        ).await.unwrap();
        let error = tx.query_one(
            "SELECT emit_merge_request_notification(
                $1,'synthetic-mr','mr-event:synthetic-mr:rejected','mr_comment',$2)",
            &[&A,&"worker:fixture-runtime/fixture-author"],
        ).await.unwrap_err();
        assert_eq!(error.code(), Some(&tokio_postgres::error::SqlState::CHECK_VIOLATION));
        tx.rollback().await.unwrap();
        let counts = db.client.query_one(
            "SELECT (SELECT count(*) FROM merge_request_thread_events),
                    (SELECT count(*) FROM typed_ticket_events WHERE event_ref='fixture-fault')",
            &[],
        ).await.unwrap();
        assert_eq!((counts.get::<_,i64>(0), counts.get::<_,i64>(1)), (1, 0));
        let sources = db.client.query(
            "SELECT kind,actor,mr_owner_operation_id,facts_json::jsonb->>'worker_id'
             FROM notification_sources WHERE ticket_id=$1 AND role='mr_worker' ORDER BY sequence",
            &[&ticket.id],
        ).await.unwrap().into_iter().map(|r| (
            r.get::<_,String>(0), r.get::<_,Option<String>>(1), r.get::<_,String>(2), r.get::<_,String>(3)
        )).collect::<Vec<_>>();
        assert_eq!(sources, vec![
            ("mr_worker_assigned".into(),Some("worker:fixture-runtime/fixture-assigner".into()),"owner-op".into(),"fixture-worker".into()),
            ("mr_source_changed".into(),None,"owner-op".into(),"fixture-worker".into()),
        ]);
        drop(catalog);
        let reopened = open_catalog(&config, OpenCatalog::Existing).await;
        let detail = reopened.read_ticket_detail(A, &actor, "T-1", server_api::TicketShowRequest {
            event_limit: Some(10), event_cursor: None,
        }).await.unwrap();
        assert_eq!(detail.merge_requests.len(), 1);
        assert_eq!(detail.merge_requests[0].merge_request_id, "synthetic-mr");
        assert_eq!(detail.merge_requests[0].repository_key, "fixture");
        assert_eq!(detail.merge_requests[0].state, server_api::MergeRequestState::Implementation {});
    }).await.expect("MR catalog fragment test watchdog expired");
    fixture.stop();
}

#[tokio::test]
#[ignore = "requires the pinned PostgreSQL 17 distribution; run via nix shell .#postgresql-test"]
async fn mr_catalog_adapter_open_comment_list_and_ticket_projection() {
    use crate::worker_source::runtime_request::postgres::{mr_read, mr_write};
    use merge_request::{MergeRequestAuth, MergeRequestError, OpenMergeRequest};
    let mut fixture = PgFixture::start().await;
    let config = fixture.config();
    timeout(Duration::from_secs(30), async {
        let catalog = catalog(&config).await;
        let mut db = connect(&config).await;
        let actor = seed(&db.client).await;
        let ticket = catalog.create_ticket(A, &actor, NewTicket::new("Synthetic MR")).await.unwrap();
        let tx = db.client.transaction().await.unwrap();
        tx.execute("INSERT INTO repositories(workspace_id,repository_id,repository_key,kind,uri,created_at,updated_at,source_kind,source_uri,source_fingerprint)
        VALUES($1,'synthetic-repo','fixture','git','fixture.git',$2,$2,'local_path','fixture.git','fixture')", &[&A,&AT]).await.unwrap();
        tx.commit().await.unwrap();
        let now = AT.parse().unwrap();
        let auth = MergeRequestAuth { workspace_id:A.into(), repository_id:"synthetic-repo".into(), runtime_id:"fixture-runtime".into(), worker_id:"fixture-worker".into(), assignment_id:String::new() };
        let open = |id: &str| OpenMergeRequest { merge_request_id:id.into(), ticket_id:ticket.id.clone(), repository_id:auth.repository_id.clone(), selector_from:"topic".into(), selector_to:"develop".into(), summary:"summary".into(), auth:auth.clone(), now };
        let tx = db.client.transaction().await.unwrap();
        let mr = mr_write::open(&tx, open("synthetic-mr"), "source-commit").await.unwrap();
        let assignment = mr.current_worker().unwrap();
        let mut owner = auth.clone();
        owner.assignment_id = assignment.operation_id.clone();
        tx.commit().await.unwrap();
        let tx = db.client.transaction().await.unwrap();
        assert!(matches!(mr_write::open(&tx, open("duplicate"), "source-commit").await, Err(Error::MergeRequest(MergeRequestError::Conflict(_)))));
        tx.rollback().await.unwrap();
        let tx = db.client.transaction().await.unwrap();
        assert!(matches!(mr_write::comment(&tx, &auth, &mr.merge_request_id, "stale-op", "stale comment", now).await, Err(Error::MergeRequest(MergeRequestError::Unauthorized(_)))));
        tx.rollback().await.unwrap();
        let tx = db.client.transaction().await.unwrap();
        let event = mr_write::comment(&tx, &owner, &mr.merge_request_id, "comment-op", "new comment", now).await.unwrap();
        tx.commit().await.unwrap();
        drop(catalog);
        let reopened = open_catalog(&config, OpenCatalog::Existing).await;
        let tx = db.client.transaction().await.unwrap();
        let page = mr_read::list(&tx, A, &merge_request::MergeRequestListQuery { selector_to:Some("refs/heads/develop".into()), ticket_id:Some(ticket.id.clone()), limit:10, ..Default::default() }).await.unwrap();
        assert_eq!(page.items.len(), 1);
        let [last] = mr_read::thread_page(&tx, A, &mr.merge_request_id, Some(2), 10).await.unwrap().try_into().expect("one appended event");
        assert_eq!(last, merge_request::MergeRequestThreadEvent::Comment(event));
        let counts = tx.query_one("SELECT (SELECT count(*) FROM notification_sources WHERE role='mr_worker'),(SELECT count(*) FROM merge_request_source_observations WHERE previous_subject_ref IS NULL)", &[]).await.unwrap();
        assert_eq!((counts.get::<_,i64>(0), counts.get::<_,i64>(1)),(3,1));
        tx.commit().await.unwrap();
        let ticket = reopened.read_ticket_detail(A, &actor, "T-1", server_api::TicketShowRequest {event_limit:None,event_cursor:None}).await.unwrap();
        assert_eq!(ticket.merge_requests[0].merge_request_id, mr.merge_request_id);
    }).await.expect("MR adapter test watchdog expired");
    fixture.stop();
}

#[tokio::test]
#[ignore = "requires PostgreSQL 17; run via nix shell .#postgresql-test"]
async fn mr_cancellation_preserves_approval_and_allows_review_of_a_replacement() {
    use crate::worker_source::runtime_request::postgres::{mr_read, mr_review, mr_write};
    use merge_request::*;

    let mut pg = PgFixture::start().await;
    let config = pg.config();
    let catalog = catalog(&config).await;
    let mut db = connect(&config).await;
    let mut actor = seed(&db.client).await;
    actor.auth_method = ActorAuthMethod::BrowserSession;
    let ticket = catalog
        .create_ticket(A, &actor, NewTicket::new("Replacement MR"))
        .await
        .unwrap();
    db.client.execute(
        "INSERT INTO repositories(workspace_id,repository_id,repository_key,kind,uri,created_at,updated_at,source_kind,source_uri,source_fingerprint)
         VALUES($1,'repo','fixture','git','fixture.git',$2,$2,'local_path','fixture.git','fixture')", &[&A,&AT]
    ).await.unwrap();
    let now = AT.parse().unwrap();
    for id in ["original", "replacement"] {
        let tx = db.client.transaction().await.unwrap();
        let mut auth = MergeRequestAuth {
            workspace_id: A.into(),
            repository_id: "repo".into(),
            runtime_id: "fixture-runtime".into(),
            worker_id: "fixture-coder".into(),
            assignment_id: String::new(),
        };
        let mr = mr_write::open(
            &tx,
            OpenMergeRequest {
                merge_request_id: id.into(),
                ticket_id: ticket.id.clone(),
                repository_id: auth.repository_id.clone(),
                selector_from: id.into(),
                selector_to: "develop".into(),
                summary: String::new(),
                auth: auth.clone(),
                now,
            },
            id,
        )
        .await
        .unwrap();
        auth.assignment_id = mr.current_worker().unwrap().operation_id.clone();
        let child = format!("child-{id}");
        mr_review::register_reviewer_child_session(
            &tx,
            RegisterReviewerChildSession {
                workspace_id: A.into(),
                parent_runtime_id: auth.runtime_id.clone(),
                parent_worker_id: auth.worker_id.clone(),
                child_session_id: child.clone(),
                reviewer_profile: "builtin:reviewer".into(),
                now,
            },
        )
        .await
        .unwrap();
        let token = format!("fixture-credential-{id}");
        mr_review::request_review(
            &tx,
            RequestMergeRequestReview {
                merge_request_id: id.into(),
                ticket_id: ticket.id.clone(),
                ticket_content_digest: mr_ticket_digest(&tx, A, &ticket.id).await.unwrap(),
                ticket_merge_request_subjects: vec![MergeRequestReviewSubject {
                    merge_request_id: id.into(),
                    subject_ref: id.into(),
                }],
                subject_ref: id.into(),
                child_session_id: child,
                capability_token: token.clone(),
                auth,
                now,
            },
        )
        .await
        .unwrap();
        let mr_review::SubmitReviewOutcome::Saved(saved) = mr_review::submit_review(
            &tx,
            A,
            SubmitMergeRequestReview {
                merge_request_id: id.into(),
                ticket_id: ticket.id.clone(),
                current_subject_ref: id.into(),
                capability_token: token,
                decision: ReviewDecision::Approve,
                body: "fixture verdict".into(),
                findings: vec![],
                now,
            },
        )
        .await
        .unwrap() else {
            panic!("expected a saved approval")
        };
        let approved = mr_read::get(&tx, A, id).await.unwrap();
        assert_eq!(
            approved.state,
            MergeRequestState::Integration {
                started_by: saved.event_id.clone()
            }
        );
        tx.commit().await.unwrap();
        if id == "original" {
            let outsider = RequestActor {
                account_id: "outside".into(),
                ..actor.clone()
            };
            assert!(catalog.cancel_catalog_mr(A, id, &outsider).await.is_err());
            catalog.cancel_catalog_mr(A, id, &actor).await.unwrap();
            catalog.cancel_catalog_mr(A, id, &actor).await.unwrap();
            let tx = db.client.transaction().await.unwrap();
            let canceled = mr_read::get(&tx, A, id).await.unwrap();
            assert!(canceled.state.is_canceled());
            assert_eq!(canceled.state.started_by(), Some(saved.event_id.as_str()));
            assert_eq!(canceled.ticket_ids, approved.ticket_ids);
            assert_eq!(canceled.thread, approved.thread);
            tx.commit().await.unwrap();
        }
    }
    pg.stop();
}

#[tokio::test]
#[ignore = "requires PostgreSQL 17; run via nix shell .#postgresql-test"]
async fn mr_catalog_formal_review_transactions() {
    use crate::worker_source::runtime_request::postgres::{mr_read, mr_review, mr_write};
    use merge_request::*;

    let mut pg = PgFixture::start().await;
    let config = pg.config();
    timeout(Duration::from_secs(45), async {
        let catalog = catalog(&config).await;
        let mut db = connect(&config).await;
        let actor = seed(&db.client).await;
        let ticket = catalog.create_ticket(A, &actor, NewTicket::new("Review boundary")).await.unwrap();
        let tx = db.client.transaction().await.unwrap();
        tx.execute("INSERT INTO repositories(workspace_id,repository_id,repository_key,kind,uri,created_at,updated_at,source_kind,source_uri,source_fingerprint)
        VALUES($1,'review-repo','fixture','git','fixture.git',$2,$2,'local_path','fixture.git','fixture')", &[&A,&AT]).await.unwrap();
        let now = AT.parse().unwrap();
        let mut auth = MergeRequestAuth { workspace_id:A.into(), repository_id:"review-repo".into(), runtime_id:"fixture-runtime".into(), worker_id:"fixture-coder".into(), assignment_id:String::new() };
        let id = "review-fixture";
        let mr = mr_write::open(&tx, OpenMergeRequest { merge_request_id:id.into(), ticket_id:ticket.id.clone(), repository_id:auth.repository_id.clone(), selector_from:"topic".into(), selector_to:"develop".into(), summary:String::new(), auth:auth.clone(), now }, "source-a").await.unwrap();
        auth.assignment_id = mr.current_worker().unwrap().operation_id.clone();
        let ticket_digest = mr_ticket_digest(&tx, A, &ticket.id).await.unwrap();
        tx.commit().await.unwrap();

        let request = |subject: &str, child: &str, credential: &str| RequestMergeRequestReview {
            merge_request_id: id.into(), ticket_id:ticket.id.clone(), ticket_content_digest:ticket_digest.clone(),
            ticket_merge_request_subjects:vec![MergeRequestReviewSubject { merge_request_id:id.into(), subject_ref:subject.into() }],
            subject_ref:subject.into(), child_session_id:child.into(), capability_token:credential.into(), auth:auth.clone(), now,
        };
        let attest = |child: &str| RegisterReviewerChildSession {
            workspace_id:A.into(), parent_runtime_id:auth.runtime_id.clone(), parent_worker_id:auth.worker_id.clone(),
            child_session_id:child.into(), reviewer_profile:"builtin:reviewer".into(), now,
        };
        let submit = |source: &str, credential: &str| SubmitMergeRequestReview {
            merge_request_id:id.into(), ticket_id:ticket.id.clone(), current_subject_ref:source.into(),
            capability_token:credential.into(), decision:ReviewDecision::Approve, body:"fixture verdict".into(), findings:vec![], now,
        };
        let older = "synthetic-review-credential-a";
        let fresh = "synthetic-review-credential-b";
        let tx = db.client.transaction().await.unwrap();
        assert!(matches!(mr_review::request_review(&tx, request("source-a", "child-a", older)).await,
            Err(Error::MergeRequest(MergeRequestError::Unauthorized(_)))));
        tx.rollback().await.unwrap();
        let tx = db.client.transaction().await.unwrap();
        mr_review::register_reviewer_child_session(&tx, attest("child-a")).await.unwrap();
        let pending = mr_review::request_review(&tx, request("source-a", "child-a", older)).await.unwrap();
        assert!(mr_review::review_capability_status(&tx, A, "foreign-mr", older, None).await.unwrap().is_none());
        assert_eq!(mr_review::authorize_review_submission(&tx, A, id, older).await.unwrap().subject_ref, "source-a");
        tx.commit().await.unwrap();

        let tx = db.client.transaction().await.unwrap();
        mr_write::lock_open_ticket(&tx, A, &ticket.id).await.unwrap();
        mr_write::lock_mr(&tx, A, id).await.unwrap();
        let mr_review::SubmitReviewOutcome::Cancelled(cancelled) = mr_review::submit_review(&tx, A, submit("source-b", older)).await.unwrap() else { panic!("stale source saved a verdict") };
        assert_eq!(cancelled.request_event_id, pending.request_event.event_id);
        assert_eq!(cancelled.grant, ReviewGrantState::Revoked);
        assert!(matches!(mr_read::get(&tx, A, id).await.unwrap().state, MergeRequestState::Implementation {}));
        tx.commit().await.unwrap();

        let tx = db.client.transaction().await.unwrap();
        mr_review::register_reviewer_child_session(&tx, attest("child-b")).await.unwrap();
        let requested = mr_review::request_review(&tx, request("source-b", "child-b", fresh)).await.unwrap();
        let mr_review::SubmitReviewOutcome::Saved(saved) = mr_review::submit_review(&tx, A, submit("source-b", fresh)).await.unwrap() else { panic!("current source did not save a verdict") };
        assert_eq!(saved.request_event_id, requested.request_event.event_id);
        tx.commit().await.unwrap();

        let tx = db.client.transaction().await.unwrap();
        mr_write::lock_open_ticket(&tx, A, &ticket.id).await.unwrap();
        mr_write::lock_mr(&tx, A, id).await.unwrap();
        assert!(matches!(mr_review::submit_review(&tx, A, submit("source-b", fresh)).await,
            Err(Error::MergeRequest(MergeRequestError::ReviewAttemptRejected(_)))));
        let mr = mr_read::get(&tx, A, id).await.unwrap();
        assert_eq!(mr.thread.len(), 5);
        assert_eq!(mr.state, MergeRequestState::Integration { started_by:saved.event_id.clone() });
        let revoked = mr_review::revoke_review(&tx, RevokeMergeRequestReview { merge_request_id:id.into(), ticket_id:ticket.id.clone(), review_event_id:saved.event_id, reason:"synthetic revocation".into(), auth, now }).await.unwrap();
        tx.commit().await.unwrap();
        let tx = db.client.transaction().await.unwrap();
        let mr = mr_read::get(&tx, A, id).await.unwrap();
        assert_eq!(mr.thread.last(), Some(&MergeRequestThreadEvent::ReviewRevoked(revoked)));
        assert!(mr.effective_review("source-b").is_none());
        assert_eq!(mr_review::review_capability_status(&tx, A, id, fresh, None).await.unwrap().unwrap().grant, ReviewGrantState::Consumed);
        tx.commit().await.unwrap();
    }).await.expect("formal review storage watchdog");
    pg.stop();
}
