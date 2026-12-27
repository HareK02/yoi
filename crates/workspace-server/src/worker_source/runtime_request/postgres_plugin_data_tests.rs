use super::*;
use crate::{
    plugin_plan::HostExecutionIdentity,
    plugin_receipt::postgres::InvocationLedger,
    worker_source::runtime_request::{
        postgres::{
            PgSession,
            catalog::{CatalogEndpoint, OpenCatalog},
        },
        postgres_tests::pg_fixture::PgFixture,
    },
};
use server_api::{
    ActorAuthMethod, PluginConsumer, PluginDataCollection, PluginRevokeRequest,
    PluginUninstallRequest,
};
use tokio_postgres::config::Host;

const WORKSPACE: &str = "w";
const INSTALLATION: &str = "i";
const NOW: i64 = 1000;

fn conflict<T>(result: Result<T>) {
    assert!(matches!(result, Err(Error::PluginHost(e)) if e.code == PluginHostErrorCode::Conflict));
}

#[tokio::test]
#[ignore = "requires the pinned PostgreSQL 17 distribution; run via nix shell .#postgresql-test"]
async fn plugin_data_receipts_expire_and_cursors_and_purge_are_fenced() {
    let fixture = PgFixture::start().await;
    tokio::time::timeout(std::time::Duration::from_secs(20), async {
        let config = fixture.config();
        let [Host::Unix(socket_dir)] = config.get_hosts() else { panic!("private Unix socket required") };
        let catalog = PostgresCatalog::open(
            CatalogEndpoint {
                socket_dir, port: config.get_ports()[0], database: config.get_dbname().unwrap(),
                user: config.get_user().unwrap(), catalog_id: uuid::Uuid::from_u128(1),
            }, OpenCatalog::InitializeEmpty,
        ).await.unwrap();
        let db = PgSession::connect(&config).await.unwrap();
        db.client.batch_execute("SET search_path = yoi_catalog").await.unwrap();
        db.client.batch_execute(
            "INSERT INTO accounts VALUES ('owner','user','owner','Owner','1','1');
             INSERT INTO users(user_id,account_id,handle,display_name,created_at,updated_at)
             VALUES ('user','owner','user','User','1','1');
             INSERT INTO workspaces VALUES ('w','Workspace','active','1','1','owner');
             INSERT INTO typed_tickets(workspace_id,ticket_id,slug,title,status,kind,priority,workflow_state,workflow_state_explicit)
             VALUES ('w','t','t','Ticket','open','task','P2','open',true);",
        ).await.unwrap();
        let (metadata, _) = crate::plugin_catalog::prepare_upload(
            &crate::plugin_settings::tests::package_with_schema("1.0.0", "{ mode = String; }"),
        ).unwrap();
        let artifact = metadata.artifact_digest.clone();
        let package = metadata.package_digest.clone();
        let bytes = i64::from(metadata.artifact_size);
        let metadata_json = encode(&metadata).unwrap();
        db.client.execute(
            "INSERT INTO plugin_installations VALUES ('w','i','alias',$1,'install',false)",
            &[&metadata.package_id],
        ).await.unwrap();
        let pin = DataPin { installation_id: INSTALLATION, artifact_digest: &artifact, package_digest: &package };
        db.client.execute(
            "INSERT INTO plugin_artifacts(workspace_id,installation_id,artifact_digest,package_digest,version,artifact_size,metadata_json)
             VALUES('w','i',$1,$2,'1.0.0',$3,$4)", &[&artifact,&package,&bytes,&metadata_json],
        ).await.unwrap();
        db.client.execute(
            "INSERT INTO plugin_references VALUES('w','config','config-owner','i',$1)", &[&artifact],
        ).await.unwrap();
        let actor = RequestActor { user_id: "user".into(), account_id: "owner".into(),
            handle: "user".into(), display_name: "User".into(), auth_method: ActorAuthMethod::ApiToken };
        let record = InvocationRecord {
            invocation_id: "invocation".into(), workspace_id: WORKSPACE.into(), plan_id: "plan".into(), installation_id: INSTALLATION.into(),
            execution: HostExecutionIdentity { runtime_id: "runtime".into(), worker_id: "worker".into(), principal_id: "principal".into(), delegation_id: None },
            consumer: PluginConsumer::ToolCall { tool_call_id: "call".into(), tool_name: "tool".into() },
            expires_at_ms: NOW + 2 * CURSOR_LIFETIME_MS, cancelled: false, expired: false, service_lease: None,
        };
        db.client.execute(
            "INSERT INTO plugin_execution_plans VALUES ('w','plan','owner','op',$1,'{}','active')",
            &[&digest(&"plan").unwrap()],
        ).await.unwrap();
        db.client.execute(
            "INSERT INTO plugin_invocations(workspace_id, invocation_id, plan_id, plan_fingerprint,
                installation_id, runtime_id, worker_id, execution_json, consumer_key, consumer_json,
                created_at_ms, expires_at_ms)
             VALUES('w','invocation','plan',$1,'i','runtime','worker',$2,'[]',$3,$4,$5)",
            &[&digest(&"plan").unwrap(), &encode(&record.execution).unwrap(),
              &encode(&record.consumer).unwrap(), &NOW, &record.expires_at_ms],
        ).await.unwrap();
        let load = async || catalog.pool().transact(async |tx| {
            InvocationLedger::new(tx).await?.lookup(WORKSPACE, "invocation").await
        }).await.unwrap();
        assert_eq!(load().await, record);
        let ns = Namespace { workspace_id: WORKSPACE.into(), installation_id: INSTALLATION.into(), ticket_id: "t".into(), collection: PluginDataCollection {
            collection: "collection".into(), schema_id: "schema".into(), schema_version: "1".into(),
        }};
        let put = PluginDataMutation::Put { expected: PluginDataExpectation::NeverWritten, value_json: "{\"b\":2,\"a\":1}".into() };
        // Only the invocation/effect authority adapter is a fixture here. The
        // business rows and all mutation operations use the real catalog.
        async fn effect(_: &Transaction<'_>, _: &InvocationRecord, key: &str) -> Result<bool> { Ok(key == "used-by-effect") }
        let update = async |record: &InvocationRecord, key: &str, op: &str, m: &PluginDataMutation| {
            catalog.pool().transact(async |tx| mutate(tx,record,&ns,&pin,key,op,m,NOW,effect).await).await
        };
        conflict(update(&record,"Z","used-by-effect",&put).await);
        let first = update(&record,"Z","put-z",&put).await.unwrap();
        let second = update(&record,"é","put-e",&put).await.unwrap();
        let delete = PluginDataMutation::Delete { expected_last_write: second.mutation_id.clone() };
        let removed = update(&record,"é","delete-e",&delete).await.unwrap();
        assert_eq!(update(&record,"é","put-e",&put).await.unwrap(), second);
        conflict(update(&record,"Z","put-e",&put).await);
        conflict(update(&record,"Z","new-key-stale-cas",&put).await);
        let get_cell = catalog.pool().transact(async |tx| get(tx,&record,&ns,&pin,"é",NOW).await).await.unwrap();
        assert_eq!(get_cell, PluginDataCell::Deleted { last_delete: removed.mutation_id });
        let page = catalog.pool().transact(async |tx| list(tx,&record,&ns,&pin,None,1,NOW).await).await.unwrap();
        assert_eq!(page.entries[0].key, "Z");
        let stable = catalog.pool().transact(async |tx| list(tx,&record,&ns,&pin,None,1,NOW).await).await.unwrap();
        assert_eq!(stable.next_cursor,page.next_cursor);
        let token = page.next_cursor.as_deref();
        let next = catalog.pool().transact(async |tx| list(tx,&record,&ns,&pin,token,1,NOW+1).await).await.unwrap();
        assert_eq!(next.entries[0].key, "é");
        let mut other = ns.clone();
        other.collection.schema_version = "2".into();
        assert!(matches!(catalog.pool().transact(async |tx| list(tx,&record,&other,&pin,token,1,NOW).await).await,
            Err(Error::PluginHost(e)) if e.code == PluginHostErrorCode::InvalidInput));
        assert!(matches!(catalog.pool().transact(async |tx| list(tx,&record,&ns,&pin,token,1,NOW+CURSOR_LIFETIME_MS).await).await,
            Err(Error::PluginHost(e)) if e.code == PluginHostErrorCode::InvalidInput));
        let looked_up = catalog.pool().transact(async |tx| lookup_mutation(tx,&record,&ns,&pin,"Z","put-z",NOW,effect).await).await.unwrap();
        assert_eq!(looked_up, PluginDataMutationLookup::Committed(first.clone()));
        let expired = catalog.pool().transact(async |tx| lookup_mutation(
            tx, &record, &ns, &pin, "Z", "put-z", record.expires_at_ms, effect,
        ).await).await.unwrap();
        assert_eq!(expired, PluginDataMutationLookup::Expired);
        let orphan = db.client.execute(
            "INSERT INTO plugin_data_receipts SELECT workspace_id,'absent','orphan',namespace_json,
                fingerprint,'orphan-mutation',result_digest,result_json FROM plugin_data_receipts
             WHERE operation_key='put-z'", &[],
        ).await.unwrap_err();
        assert_eq!(orphan.code(), Some(&tokio_postgres::error::SqlState::FOREIGN_KEY_VIOLATION));
        for statement in [
            "DELETE FROM plugin_data_receipts WHERE operation_key='put-z'",
            "UPDATE plugin_data_receipts SET result_json=NULL WHERE operation_key='put-z'",
        ] {
            let error = db.client.execute(statement, &[]).await.unwrap_err();
            assert_eq!(error.code(), Some(&tokio_postgres::error::SqlState::RAISE_EXCEPTION));
        }
        let evidence = async || {
            let row = db.client.query_one(
                "SELECT namespace_json,fingerprint,mutation_id,result_digest,result_json
                 FROM plugin_data_receipts WHERE operation_key='put-z'", &[],
            ).await.unwrap();
            (
                row.get::<_, String>(0), row.get::<_, String>(1), row.get::<_, String>(2),
                row.get::<_, String>(3), row.get::<_, Option<String>>(4),
            )
        };
        let before = evidence().await;
        assert!(before.4.is_some());
        db.client.execute(
            "INSERT INTO plugin_effect_receipts(workspace_id,invocation_id,effect_key,fingerprint,
                admitted_at_ms,state,native_admission,response_status,response_headers,response_body)
             VALUES('w','invocation','effect',$1,$2,'completed',TRUE,200,'[]',convert_to('body','UTF8'))",
            &[&digest(&"effect").unwrap(), &NOW],
        ).await.unwrap();
        let expiry = record.expires_at_ms;
        // The ledger prune must redact both receipt bodies within the caller's transaction.
        catalog.pool().transact(async |tx| {
            let pruned = InvocationLedger::new(tx).await?.prune(WORKSPACE, expiry).await?;
            assert_eq!(pruned, 1);
            Ok(())
        }).await.unwrap();
        let mut redacted = before;
        redacted.4 = None;
        assert_eq!(evidence().await, redacted);
        let state = db.client.query_one(
            "SELECT state='expired' AND response_status IS NULL AND response_headers IS NULL
                     AND response_body IS NULL AND error_json IS NULL
             FROM plugin_effect_receipts WHERE effect_key='effect'", &[],
        ).await.unwrap();
        assert!(state.get::<_, bool>(0));
        let expired = load().await;
        assert!(expired.expired);
        assert_eq!(catalog.pool().transact(async |tx| {
            lookup_mutation(tx,&expired,&ns,&pin,"Z","put-z",expiry,effect).await
        }).await.unwrap(), PluginDataMutationLookup::Expired);
        for statement in [
            "UPDATE plugin_data_receipts SET result_json='{}' WHERE operation_key='put-z'",
            "DELETE FROM plugin_data_receipts WHERE operation_key='put-z'",
        ] {
            assert_eq!(db.client.execute(statement, &[]).await.unwrap_err().code(),
                Some(&tokio_postgres::error::SqlState::RAISE_EXCEPTION));
        }
        conflict(catalog.plugin_data_observe(WORKSPACE,INSTALLATION,&actor).await);
        let revoked = catalog.plugin_revoke(WORKSPACE, &actor, INSTALLATION, &PluginRevokeRequest {
            operation_key: "revoke".into(), expected_last_operation: "install".into(),
            artifact_digest: artifact.clone(), reason: "retiring test artifact".into(),
        }).await.unwrap();
        let uninstall = PluginUninstallRequest { operation_key: "uninstall".into(),
            expected_last_operation: revoked.operation_id.clone() };
        db.client.batch_execute("DELETE FROM plugin_references WHERE kind='config'").await.unwrap();
        assert!(matches!(catalog.plugin_uninstall(WORKSPACE,&actor,INSTALLATION,&uninstall).await,
            Err(Error::PluginCatalog(crate::plugin_catalog::PluginCatalogError::Referenced))));
        let gc_error = db.client.batch_execute("DELETE FROM plugin_artifacts").await.unwrap_err();
        assert_eq!(gc_error.code(), Some(&tokio_postgres::error::SqlState::FOREIGN_KEY_VIOLATION));
        db.client.execute(
            "INSERT INTO plugin_references VALUES('w','config','config-owner','i',$1)", &[&artifact],
        ).await.unwrap();
        assert!(matches!(update(&record,"Z","put-z",&put).await,
            Err(Error::PluginHost(e)) if e.code == PluginHostErrorCode::Denied));
        let snapshot = catalog.plugin_data_observe(WORKSPACE,INSTALLATION,&actor).await.unwrap();
        assert_eq!(snapshot.cell_count, 2);
        let mut stale = snapshot.clone();
        stale.installation_last_operation = "install".into();
        conflict(catalog.plugin_data_purge(WORKSPACE,INSTALLATION,&actor,"purge",&stale).await);
        let (a,b) = tokio::join!(
            catalog.plugin_data_purge(WORKSPACE, INSTALLATION, &actor, "purge", &snapshot),
            catalog.plugin_data_purge(WORKSPACE, INSTALLATION, &actor, "purge", &snapshot),
        );
        let receipt = a.unwrap();
        assert_eq!(receipt,b.unwrap());
        let retained = db.client.query_one(
            "SELECT (SELECT count(*) FROM plugin_data_cells), (SELECT count(*) FROM plugin_data_cursors),
                    (SELECT count(*) FROM plugin_references WHERE kind='data'),
                    (SELECT count(*) FROM plugin_references WHERE kind='config'),
                    (SELECT count(*) FROM plugin_data_receipts)", &[],
        ).await.unwrap();
        assert_eq!((0..5).map(|idx| retained.get::<_,i64>(idx)).collect::<Vec<_>>(), [0,0,0,1,3]);
        for statement in [
            "DELETE FROM plugin_data_purges WHERE operation_key='purge'",
            "UPDATE plugin_data_purges SET result_json='{}' WHERE operation_key='purge'",
        ] {
            let error = db.client.execute(statement, &[]).await.unwrap_err();
            assert_eq!(error.code(), Some(&tokio_postgres::error::SqlState::RAISE_EXCEPTION));
        }
        db.client.batch_execute("DELETE FROM plugin_references WHERE kind='config'").await.unwrap();
        assert!(catalog.plugin_uninstall(WORKSPACE,&actor,INSTALLATION,&uninstall).await.unwrap().installation.uninstalled);
        assert_eq!(catalog.plugin_data_purge(WORKSPACE,INSTALLATION,&actor,"purge",&snapshot).await.unwrap(),receipt);
        conflict(catalog.plugin_data_purge(WORKSPACE,INSTALLATION,&actor,"purge",&stale).await);
        let mut unauthorized = actor.clone();
        unauthorized.user_id = "different-user".into();
        assert!(matches!(catalog.plugin_data_purge(WORKSPACE,INSTALLATION,&unauthorized,"purge",&snapshot).await,
            Err(Error::WorkspacePermissionDenied(_))));
    }).await.unwrap();
}

#[tokio::test]
#[ignore = "requires the pinned PostgreSQL 17 distribution; run via nix shell .#postgresql-test"]
async fn plugin_data_v22_upgrade_preserves_management_and_rolls_back_late_ddl_failure() {
    let fixture = PgFixture::start().await;
    let config = fixture.config();
    let [Host::Unix(socket_dir)] = config.get_hosts() else {
        panic!("private Unix socket required")
    };
    let endpoint = || CatalogEndpoint {
        socket_dir,
        port: config.get_ports()[0],
        database: config.get_dbname().unwrap(),
        user: config.get_user().unwrap(),
        catalog_id: uuid::Uuid::from_u128(1),
    };
    drop(
        PostgresCatalog::open(endpoint(), OpenCatalog::InitializeEmpty)
            .await
            .unwrap(),
    );
    let db = PgSession::connect(&config).await.unwrap();
    db.client.batch_execute(
        "SET search_path=yoi_catalog;
         DROP TABLE plugin_data_cells,plugin_data_cursors,plugin_data_receipts,plugin_data_purges;
         DROP INDEX plugin_data_reference_installation;
         DROP TRIGGER plugin_data_receipt_expiry ON plugin_invocations;
         DROP FUNCTION plugin_data_receipt_expiry(),plugin_data_receipt_guard(),plugin_data_purge_guard();
         DROP TABLE plugin_effect_receipts,plugin_invocations;
         DROP FUNCTION plugin_invocation_guard(),plugin_effect_receipt_guard();
         UPDATE catalog_identity SET schema_version=22;
         INSERT INTO accounts VALUES ('owner','user','owner','Owner','1','1');
         INSERT INTO workspaces VALUES ('w','Workspace','active','1','1','owner');
         INSERT INTO plugin_operations VALUES ('w','install','actor','install','install',repeat('a',64),'{ \"legacy\": true }');
         CREATE INDEX plugin_data_cursor_expiry ON plugin_operations(operation_id);",
    ).await.unwrap();
    // The collision is deliberately on a secondary index, not an object presence
    // preflight check, so earlier CREATE TABLE statements must roll back.
    assert!(
        PostgresCatalog::open(endpoint(), OpenCatalog::Existing)
            .await
            .is_err()
    );
    let state = db
        .client
        .query_one(
            "SELECT schema_version,to_regclass('plugin_data_cells') IS NULL FROM catalog_identity",
            &[],
        )
        .await
        .unwrap();
    assert_eq!(
        (state.get::<_, i32>(0), state.get::<_, bool>(1)),
        (22, true)
    );
    db.client
        .batch_execute("DROP INDEX plugin_data_cursor_expiry")
        .await
        .unwrap();
    drop(
        PostgresCatalog::open(endpoint(), OpenCatalog::Existing)
            .await
            .unwrap(),
    );
    drop(
        PostgresCatalog::open(endpoint(), OpenCatalog::Existing)
            .await
            .unwrap(),
    );
    let state = db
        .client
        .query_one(
            "SELECT schema_version,result_json,(SELECT count(*) FROM plugin_data_purges)
         FROM catalog_identity CROSS JOIN plugin_operations WHERE operation_id='install'",
            &[],
        )
        .await
        .unwrap();
    assert_eq!(
        (
            state.get::<_, i32>(0),
            state.get::<_, String>(1),
            state.get::<_, i64>(2)
        ),
        (
            super::super::catalog::VERSION,
            "{ \"legacy\": true }".into(),
            0
        )
    );
}
