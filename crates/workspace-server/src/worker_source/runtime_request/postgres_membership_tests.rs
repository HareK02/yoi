use super::*;
use crate::worker_source::runtime_request::postgres::catalog::{
    CatalogEndpoint, OpenCatalog, PostgresCatalog,
};
use tokio_postgres::config::Host;

async fn membership_catalog(fixture: &PgFixture) -> (tokio_postgres::Config, PgSession) {
    let mut pg = fixture.config();
    let [Host::Unix(socket_dir)] = pg.get_hosts() else {
        unreachable!()
    };
    PostgresCatalog::open(
        CatalogEndpoint {
            socket_dir,
            port: pg.get_ports()[0],
            database: pg.get_dbname().unwrap(),
            user: pg.get_user().unwrap(),
            catalog_id: uuid::Uuid::from_u128(1),
        },
        OpenCatalog::InitializeEmpty,
    )
    .await
    .unwrap();
    pg.options("-c search_path=yoi_catalog,pg_temp");
    let observer = PgSession::connect(&pg).await.unwrap();
    (pg, observer)
}
use server_api::{
    WorkspaceMemberAddRequest, WorkspaceMemberListQuery, WorkspaceMemberRemoveRequest,
};

const MEMBER: &str = "synthetic-member";
const MEMBER_USER: &str = "synthetic-member-user";

fn add_request(operation: &str, target: &str, expected: Option<&str>) -> WorkspaceMemberAddRequest {
    WorkspaceMemberAddRequest {
        operation_key: operation.into(),
        account_handle: target.into(),
        expected_membership_change_key: expected.map(str::to_owned),
    }
}

fn denied<T>(result: crate::Result<T>) {
    assert!(matches!(result, Err(Error::WorkspacePermissionDenied(_))));
}

#[tokio::test]
#[ignore = "requires the pinned PostgreSQL 17 distribution"]
async fn workspace_membership_cas_replay_paging_and_atomic_rollback() {
    let mut fixture = PgFixture::start().await;
    timeout(LIMIT * 3, async {
        let (pg, observer) = membership_catalog(&fixture).await;
        let client = &observer.client;
        seed_workspace(client).await;
        seed_user(client, MEMBER, MEMBER_USER).await;
        let store = PostgresProofStore::new(pg, 1, LIMIT).unwrap();
        store
            .setup_existing_hosting_admin(MEMBER_USER)
            .await
            .unwrap();
        assert!(store.is_hosting_admin(MEMBER_USER).await.unwrap());
        assert!(!store.is_hosting_admin(OWNER_USER).await.unwrap());
        assert!(
            store
                .workspace_user_has_access(WORKSPACE, OWNER)
                .await
                .unwrap()
        );
        assert!(
            !store
                .workspace_user_has_access(WORKSPACE, MEMBER)
                .await
                .unwrap()
        );
        let add = add_request("add", MEMBER, None);
        denied(store.add_workspace_member(WORKSPACE, MEMBER, &add).await);
        let saved_add = store
            .add_workspace_member(WORKSPACE, OWNER, &add)
            .await
            .unwrap();
        assert!(saved_add.present && !saved_add.replayed);
        assert!(
            store
                .workspace_user_has_access(WORKSPACE, MEMBER)
                .await
                .unwrap()
        );
        let first = WorkspaceMemberListQuery {
            limit: Some(1),
            after_account_id: None,
        };
        denied(
            store
                .list_workspace_members(WORKSPACE, MEMBER, &first)
                .await,
        );
        let page = store
            .list_workspace_members(WORKSPACE, OWNER, &first)
            .await
            .unwrap();
        assert_eq!(page.members[0].account_id, MEMBER);
        assert_eq!(page.members[0].membership_key.as_deref(), Some("add"));
        assert_eq!(page.membership_change_key.as_deref(), Some("add"));
        assert_eq!(page.next_after_account_id.as_deref(), Some(MEMBER));
        let second = WorkspaceMemberListQuery {
            after_account_id: page.next_after_account_id,
            ..first
        };
        let page = store
            .list_workspace_members(WORKSPACE, OWNER, &second)
            .await
            .unwrap();
        assert_eq!(page.members.len(), 1);
        assert!(page.members[0].is_owner);
        assert_eq!(page.members[0].account_id, OWNER);
        assert!(page.next_after_account_id.is_none());

        let remove = WorkspaceMemberRemoveRequest {
            operation_key: "remove".into(),
            expected_membership_key: "add".into(),
        };
        denied(
            store
                .remove_workspace_member(WORKSPACE, OWNER, OWNER, &remove)
                .await,
        );
        client
            .batch_execute(
                "CREATE FUNCTION fail_membership_receipt() RETURNS trigger LANGUAGE plpgsql AS $$
            BEGIN RAISE EXCEPTION 'fixture: receipt failure'; END; $$;
            CREATE TRIGGER fail_membership_receipt BEFORE INSERT ON workspace_membership_operations
                FOR EACH ROW EXECUTE FUNCTION fail_membership_receipt();",
            )
            .await
            .unwrap();
        assert!(matches!(
            store
                .remove_workspace_member(WORKSPACE, OWNER, MEMBER, &remove)
                .await,
            Err(Error::DbExecutorUnavailable)
        ));
        let state = client
            .query_one(
                "SELECT m.membership_key,c.last_operation_key,
            (SELECT count(*) FROM workspace_membership_operations) FROM workspace_members m
            JOIN workspace_membership_changes c USING(workspace_id)",
                &[],
            )
            .await
            .unwrap();
        assert_eq!(
            (
                state.get::<_, &str>(0),
                state.get::<_, &str>(1),
                state.get::<_, i64>(2)
            ),
            ("add", "add", 1)
        );
        client
            .batch_execute(
                "DROP TRIGGER fail_membership_receipt ON workspace_membership_operations",
            )
            .await
            .unwrap();
        // Use a distinct intent after the deliberately injected failure; no
        // unknown operation is resubmitted to find out whether it committed.
        let remove = WorkspaceMemberRemoveRequest {
            operation_key: "remove-ok".into(),
            ..remove
        };
        assert!(
            !store
                .remove_workspace_member(WORKSPACE, OWNER, MEMBER, &remove)
                .await
                .unwrap()
                .present
        );
        assert!(
            !store
                .workspace_user_has_access(WORKSPACE, MEMBER)
                .await
                .unwrap()
        );
        let stale = add_request("stale", MEMBER, None);
        assert!(matches!(
            store.add_workspace_member(WORKSPACE, OWNER, &stale).await,
            Err(Error::RepositoryConflict(_))
        ));
        let regrant = add_request("regrant", MEMBER, Some("remove-ok"));
        store
            .add_workspace_member(WORKSPACE, OWNER, &regrant)
            .await
            .unwrap();
        let stale_remove = WorkspaceMemberRemoveRequest {
            operation_key: "stale-remove".into(),
            expected_membership_key: "add".into(),
        };
        assert!(matches!(
            store
                .remove_workspace_member(WORKSPACE, OWNER, MEMBER, &stale_remove)
                .await,
            Err(Error::RepositoryConflict(_))
        ));
        // Exercise the public exact-replay contract within the synthetic scenario.
        let replay = store
            .add_workspace_member(WORKSPACE, OWNER, &add)
            .await
            .unwrap();
        assert_eq!(
            replay,
            server_api::WorkspaceMemberMutationResponse {
                replayed: true,
                ..saved_add
            }
        );
        let page = store
            .list_workspace_members(WORKSPACE, OWNER, &WorkspaceMemberListQuery::default())
            .await
            .unwrap();
        assert_eq!(page.membership_change_key.as_deref(), Some("regrant"));
        assert_eq!(
            page.members
                .iter()
                .find(|m| m.account_id == MEMBER)
                .unwrap()
                .membership_key
                .as_deref(),
            Some("regrant")
        );
    })
    .await
    .expect("membership watchdog expired");
    fixture.stop();
}

#[tokio::test]
#[ignore = "requires the pinned PostgreSQL 17 distribution"]
async fn workspace_membership_waiting_read_rechecks_owner_and_lifecycle() {
    let mut fixture = PgFixture::start().await;
    timeout(LIMIT * 3, async {
        let (pg, observer) = membership_catalog(&fixture).await;
        let client = &observer.client;
        seed_workspace(client).await;
        seed_user(client, MEMBER, MEMBER_USER).await;
        let store = PostgresProofStore::new(pg.clone(), 1, LIMIT).unwrap();
        let add = add_request("add", MEMBER, None);
        store.add_workspace_member(WORKSPACE, OWNER, &add).await.unwrap();
        let mut gate = PgSession::connect(&pg).await.unwrap();
        let gate_pid = pid(&gate.client).await;
        let waiter_pid = store.backend_pid().await.unwrap();
        let tx = gate.client.transaction().await.unwrap();
        // A synthetic owner replacement tests the predicate; no production
        // ownership-transfer operation is introduced by the port.
        assert_eq!(tx.execute("UPDATE workspaces SET owner_account_id=$2 WHERE workspace_id=$1", &[&WORKSPACE,&MEMBER]).await.unwrap(),1);
        let query = WorkspaceMemberListQuery::default();
        let mut list = Box::pin(store.list_workspace_members(WORKSPACE, OWNER, &query));
        tokio::select! {
            _ = &mut list => panic!("old owner list did not wait for the Workspace"),
            () = activation::wait_in_statement(client,waiter_pid,gate_pid,"SELECT 1 FROM workspaces%FOR SHARE") => {},
        }
        tx.commit().await.unwrap();
        denied(list.await);
        denied(store.add_workspace_member(WORKSPACE, OWNER, &add).await);
        assert!(!store.workspace_user_has_access(WORKSPACE, OWNER).await.unwrap());
        assert!(store.workspace_user_has_access(WORKSPACE, MEMBER).await.unwrap());
        // Test the existing denial classification without invoking deletion or cleanup.
        client.execute("UPDATE workspaces SET state='deleting' WHERE workspace_id=$1", &[&WORKSPACE]).await.unwrap();
        denied(store.list_workspace_members(WORKSPACE, MEMBER, &query).await);
        assert!(!store.workspace_user_has_access(WORKSPACE, MEMBER).await.unwrap());
        assert!(store.workspace_is_deleting_owner(WORKSPACE,MEMBER,MEMBER_USER).await.unwrap());
        assert!(!store.workspace_is_deleting_owner(WORKSPACE,OWNER,OWNER_USER).await.unwrap());
        assert!(!store.workspace_is_deleting_owner(WORKSPACE,MEMBER,OWNER_USER).await.unwrap());
    }).await.expect("membership owner recheck watchdog expired");
    fixture.stop();
}

#[tokio::test]
#[ignore = "requires the pinned PostgreSQL 17 distribution"]
async fn workspace_membership_access_waits_for_committed_removal() {
    let mut fixture = PgFixture::start().await;
    timeout(LIMIT * 3, async {
        let (pg, observer) = membership_catalog(&fixture).await;
        let client = &observer.client;
        seed_workspace(client).await;
        seed_user(client, MEMBER, MEMBER_USER).await;
        let writes = PostgresProofStore::new(pg.clone(), 1, LIMIT).unwrap();
        let reads = PostgresProofStore::new(pg.clone(), 1, LIMIT).unwrap();
        let add = add_request("add", MEMBER, None);
        writes.add_workspace_member(WORKSPACE, OWNER, &add).await.unwrap();
        let writer = writes.backend_pid().await.unwrap();
        let reader = reads.backend_pid().await.unwrap();
        let mut gate = PgSession::connect(&pg).await.unwrap();
        let gate_pid = pid(&gate.client).await;
        let tx = gate.client.transaction().await.unwrap();
        tx.batch_execute("LOCK TABLE workspace_membership_operations IN SHARE MODE").await.unwrap();
        let req = WorkspaceMemberRemoveRequest { operation_key: "remove".into(), expected_membership_key: "add".into() };
        let mut remove = Box::pin(writes.remove_workspace_member(WORKSPACE, OWNER, MEMBER, &req));
        let mut access = Box::pin(reads.workspace_user_has_access(WORKSPACE, MEMBER));
        tokio::select! {
            _ = &mut remove => panic!("removal did not reach the receipt gate"),
            () = activation::wait_in_statement(client,writer,gate_pid,"INSERT INTO workspace_membership_operations%") => {},
        }
        tokio::select! {
            _ = &mut access => panic!("access did not wait for removal"),
            () = activation::wait_in_statement(client,reader,writer,"SELECT 1 FROM workspaces%FOR SHARE") => {},
        }
        assert_eq!(client.query_one("SELECT count(*) FROM workspace_members WHERE workspace_id=$1", &[&WORKSPACE]).await.unwrap().get::<_,i64>(0), 1);
        tx.commit().await.unwrap();
        let (remove, access) = tokio::join!(remove, access);
        assert!(!remove.unwrap().present);
        assert!(!access.unwrap());
        let page = reads.list_workspace_members(WORKSPACE, OWNER, &WorkspaceMemberListQuery::default()).await.unwrap();
        assert_eq!(page.members.len(), 1);
        assert_eq!(page.membership_change_key.as_deref(), Some("remove"));
    }).await.expect("membership removal watchdog expired");
    fixture.stop();
}
