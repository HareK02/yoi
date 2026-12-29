//! Application history for the combined offline rehearsal. All package bytes
//! and effect results are fixtures; no Plugin, Flow, or publication is run.

use config_source::{ConfigContentType, ConfigTreeChange, VirtualPath};
use content_history::{Object, ObjectId};
use feature_permissions::WorkspaceId;
use flow::FlowSourceKind;
use rusqlite::{Connection, Transaction, params};
use server_api::{
    ConfigurationPublicationOutcome as Outcome, ConfigurationPublicationStage as Stage,
    PluginAddArtifactRequest, PluginConsumer, PluginDataCell, PluginDataCollection,
    PluginDataExpectation, PluginDataMutation, PluginHttpResponse, PluginInstallRequest,
    PluginOperationResponse, PluginRevokeRequest, PluginServiceLease, PluginServicePauseReason,
    PluginServiceRecoveryAction, PluginUninstallRequest,
};

use crate::{
    SqliteWorkspaceStore,
    config_adoption::{self, ConfigurationAdoptionRequest},
    config_publication::PublicationIdentity,
    config_source::{ConfigCommitRequest, MAIN_CONFIG_ENTRYPOINT},
    plugin_catalog::{PluginReference, PluginReferenceKind},
    plugin_data::{self, Namespace, PurgeReceipt, PurgeSnapshot},
    plugin_plan::{
        ConfigProvenance, HostExecutionIdentity, PlanPinState, PluginPinProjection, PluginSurface,
        ProfileProvenance, StoredPluginPlan, WorkerPluginExecutionPlan, WorkerPluginPin,
        WorkerPluginPlanInput,
    },
    plugin_receipt::{self as ledger, EffectAdmission},
    plugin_settings::tests::package_with_schema,
    store::ControlPlaneStore,
};

const WORKSPACE: &str = "workspace";
const RUNTIME: &str = "external";
const NOW: i64 = 100;
const RETENTION: i64 = 50;
const EFFECT_FINGERPRINT: &str =
    "sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
const CONFIG_TEXT: &str = "元の設定 material";

pub(super) fn seed(db: &rusqlite::Connection) {
    let source = std::path::Path::new(db.path().expect("file-backed rehearsal database"));
    // The source DB already lives in the synthetic Host's server data directory.
    // A retained Data holder requires those same Host bytes during admission.
    let blob_root = source.parent().unwrap().join("plugin-artifacts");
    let store = SqliteWorkspaceStore::open(source).unwrap();
    let (account, user): (String, String) = db
        .query_row(
            "SELECT account_id,user_id FROM users WHERE handle='rehearsal-admin'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    let actor = serde_json::to_string(&(&account, &user)).unwrap();
    let worker: String = db
        .query_row(
            "SELECT r.worker_id FROM worker_create_reservations r
             JOIN workspace_resource_keys k ON k.workspace_id=r.workspace_id
                AND k.resource_id=hex(r.runtime_id)||':'||hex(r.worker_id)
             WHERE r.workspace_id=?1 AND r.runtime_id=?2 AND r.allocation_key='done'
                AND r.state='created' AND k.resource_kind='worker' AND k.resource_key='W-1'",
            [WORKSPACE, RUNTIME],
            |row| row.get(0),
        )
        .unwrap();

    seed_configuration(db, &store, &account);
    seed_flows(&store);
    seed_plugins(db, &store, &blob_root, &actor, &account, &worker);
}

fn seed_configuration(db: &Connection, store: &SqliteWorkspaceStore, account: &str) {
    // Extend the base materialization with its existing evaluation contract.
    // Do not replace the already enrolled Subject or its policy.
    let current = store.configuration_current(WORKSPACE, account).unwrap();
    let schema = current.state.contract.schema_bundle.clone();
    let registry = worker::feature::permissions::builtin_permission_registry(
        WorkspaceId::parse(WORKSPACE).unwrap(),
    )
    .unwrap();
    let host = registry.host();
    let request = ConfigurationAdoptionRequest {
        operation_id: "adopt-original".into(),
        expected_head: current.history_head,
        expected_catalog_digest: config_adoption::catalog_digest(host).unwrap(),
        source: ConfigCommitRequest {
            base_digest: current.state.snapshot.digest,
            entrypoints: vec![VirtualPath::parse(MAIN_CONFIG_ENTRYPOINT).unwrap()],
            changes: vec![ConfigTreeChange::Create {
                path: VirtualPath::parse("fixture.txt").unwrap(),
                content: CONFIG_TEXT.into(),
                content_type: ConfigContentType::Text,
            }],
        },
    };
    let first = store
        .adopt_configuration(WORKSPACE, account, &request, schema.clone(), host)
        .unwrap();
    store
        .record_configuration_publication(
            &PublicationIdentity {
                request_fingerprint: config_adoption::request_fingerprint(
                    WORKSPACE, account, &request,
                )
                .unwrap(),
                receipt: first.clone(),
            },
            Stage::Dispatch,
            None,
            None,
            Outcome::Observed,
            None,
        )
        .unwrap();

    let mut follow = request.clone();
    follow.operation_id = "adopt-follow".into();
    follow.expected_head = Some(first.history_head.clone());
    follow
        .source
        .base_digest
        .clone_from(&first.state.snapshot.digest);
    follow.source.changes.clear();
    let latest = store
        .adopt_configuration(WORKSPACE, account, &follow, schema.clone(), host)
        .unwrap();
    assert_ne!(first.history_head, latest.history_head);
    assert_eq!(first.state.snapshot, latest.state.snapshot);
    assert_eq!(
        store
            .adopt_configuration(WORKSPACE, account, &request, schema, host)
            .unwrap(),
        first
    );

    // Preserve a prepared object that is owned but not reachable in the
    // second Workspace, as in the standalone configuration import fixture.
    let ObjectId::Blob(hash) = Object::Blob(CONFIG_TEXT.as_bytes().to_vec()).id() else {
        unreachable!()
    };
    db.execute(
        "INSERT INTO content_scopes(workspace,target) VALUES ('also-rehearsal','configuration')",
        [],
    )
    .unwrap();
    db.execute(
        "INSERT INTO content_scope_objects VALUES ('also-rehearsal','configuration',1,?1)",
        [hash.as_bytes().as_slice()],
    )
    .unwrap();
}

fn seed_flows(store: &SqliteWorkspaceStore) {
    const OLD: &str = r#"{
        schema_version = 1; name = "coder-review"; initial = "done";
        states = { done = { instructions = "既存"; terminal = true; }; };
    }"#;
    for (path, content, at) in [
        ("flows/coder-review.dcdl", OLD.to_owned(), "t3"),
        (
            "updated/coder-review.dcdl",
            OLD.replace("既存", "現行"),
            "t4",
        ),
    ] {
        store
            .put_flow_source_for_kind(WORKSPACE, FlowSourceKind::Workspace, path, &content, at)
            .unwrap();
    }
}

fn seed_plugins(
    db: &Connection,
    store: &SqliteWorkspaceStore,
    blob_root: &std::path::Path,
    actor: &str,
    account: &str,
    worker: &str,
) {
    let upload = |version| {
        store
            .plugin_upload(
                blob_root,
                WORKSPACE,
                actor,
                &package_with_schema(version, "{ mode = String; }"),
            )
            .unwrap()
            .upload_id
    };
    let original_upload = upload("0.1.0");
    let install = PluginInstallRequest {
        upload_id: original_upload.clone(),
        alias: "fixture".into(),
        operation_key: "install-from-sqlite".into(),
    };
    let installed = store.plugin_install(WORKSPACE, actor, &install).unwrap();
    let installation = &installed.installation.installation_id;
    let add = PluginAddArtifactRequest {
        upload_id: upload("0.2.0"),
        expected_last_operation: installed.operation_id.clone(),
        operation_key: "add-from-sqlite".into(),
    };
    let added = store
        .plugin_add_artifact(WORKSPACE, actor, installation, &add)
        .unwrap();
    let removal = PluginUninstallRequest {
        operation_key: "uninstall-from-sqlite".into(),
        expected_last_operation: added.operation_id.clone(),
    };
    let removed = store
        .plugin_uninstall(WORKSPACE, actor, installation, &removal)
        .unwrap();

    // This second installation is not removed: Data holder references survive
    // the artifact's revocation and would prevent uninstall.
    let data_install = store
        .plugin_install(
            WORKSPACE,
            actor,
            &PluginInstallRequest {
                upload_id: original_upload,
                alias: "fixture-data".into(),
                operation_key: "install-data-from-sqlite".into(),
            },
        )
        .unwrap();
    let data_installation = &data_install.installation.installation_id;
    let plan = retained_plan(db, &data_install, account, worker);
    let tx = db.unchecked_transaction().unwrap();
    let expired = begin_tool(&tx, &plan, data_installation, "old", NOW - 80);
    let active = begin_tool(&tx, &plan, data_installation, "active", NOW);
    assert_eq!(
        ledger::effect_admit(&tx, &expired, "old-key", EFFECT_FINGERPRINT, NOW - 75).unwrap(),
        EffectAdmission::Dispatch
    );
    seed_data(&tx, &data_install, &expired, &active, actor);
    ledger::cancel(&tx, WORKSPACE, &expired.invocation_id).unwrap();
    assert_eq!(ledger::prune(&tx, WORKSPACE, NOW).unwrap(), 1);
    for key in ["pending", "binary", "empty"] {
        assert_eq!(
            ledger::effect_admit(&tx, &active, key, EFFECT_FINGERPRINT, NOW).unwrap(),
            EffectAdmission::Dispatch
        );
    }
    for (key, body) in [("binary", vec![0, 255, 128]), ("empty", vec![])] {
        ledger::effect_complete(
            &tx,
            &active,
            key,
            EFFECT_FINGERPRINT,
            &Ok(PluginHttpResponse {
                status: 503,
                headers: vec![("x-r".into(), "a".into()), ("x-r".into(), "b".into())],
                body,
            }),
        )
        .unwrap();
    }
    seed_service(&tx, &plan, data_installation, actor);
    tx.commit().unwrap();

    let revoke = PluginRevokeRequest {
        artifact_digest: data_install.installation.artifacts[0]
            .artifact_digest
            .clone(),
        expected_last_operation: data_install.operation_id,
        operation_key: "revoke-from-sqlite".into(),
        reason: "synthetic retired artifact".into(),
    };
    let revoked = store
        .plugin_revoke(WORKSPACE, actor, data_installation, &revoke)
        .unwrap();
    db.execute_batch(
        "UPDATE plugin_uploads SET expires_at=0 WHERE workspace_id='workspace';
         UPDATE plugin_operations SET result_json=' ' || result_json || ' '
         WHERE workspace_id='workspace';",
    )
    .unwrap();

    // Assert replay after expiry/retirement returns original receipts, not
    // present-day catalog state or a new effect.
    assert_eq!(
        store.plugin_install(WORKSPACE, actor, &install).unwrap(),
        installed
    );
    assert_eq!(
        store
            .plugin_add_artifact(WORKSPACE, actor, installation, &add)
            .unwrap(),
        added
    );
    assert_eq!(
        store
            .plugin_uninstall(WORKSPACE, actor, installation, &removal)
            .unwrap(),
        removed
    );
    assert_eq!(
        store
            .plugin_revoke(WORKSPACE, actor, data_installation, &revoke)
            .unwrap(),
        revoked
    );
}

fn retained_plan(
    db: &Connection,
    installed: &PluginOperationResponse,
    account: &str,
    worker: &str,
) -> StoredPluginPlan {
    let pin = WorkerPluginPin::from_artifact(
        installed.installation.installation_id.clone(),
        installed.operation_id.clone(),
        &installed.installation.artifacts[0],
        PluginPinProjection {
            config: serde_json::json!({"mode": "fixture"}),
            surfaces: vec![PluginSurface::Tool],
            services: vec![],
            tools: vec!["example_echo".into()],
            grants: vec![],
            bindings: vec![],
        },
    )
    .unwrap();
    let plan = WorkerPluginExecutionPlan::canonicalize(WorkerPluginPlanInput {
        workspace_id: WORKSPACE.into(),
        config: ConfigProvenance {
            content_digest: plugin_data::digest(&"fixture configuration").unwrap(),
            toolchain_fingerprint: "toolchain".into(),
        },
        profile: ProfileProvenance {
            identity: "builtin:coder".into(),
            projection_digest: plugin_data::digest(&"fixture profile").unwrap(),
        },
        execution: HostExecutionIdentity {
            runtime_id: RUNTIME.into(),
            worker_id: worker.into(),
            principal_id: account.into(),
            delegation_id: None,
        },
        plugins: vec![pin],
    })
    .unwrap();
    let plan = StoredPluginPlan {
        plan_id: "plan".into(),
        fingerprint: plan.fingerprint().unwrap(),
        pin_state: PlanPinState::Released,
        plan,
    };
    db.execute(
        "INSERT INTO plugin_execution_plans VALUES (?1,?2,?3,'fixture-plan',?4,?5,'released')",
        params![
            WORKSPACE,
            plan.plan_id,
            account,
            plan.fingerprint,
            plan.plan.canonical_json().unwrap()
        ],
    )
    .unwrap();
    plan
}

fn begin_tool(
    tx: &Transaction<'_>,
    plan: &StoredPluginPlan,
    installation: &str,
    call: &str,
    at: i64,
) -> ledger::InvocationRecord {
    ledger::begin(
        tx,
        plan,
        installation,
        &PluginConsumer::ToolCall {
            tool_call_id: call.into(),
            tool_name: "example_echo".into(),
        },
        at,
        RETENTION,
    )
    .unwrap()
}

fn seed_data(
    tx: &Transaction<'_>,
    installed: &PluginOperationResponse,
    expired: &ledger::InvocationRecord,
    active: &ledger::InvocationRecord,
    actor: &str,
) {
    let artifact = &installed.installation.artifacts[0];
    let ns = Namespace {
        workspace_id: WORKSPACE.into(),
        installation_id: installed.installation.installation_id.clone(),
        ticket_id: "ticket".into(),
        collection: PluginDataCollection {
            collection: "fixture".into(),
            schema_id: "schema".into(),
            schema_version: "1".into(),
        },
    };
    let reference = PluginReference {
        kind: PluginReferenceKind::Data,
        owner: plugin_data::digest(&ns).unwrap(),
        installation_id: ns.installation_id.clone(),
        expected_last_operation: installed.operation_id.clone(),
        package_digest: artifact.package_digest.clone(),
        artifact_digest: artifact.artifact_digest.clone(),
    };
    let put = PluginDataMutation::Put {
        expected: PluginDataExpectation::NeverWritten,
        value_json: r#"{ "z": 1, "a": "履歴" }"#.into(),
    };
    let old = plugin_data::mutate(
        tx,
        expired,
        &ns,
        "a",
        "spent-operation",
        &put,
        &reference,
        NOW - 70,
    )
    .unwrap();
    let deleted = plugin_data::mutate(
        tx,
        active,
        &ns,
        "a",
        "delete-cell",
        &PluginDataMutation::Delete {
            expected_last_write: old.mutation_id,
        },
        &reference,
        NOW,
    )
    .unwrap();
    assert_eq!(
        plugin_data::get(tx, &ns, "a").unwrap(),
        PluginDataCell::Deleted {
            last_delete: deleted.mutation_id
        }
    );
    plugin_data::mutate(tx, active, &ns, "z", "put-cell", &put, &reference, NOW).unwrap();
    assert!(
        plugin_data::list(tx, &ns, None, 1, NOW)
            .unwrap()
            .next_cursor
            .is_some()
    );

    // Model a prior purge receipt independently of the later surviving cells.
    let prior = PurgeReceipt {
        purge_id: "old-purge".into(),
        observed: PurgeSnapshot {
            installation_last_operation: "prior-epoch".into(),
            cells_digest: plugin_data::digest(&"prior cells").unwrap(),
            cell_count: 9,
        },
    };
    let fingerprint =
        plugin_data::digest(&("ticket-data-purge", &ns.installation_id, &prior.observed)).unwrap();
    tx.execute(
        "INSERT INTO plugin_data_purges VALUES (?1,?2,'old-key',?3,?4,?5)",
        params![
            WORKSPACE,
            actor,
            ns.installation_id,
            fingerprint,
            plugin_data::encode(&prior).unwrap()
        ],
    )
    .unwrap();
}

fn seed_service(tx: &Transaction<'_>, plan: &StoredPluginPlan, installation: &str, actor: &str) {
    // Adapt the aggregate Service fixture: these offsets survive even though
    // the corresponding events do not. The next Ticket outbox ID is >= 131.
    let event_id = "a".repeat(32);
    let mut invocation = ledger::begin(
        tx,
        plan,
        installation,
        &PluginConsumer::Consumer {
            consumer_id: "retained".into(),
            event_id: event_id.clone(),
            export_name: "svc".into(),
        },
        NOW,
        240,
    )
    .unwrap();
    tx.execute(
        r#"INSERT INTO plugin_service_consumers
            (workspace_id,consumer_id,runtime_id,worker_id,installation_id,plan_id,service_name,
             subscriptions_json,cursor,drain_through,lease_token,lease_until_ms,pause_reason,
             current_sequence,current_event_id,invocation_id,attempt,next_attempt_ms,last_outcome_json)
            VALUES (?1,'retained',?2,?3,?4,?5,'svc','[ "changed" ]',120,130,
                'current',9223372036854775807,NULL,125,?6,?7,2,140,'{"version":99}')"#,
        params![WORKSPACE, RUNTIME, plan.plan.execution().worker_id, installation,
                plan.plan_id, event_id, invocation.invocation_id],
    )
    .unwrap();
    invocation.service_lease = Some(PluginServiceLease {
        consumer_id: "retained".into(),
        lease_token: "current".into(),
    });
    assert_eq!(
        ledger::effect_admit(
            tx,
            &invocation,
            "pending",
            &format!("sha256:{}", "d".repeat(64)),
            110
        )
        .unwrap(),
        EffectAdmission::Dispatch
    );
    tx.execute_batch(
        "UPDATE plugin_service_consumers SET pause_reason='indeterminate'
         WHERE workspace_id='workspace' AND consumer_id='retained';
         INSERT INTO plugin_service_retention VALUES ('workspace',118);
         INSERT INTO plugin_service_released_proofs (rowid,workspace_id,consumer_id,lease_token,released_at_ms)
            VALUES (3,'workspace','retained','prior-z',99), (7,'workspace','retained','prior-a',10);",
    )
    .unwrap();
    let reason = "retry the saved decision";
    let fingerprint = crate::plugin_service::recovery_fingerprint(
        "retained",
        PluginServicePauseReason::QueueFull,
        &PluginServiceRecoveryAction::Resume,
        actor,
        reason,
    )
    .unwrap();
    tx.execute(
        r#"INSERT INTO plugin_service_recovery_audit
           VALUES (?1,'old-audit','retained',?2,?3,?4,'{ "kind": "resume" }',77)"#,
        params![WORKSPACE, fingerprint, actor, reason],
    )
    .unwrap();
}
