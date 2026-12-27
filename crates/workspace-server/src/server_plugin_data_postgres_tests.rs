//! Real PostgreSQL below the authoritative callback, with fixture admission.
//! The shared Worker/invocation helper and the signed route are not mocked in
//! production and are deliberately not exercised by these adapter assertions.

use super::*;
use crate::{
    plugin_plan::{
        ConfigProvenance, HostExecutionIdentity, PlanPinState, PluginGrant, PluginPinProjection,
        PluginSurface, ProfileProvenance, StoredPluginPlan, WorkerPluginExecutionPlan,
        WorkerPluginPin, WorkerPluginPlanInput,
    },
    worker_source::{CatalogEndpoint, OpenCatalog, PgFixture},
};
use tokio_postgres::{Client, NoTls, config::Host};

const W: &str = "data-host";
const T: &str = "exact-ticket";
const I: &str = "install";

fn address() -> PluginDataAddress {
    PluginDataAddress {
        collection: PluginDataCollection {
            collection: "notes".into(),
            schema_id: "note".into(),
            schema_version: "1".into(),
        },
        key: "k".into(),
    }
}

fn admission(
    artifact: &PluginArtifact,
    record: &InvocationRecord,
    write: bool,
) -> policy::AdmittedPluginOperation {
    let mut grants = vec![
        PluginGrant::TicketRead,
        PluginGrant::TicketDataRead {
            collection: "notes".into(),
            schema_id: "note".into(),
            schema_version: "1".into(),
        },
    ];
    if write {
        grants.push(PluginGrant::TicketDataWrite {
            collection: "notes".into(),
            schema_id: "note".into(),
            schema_version: "1".into(),
        });
    }
    let pin = WorkerPluginPin::from_artifact(
        I.into(),
        "install-op".into(),
        artifact,
        PluginPinProjection {
            config: serde_json::json!({}),
            surfaces: vec![PluginSurface::Tool],
            tools: vec!["ticket_test".into()],
            services: vec![],
            grants,
            bindings: vec![],
        },
    )
    .unwrap();
    let plan = WorkerPluginExecutionPlan::canonicalize(WorkerPluginPlanInput {
        workspace_id: W.into(),
        config: ConfigProvenance {
            content_digest: artifact.artifact_digest.clone(),
            toolchain_fingerprint: "fixture".into(),
        },
        profile: ProfileProvenance {
            identity: "fixture".into(),
            projection_digest: artifact.artifact_digest.clone(),
        },
        execution: record.execution.clone(),
        plugins: vec![pin.clone()],
    })
    .unwrap();
    policy::AdmittedPluginOperation {
        plan: StoredPluginPlan {
            plan_id: record.plan_id.clone(),
            fingerprint: plan.fingerprint().unwrap(),
            pin_state: PlanPinState::Active,
            plan,
        },
        pin,
        binding: None,
        data_collections: artifact.data_collections.clone(),
        services: vec![],
    }
}

async fn settle(
    db: &mut Client,
    record: &InvocationRecord,
    admitted: &policy::AdmittedPluginOperation,
    action: Action,
) -> crate::Result<PluginHostResponse> {
    let tx = db.transaction().await.unwrap();
    let outcome = apply(&tx, record.clone(), admitted.clone(), T.into(), action).await?;
    tx.commit().await.unwrap();
    Ok(outcome)
}

fn expect_error(result: crate::Result<PluginHostResponse>, expected: PluginHostErrorCode) {
    assert!(matches!(result, Err(Error::PluginHost(e)) if e.code == expected));
}

#[tokio::test]
#[ignore = "requires the private PostgreSQL 17 fixture"]
async fn postgres_toolcall_data_host_adapter_preserves_authorized_replay_and_cancel() {
    let fixture = PgFixture::start().await;
    let config = fixture.config();
    let [Host::Unix(socket_dir)] = config.get_hosts() else {
        panic!("private socket required")
    };
    let _catalog = PostgresCatalog::open(
        CatalogEndpoint {
            socket_dir,
            port: config.get_ports()[0],
            database: config.get_dbname().unwrap(),
            user: config.get_user().unwrap(),
            catalog_id: uuid::Uuid::from_u128(1),
        },
        OpenCatalog::InitializeEmpty,
    )
    .await
    .unwrap();
    let (mut db, connection) = config.connect(NoTls).await.unwrap();
    let connection = tokio::spawn(connection);
    db.batch_execute(
        "SET search_path = yoi_catalog;
         INSERT INTO accounts VALUES ('owner','user','owner','Owner','1','1');
         INSERT INTO workspaces VALUES ('data-host','Workspace','active','1','1','owner');
         INSERT INTO typed_tickets(workspace_id,ticket_id,slug,title,status,kind,priority,workflow_state,workflow_state_explicit)
           VALUES ('data-host','exact-ticket','ticket-slug','Title','open','task','P2','open',true);
         INSERT INTO typed_ticket_events(workspace_id,ticket_id,event_index,event_ref,kind,body)
           VALUES ('data-host','exact-ticket',-1,'initial','comment','Initial'),
                  ('data-host','exact-ticket',0,'private','comment','Not part of the projection');",
    ).await.unwrap();
    use manifest::plugin::{self, PluginPackageLimits, PluginSourceKind};
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("plugin.toml"),
        include_str!("../../plugin-runtime/tests/ticket-guest/plugin.toml"),
    )
    .unwrap();
    std::fs::write(
        dir.path().join("plugin.component.wasm"),
        include_bytes!("../../plugin-pdk/tests/fixtures/ticket-tool-v2.component.wasm"),
    )
    .unwrap();
    let limits = PluginPackageLimits::default();
    let pkg =
        plugin::read_plugin_directory(dir.path(), PluginSourceKind::Explicit, &limits).unwrap();
    let bytes = plugin::pack_plugin_package(&pkg, &limits).unwrap().bytes;
    let (artifact, _) = crate::plugin_catalog::prepare_upload(&bytes).unwrap();
    db.execute(
        "INSERT INTO plugin_installations VALUES ($1,$2,'alias',$3,'install-op',false)",
        &[&W, &I, &artifact.package_id],
    )
    .await
    .unwrap();
    db.execute("INSERT INTO plugin_artifacts(workspace_id,installation_id,artifact_digest,package_digest,version,artifact_size,metadata_json)
         VALUES($1,$2,$3,$4,$5,$6,$7)", &[&W,&I,&artifact.artifact_digest,&artifact.package_digest,&artifact.version,
             &i64::from(artifact.artifact_size),&serde_json::to_string(&artifact).unwrap()]).await.unwrap();
    let mut record = InvocationRecord {
        invocation_id: "test-invocation".into(),
        workspace_id: W.into(),
        plan_id: "plan".into(),
        installation_id: I.into(),
        execution: HostExecutionIdentity {
            runtime_id: "runtime".into(),
            worker_id: "worker".into(),
            principal_id: "principal".into(),
            delegation_id: None,
        },
        consumer: PluginConsumer::ToolCall {
            tool_call_id: "call".into(),
            tool_name: "ticket_test".into(),
        },
        expires_at_ms: now_ms() + 300_000,
        cancelled: false,
        expired: false,
        service_lease: None,
    };
    let rw = admission(&artifact, &record, true);
    let ro = admission(&artifact, &record, false);
    db.execute(
        "INSERT INTO plugin_execution_plans VALUES ($1,$2,'fixture','prepare',$3,$4,'active')",
        &[
            &W,
            &rw.plan.plan_id,
            &rw.plan.fingerprint,
            &rw.plan.plan.canonical_json().unwrap(),
        ],
    )
    .await
    .unwrap();
    let tx = db.transaction().await.unwrap();
    record = crate::plugin_receipt::postgres::InvocationLedger::new(&tx)
        .await
        .unwrap()
        .begin(&rw.plan, I, &record.consumer, now_ms(), 300_000)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    let put = |op: &str, value: &str| {
        Action::Mutate(
            address(),
            op.into(),
            PluginDataMutation::Put {
                expected: PluginDataExpectation::NeverWritten,
                value_json: value.into(),
            },
        )
    };
    let lookup = || Action::Lookup(address(), "write".into());
    let get = || Action::Get(address());
    let PluginHostResponse::TicketRead { snapshot } =
        settle(&mut db, &record, &rw, Action::Read).await.unwrap()
    else {
        panic!("expected Ticket snapshot")
    };
    assert_eq!(snapshot.body, "Initial");
    assert_eq!(
        snapshot.content_digest,
        ticket::ticket_content_digest_for_parts(T, "Title", "Initial", &[])
    );
    expect_error(
        settle(&mut db, &record, &rw, put("bad", "42")).await,
        PluginHostErrorCode::InvalidInput,
    );
    let PluginHostResponse::DataMutated { receipt } =
        settle(&mut db, &record, &rw, put("write", r#""ok""#))
            .await
            .unwrap()
    else {
        panic!("expected write receipt")
    };
    let delete = Action::Mutate(
        address(),
        "delete".into(),
        PluginDataMutation::Delete {
            expected_last_write: receipt.mutation_id.clone(),
        },
    );
    let PluginHostResponse::DataMutated { receipt: removed } =
        settle(&mut db, &record, &rw, delete).await.unwrap()
    else {
        panic!("expected delete receipt")
    };
    expect_error(
        settle(&mut db, &record, &ro, lookup()).await,
        PluginHostErrorCode::NotFound,
    );
    let PluginHostResponse::DataMutated { receipt: replay } =
        settle(&mut db, &record, &rw, put("write", r#""ok""#))
            .await
            .unwrap()
    else {
        panic!("expected replay")
    };
    assert_eq!(replay, receipt);
    expect_error(
        settle(&mut db, &record, &rw, put("stale-cas", r#""ok""#)).await,
        PluginHostErrorCode::Conflict,
    );
    assert!(
        matches!(settle(&mut db,&record,&rw,get()).await.unwrap(), PluginHostResponse::DataCell {
        cell: PluginDataCell::Deleted { last_delete } } if last_delete == removed.mutation_id)
    );
    record.expires_at_ms = 0;
    assert!(matches!(
        settle(&mut db, &record, &rw, lookup()).await.unwrap(),
        PluginHostResponse::DataMutationLookup {
            outcome: PluginDataMutationLookup::Expired
        }
    ));
    expect_error(
        settle(&mut db, &record, &rw, get()).await,
        PluginHostErrorCode::ReceiptExpired,
    );
    record.cancelled = true;
    expect_error(
        settle(&mut db, &record, &rw, lookup()).await,
        PluginHostErrorCode::Cancelled,
    );
    drop(db);
    connection.await.unwrap().unwrap();
}
