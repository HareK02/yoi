//! Product Browser cleanup, real loopback Runtime retention, and signed parent
//! reads against a private PG catalog. Only the model is stubbed; the fixture
//! stops Workers but never deletes them. Run with the postgres_catalog_startup
//! target, pinned PostgreSQL, and a prebuilt validation yoi-server binary.

use super::*;
use protocol::WorkerLifecycleState;
use server_api::{
    BrowserCreateWorkerResponse, CleanupTargetKind, RuntimeCleanupExecutionResponse,
    RuntimeCleanupPlanResponse,
};
use tokio_postgres::Client as PgClient;
use worker_runtime::error::RuntimeError;

const SINGLETON: &str = "ordinary-retirement";
const FIRST: &str = "first-generation";

fn singleton_create(operation: &str) -> Value {
    let mut payload = account_create_payload(operation);
    payload["singleton_key"] = json!(SINGLETON);
    payload
}

async fn reply(request: RequestBuilder) -> (StatusCode, Value) {
    let response = request.send().await.unwrap();
    let status = response.status();
    let text = response.text().await.unwrap();
    let body = serde_json::from_str(&text).unwrap_or_else(|_| json!(text));
    (status, body)
}

#[track_caller]
fn body_at((actual, body): (StatusCode, Value), expected: StatusCode) -> Value {
    assert_eq!(actual, expected, "response: {body}");
    body
}

impl WorkerProduct {
    fn owner_token(&self) -> &str {
        self.owner["access_token"].as_str().unwrap()
    }

    fn create_worker(&self, payload: &Value) -> RequestBuilder {
        self.http
            .post(format!("{}/api/w/{}/workers", self.backend, self.workspace))
            .bearer_auth(self.owner_token())
            .json(payload)
    }

    fn runtime_url(&self, action: &str) -> String {
        format!(
            "{}/api/w/{}/runtimes/{RUNTIME_ID}/{action}",
            self.backend, self.workspace
        )
    }

    async fn cleanup_plan(&self) -> RuntimeCleanupPlanResponse {
        let body = body_at(
            reply(
                self.http
                    .get(self.runtime_url("cleanup-plan"))
                    .bearer_auth(self.owner_token()),
            )
            .await,
            StatusCode::OK,
        );
        let plan: RuntimeCleanupPlanResponse = serde_json::from_value(body).unwrap();
        assert_eq!(plan.workspace_id, self.workspace);
        assert_eq!(plan.runtime_id, RUNTIME_ID);
        assert!(!plan.digest.is_empty());
        plan
    }

    fn execute_cleanup(&self, payload: &Value) -> RequestBuilder {
        self.http
            .post(self.runtime_url("cleanup-executions"))
            .bearer_auth(self.owner_token())
            .json(payload)
    }

    fn parent_request(&self, worker_id: &str) -> RequestBuilder {
        let child_key = self.child["resource_key"].as_str().unwrap();
        let path = format!("/api/w/{}/tickets/{child_key}/parent", self.workspace);
        // Every probe uses a fresh JTI and the unchanged trusted Runtime key.
        // A replay or revoked Runtime binding would test a different boundary.
        let proof = RuntimeRequestSourceSigner::from_identity(&self.runtime_key)
            .issue(
                &self.backend,
                &self.workspace,
                Some(worker_id),
                WORKSPACE_REQUEST_PERMISSION,
                "GET",
                &path,
                b"",
                chrono::Utc::now().timestamp(),
                60,
            )
            .unwrap();
        self.http
            .get(format!("{}{path}", self.backend))
            .header(RUNTIME_REQUEST_SOURCE_PROOF_HEADER, proof)
    }

    async fn assert_parent(&self, worker_id: &str) {
        let body = body_at(reply(self.parent_request(worker_id)).await, StatusCode::OK);
        assert_eq!(body["ticket_id"], self.child["id"]);
        assert_eq!(body["parent"]["resource_key"], self.parent["resource_key"]);
        assert_eq!(body["observation"]["parent_ticket_id"], self.parent["id"]);
    }

    async fn stop_worker_for_cleanup(&self, worker_id: &str) {
        let worker_ref = self
            .runtime
            .list_workers()
            .unwrap()
            .into_iter()
            .find(|w| w.worker_id.to_string() == worker_id)
            .unwrap()
            .worker_ref;
        let runtime = self.runtime.clone();
        tokio::time::timeout(
            WAIT,
            tokio::task::spawn_blocking(move || {
                let ack = runtime.stop_worker(&worker_ref, None).unwrap();
                assert_eq!(ack.lifecycle, WorkerLifecycleState::Stopped);
                assert_eq!(
                    runtime.worker_detail(&worker_ref).unwrap().lifecycle,
                    WorkerLifecycleState::Stopped
                );
            }),
        )
        .await
        .unwrap()
        .unwrap();
    }

    async fn observe_launch(&self, db: &PgClient, operation: &str) -> Option<Value> {
        let account = self.owner["user"]["account_id"].as_str().unwrap();
        let operation = format!("human-worker:{account}:{operation}");
        // Keep non-NULL receipt contents as text: JSON `null` must not pass as SQL NULL.
        db.query_opt(
            "SELECT jsonb_build_object('worker',s.worker_id,'state',s.state,
              'generation',s.singleton_generation,'singleton',s.singleton_key,
              'registered',r.worker_id IS NOT NULL,'revoked',g.revoked,
              'receipt',l.completion_json::text)::text
             FROM yoi_catalog.worker_create_reservations s
             JOIN yoi_catalog.core_worker_launch_bindings l ON l.workspace_id=s.workspace_id
               AND l.operation_id=s.allocation_key AND l.runtime_id=s.runtime_id AND l.worker_id=s.worker_id
             JOIN yoi_catalog.core_worker_execution_grants g ON g.workspace_id=l.workspace_id
               AND g.grant_id=l.grant_id AND g.creation_operation_id=l.operation_id
               AND g.runtime_id=l.runtime_id AND g.worker_id=l.worker_id
             LEFT JOIN yoi_catalog.worker_registry r ON r.workspace_id=s.workspace_id
               AND r.runtime_id=s.runtime_id AND r.worker_id=s.worker_id
             WHERE s.workspace_id=$1 AND s.runtime_id=$2 AND s.allocation_key=$3",
            &[&self.workspace, &RUNTIME_ID, &operation],
        ).await.unwrap().map(|r| serde_json::from_str(r.get(0)).unwrap())
    }

    async fn singleton_owner(&self, db: &PgClient) -> (String, String, i64) {
        let row = db
            .query_one(
                "SELECT runtime_id,worker_id,generation FROM yoi_catalog.worker_singleton_owners
             WHERE workspace_id=$1 AND singleton_key=$2",
                &[&self.workspace, &SINGLETON],
            )
            .await
            .unwrap();
        (row.get(0), row.get(1), row.get(2))
    }

    async fn assert_catalog_counts(&self, reservations: i64, worker_keys: i64) {
        let row = self.db.query_one(
            "SELECT (SELECT count(*) FROM yoi_catalog.worker_create_reservations WHERE workspace_id=$1),
                    (SELECT count(*) FROM yoi_catalog.workspace_resource_keys
                     WHERE workspace_id=$1 AND resource_kind='worker')", &[&self.workspace],
        ).await.unwrap();
        assert_eq!(
            (row.get::<_, i64>(0), row.get::<_, i64>(1)),
            (reservations, worker_keys)
        );
    }
}

fn cleanup_selection(plan: &RuntimeCleanupPlanResponse, worker_id: &str, pinned: bool) -> Value {
    let target = plan
        .workers
        .iter()
        .find(|c| c.runtime_worker_id == worker_id)
        .unwrap_or_else(|| panic!("Worker {worker_id} missing from {plan:?}"));
    assert_eq!(target.runtime_id, RUNTIME_ID);
    assert_eq!(target.action, CleanupTargetKind::WorkerDelete);
    assert_eq!(target.pinned, pinned);
    assert_eq!(target.blocking_reason.is_some(), pinned);
    // Same body as SQLite. Neither dirty Workdir nor abandoned input is approved.
    json!({
        "expected_plan_digest":plan.digest,
        "worker_target_ids":[target.target_id],
        "workdir_target_ids":[],"confirm_dirty_discard_target_ids":[],
    })
}

async fn observe_cleanup_authority(db: &PgClient, workspace: &str, worker: &str) -> Value {
    let row = db
        .query_one(
            "SELECT jsonb_build_object('caller',b.caller_account_id,'grant',g.grant_json,
                 'reservation',s.state,'registered',r.worker_id IS NOT NULL,'revoked',g.revoked,
                 'removal',o.state)::text
             FROM yoi_catalog.core_worker_launch_bindings b
             JOIN yoi_catalog.worker_create_reservations s
               ON s.workspace_id=b.workspace_id AND s.allocation_key=b.operation_id
               AND (s.runtime_id,s.worker_id)=(b.runtime_id,b.worker_id)
             JOIN yoi_catalog.core_worker_execution_grants g
               ON g.workspace_id=b.workspace_id AND g.grant_id=b.grant_id
               AND (g.creation_operation_id,g.runtime_id,g.worker_id)=(b.operation_id,b.runtime_id,b.worker_id)
             LEFT JOIN yoi_catalog.worker_registry r
               ON (r.workspace_id,r.runtime_id,r.worker_id)=(b.workspace_id,b.runtime_id,b.worker_id)
             LEFT JOIN yoi_catalog.worker_removal_operations o
               ON (o.workspace_id,o.runtime_id,o.worker_id)=(b.workspace_id,b.runtime_id,b.worker_id)
             WHERE b.workspace_id=$1 AND b.runtime_id=$2 AND b.worker_id=$3",
            &[&workspace, &RUNTIME_ID, &worker],
        )
        .await
        .unwrap();
    serde_json::from_str(row.get(0)).unwrap()
}

impl IsolatedWorkerRuntime {
    /// Run inside the Body Start fixture after the real, signed assignment spawn.
    pub(crate) async fn assert_account_retirement_preserves_delegated_child(
        &self,
        db: &PgClient,
        http: &Client,
        backend: &str,
        workspace: &str,
        token: &str,
        child: &str,
    ) {
        let capture = observe_cleanup_authority(db, workspace, child).await;
        let child_grant: Value = serde_json::from_str(capture["grant"].as_str().unwrap()).unwrap();
        assert_eq!(child_grant["source"]["kind"], "delegation");
        assert!(capture["caller"].is_null());
        assert_eq!(capture["registered"], true);
        assert_eq!(capture["reservation"], "created");
        assert_eq!(capture["revoked"], 0);
        assert!(capture["removal"].is_null());
        let child_ref = self
            .runtime
            .list_workers()
            .unwrap()
            .into_iter()
            .find(|worker| worker.worker_id.to_string() == child)
            .unwrap()
            .worker_ref;
        let child_lifecycle = self.runtime.worker_detail(&child_ref).unwrap().lifecycle;

        let created: BrowserCreateWorkerResponse = serde_json::from_value(body_at(
            reply(
                http.post(format!("{backend}/api/w/{workspace}/workers"))
                    .bearer_auth(token)
                    .json(&account_create_payload(
                        "account-retirement-with-delegated-child",
                    )),
            )
            .await,
            StatusCode::OK,
        ))
        .unwrap();
        let account = created.worker_id.as_str();
        assert_eq!(created.runtime_id, RUNTIME_ID);
        assert_eq!(created.workspace_id, workspace);
        assert_ne!(account, child);
        let account_ref = self
            .runtime
            .list_workers()
            .unwrap()
            .into_iter()
            .find(|worker| worker.worker_id.to_string() == account)
            .unwrap()
            .worker_ref;
        let runtime = self.runtime.clone();
        let stop_ref = account_ref.clone();
        tokio::time::timeout(
            WAIT,
            tokio::task::spawn_blocking(move || {
                let ack = runtime.stop_worker(&stop_ref, None).unwrap();
                assert_eq!(ack.lifecycle, WorkerLifecycleState::Stopped);
            }),
        )
        .await
        .unwrap()
        .unwrap();

        let runtime_url = format!("{backend}/api/w/{workspace}/runtimes/{RUNTIME_ID}");
        let get_plan = || {
            http.get(format!("{runtime_url}/cleanup-plan"))
                .bearer_auth(token)
        };
        let plan: RuntimeCleanupPlanResponse =
            serde_json::from_value(body_at(reply(get_plan()).await, StatusCode::OK)).unwrap();
        assert_eq!(plan.workers.len(), 1, "{plan:?}");
        let selection = cleanup_selection(&plan, account, false);

        // Neither the absence of an account ID nor a `delegation` tag proves
        // exclusion. Corrupt only the grant payload, then restore the exact
        // preimage before executing the valid mixed plan.
        let store_child_grant = |encoded: String| async move {
            assert_eq!(
                db.execute(
                    "UPDATE yoi_catalog.core_worker_execution_grants SET grant_json=$4
                     WHERE workspace_id=$1 AND runtime_id=$2 AND worker_id=$3",
                    &[&workspace, &RUNTIME_ID, &child, &encoded],
                )
                .await
                .unwrap(),
                1
            );
        };
        let mut missing_source = child_grant.clone();
        missing_source.as_object_mut().unwrap().remove("source");
        let mut missing_ceiling = child_grant.clone();
        missing_ceiling["issuance_ceiling"] = Value::Null;
        let mut missing_account_issuer = child_grant;
        missing_account_issuer["source"] =
            json!({"kind":"account", "account_id":"unattributed-account"});
        for invalid_grant in [missing_source, missing_ceiling, missing_account_issuer] {
            store_child_grant(invalid_grant.to_string()).await;
            body_at(reply(get_plan()).await, StatusCode::INTERNAL_SERVER_ERROR);
        }
        store_child_grant(capture["grant"].as_str().unwrap().to_owned()).await;
        let execution: RuntimeCleanupExecutionResponse = serde_json::from_value(body_at(
            reply(
                http.post(format!("{runtime_url}/cleanup-executions"))
                    .bearer_auth(token)
                    .json(&selection),
            )
            .await,
            StatusCode::OK,
        ))
        .unwrap();
        let [result] = execution.results.as_slice() else {
            panic!("{execution:?}");
        };
        assert_eq!(
            result.target_id,
            selection["worker_target_ids"][0].as_str().unwrap()
        );
        assert_eq!(result.status, "deleted", "{execution:?}");
        assert!(matches!(
            self.runtime.worker_detail(&account_ref),
            Err(RuntimeError::WorkerNotFound { .. })
        ));
        let removed = observe_cleanup_authority(db, workspace, account).await;
        assert_eq!(removed["reservation"], "removed");
        assert_eq!(removed["registered"], false);
        assert_eq!(removed["revoked"], 1);
        assert_eq!(removed["removal"], "succeeded");
        assert_eq!(
            observe_cleanup_authority(db, workspace, child).await,
            capture
        );
        assert_eq!(
            self.runtime.worker_detail(&child_ref).unwrap().lifecycle,
            child_lifecycle
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn browser_retirement_fences_old_parent_before_singleton_replacement() {
    let f = WorkerProduct::start(true).await;
    let server = f.serve();
    assert_eq!(ready(&server, &f.http).await, f.backend);
    let first_request = singleton_create(FIRST);
    let first: BrowserCreateWorkerResponse = serde_json::from_value(body_at(
        reply(f.create_worker(&first_request)).await,
        StatusCode::OK,
    ))
    .unwrap();
    let old_id = first.worker_id.as_str();
    assert_ne!(first.worker.lifecycle, Some(WorkerLifecycleState::Stopped));
    let old_ref = f
        .runtime
        .list_workers()
        .unwrap()
        .into_iter()
        .next()
        .unwrap()
        .worker_ref;
    assert_eq!(old_ref.worker_id.to_string(), old_id);
    f.assert_parent(old_id).await;
    let live = json!({"worker":old_id,"state":"created","generation":1,"singleton":SINGLETON,
                     "registered":true,"revoked":0,"receipt":null});
    assert_eq!(f.observe_launch(&f.db, FIRST).await, Some(live.clone()));
    assert_eq!(
        f.singleton_owner(&f.db).await,
        (RUNTIME_ID.into(), old_id.into(), 1)
    );

    let pre_stop = cleanup_selection(&f.cleanup_plan().await, old_id, false);
    let idle_refusal = body_at(
        reply(f.execute_cleanup(&pre_stop)).await,
        StatusCode::BAD_REQUEST,
    );
    assert!(
        idle_refusal["diagnostics"]
            .as_array()
            .unwrap()
            .iter()
            .any(|d| d["code"] == "workspace_cleanup_worker_removal_rejected"
                && d["message"]
                    .as_str()
                    .is_some_and(|s| s.contains("worker_not_stopped"))),
        "{idle_refusal}"
    );
    assert_eq!(f.observe_launch(&f.db, FIRST).await, Some(live));
    f.stop_worker_for_cleanup(old_id).await;
    f.assert_parent(old_id).await; // Stop alone is not retirement or revocation.

    let replay: BrowserCreateWorkerResponse = serde_json::from_value(body_at(
        reply(f.create_worker(&first_request)).await,
        StatusCode::OK,
    ))
    .unwrap();
    assert_eq!(replay.worker_id, old_id);
    assert_eq!(replay.worker.worker_id, old_id);
    assert_eq!(replay.console_href, first.console_href);
    assert_eq!(replay.worker.lifecycle, Some(WorkerLifecycleState::Stopped));
    assert!(replay.diagnostics.is_empty(), "{:?}", replay.diagnostics);
    let workers = f.runtime.list_workers().unwrap();
    assert_eq!(workers.len(), 1, "{workers:?}");
    assert_eq!(workers[0].worker_id.to_string(), old_id);
    f.assert_catalog_counts(1, 1).await;

    // Change only the launch history. The current Runtime trust and the
    // registered Worker must still be usable for cleanup planning.
    let historical_binding = "synthetic-launch-history-binding";
    assert_eq!(
        f.db.execute(
            "UPDATE yoi_catalog.core_worker_launch_bindings AS l
             SET runtime_binding_id=$4
             FROM yoi_catalog.workspace_runtime_bindings AS b
             WHERE l.workspace_id=$1 AND l.runtime_id=$2 AND l.worker_id=$3
               AND b.workspace_id=l.workspace_id AND b.runtime_id=l.runtime_id
               AND b.revoked_at IS NULL AND b.binding_id<>$4 AND l.runtime_binding_id IS NULL",
            &[&f.workspace, &RUNTIME_ID, &old_id, &historical_binding],
        )
        .await
        .unwrap(),
        1
    );
    let after_binding_change =
        body_at(reply(f.create_worker(&first_request)).await, StatusCode::OK);
    assert_eq!(after_binding_change["worker_id"], old_id);
    assert_eq!(after_binding_change["console_href"], first.console_href);
    assert_eq!(
        after_binding_change["worker"]["lifecycle"],
        json!(WorkerLifecycleState::Stopped)
    );
    let selection = cleanup_selection(&f.cleanup_plan().await, old_id, false);
    let execution: RuntimeCleanupExecutionResponse = serde_json::from_value(body_at(
        reply(f.execute_cleanup(&selection)).await,
        StatusCode::OK,
    ))
    .unwrap();
    assert_eq!(execution.workspace_id, f.workspace);
    assert_eq!(execution.runtime_id, RUNTIME_ID);
    let [result] = execution.results.as_slice() else {
        panic!("{execution:?}");
    };
    assert_eq!(
        result.target_id,
        selection["worker_target_ids"][0].as_str().unwrap()
    );
    assert_eq!(result.action, Some(CleanupTargetKind::WorkerDelete));
    assert_eq!(result.status, "deleted", "{execution:?}");
    assert!(result.removal.is_none());
    assert!(matches!(
        f.runtime.worker_detail(&old_ref),
        Err(RuntimeError::WorkerNotFound { .. })
    ));
    // Crucially this happens BEFORE the next create, with a fresh proof under
    // exactly the same Runtime trust. The generation change cannot mask a gap.
    body_at(reply(f.parent_request(old_id)).await, StatusCode::FORBIDDEN);
    let retired = json!({"worker":old_id,"state":"removed","generation":1,"singleton":SINGLETON,
                        "registered":false,"revoked":1,"receipt":null});
    assert_eq!(f.observe_launch(&f.db, FIRST).await, Some(retired.clone()));
    assert_eq!(
        f.singleton_owner(&f.db).await,
        (RUNTIME_ID.into(), old_id.into(), 1)
    );
    f.assert_catalog_counts(1, 1).await;

    // Distinct control operation IDs, the same singleton, and concurrent sends.
    // Exact replay of one operation would instead return two 200s and one ID.
    let left = singleton_create("replacement-left");
    let right = singleton_create("replacement-right");
    let (a, b) = tokio::join!(
        reply(f.create_worker(&left)),
        reply(f.create_worker(&right))
    );
    let (winner, winner_op, loser_op) = match (a.0, b.0) {
        (StatusCode::OK, StatusCode::CONFLICT) => (a.1, "replacement-left", "replacement-right"),
        (StatusCode::CONFLICT, StatusCode::OK) => (b.1, "replacement-right", "replacement-left"),
        _ => panic!("expected one created and one occupied conflict; left={a:?}, right={b:?}"),
    };
    let new_id = winner["worker_id"].as_str().unwrap();
    assert_ne!(new_id, old_id);
    assert_eq!(winner["runtime_id"], RUNTIME_ID);
    assert_eq!(winner["workspace_id"], f.workspace);
    f.assert_parent(new_id).await;
    body_at(reply(f.parent_request(old_id)).await, StatusCode::FORBIDDEN);
    let workers = f.runtime.list_workers().unwrap();
    assert_eq!(workers.len(), 1, "{workers:?}");
    assert_eq!(workers[0].worker_id.to_string(), new_id);
    f.assert_catalog_counts(2, 2).await;

    server.shutdown().unwrap();
    let restarted = f.serve();
    assert_eq!(ready(&restarted, &f.http).await, f.backend);
    let pg_config = f.pg.config();
    let (independent, connection) = pg_config.connect(NoTls).await.unwrap();
    let driver = tokio::spawn(connection);
    independent
        .batch_execute("SET statement_timeout = '5s'")
        .await
        .unwrap();
    assert_eq!(f.observe_launch(&independent, FIRST).await, Some(retired));
    assert_eq!(
        f.observe_launch(&independent, winner_op).await,
        Some(json!({
            "worker":new_id,"state":"created","generation":2,"singleton":SINGLETON,
            "registered":true,"revoked":0,"receipt":null,
        }))
    );
    assert_eq!(f.observe_launch(&independent, loser_op).await, None);
    assert_eq!(
        f.singleton_owner(&independent).await,
        (RUNTIME_ID.into(), new_id.into(), 2)
    );
    let replay: BrowserCreateWorkerResponse = serde_json::from_value(body_at(
        reply(f.create_worker(&singleton_create(winner_op))).await,
        StatusCode::OK,
    ))
    .unwrap();
    assert_eq!(replay.worker_id, new_id);
    assert_eq!(replay.runtime_id, RUNTIME_ID);
    assert_eq!(replay.workspace_id, f.workspace);
    assert_eq!(
        replay.console_href,
        winner["console_href"].as_str().unwrap()
    );
    assert!(replay.diagnostics.is_empty(), "{:?}", replay.diagnostics);
    f.assert_parent(new_id).await;
    body_at(reply(f.parent_request(old_id)).await, StatusCode::FORBIDDEN);
    assert_eq!(f.runtime.list_workers().unwrap().len(), 1);
    drop(independent);
    driver.await.unwrap().unwrap();
    restarted.shutdown().unwrap();
    f.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn browser_cleanup_cannot_retire_a_pinned_singleton() {
    let f = WorkerProduct::start(true).await;
    let server = f.serve();
    assert_eq!(ready(&server, &f.http).await, f.backend);
    let created = body_at(
        reply(f.create_worker(&singleton_create(FIRST))).await,
        StatusCode::OK,
    );
    let id = created["worker_id"].as_str().unwrap();
    f.stop_worker_for_cleanup(id).await;
    // Negative-only retention fixture: no PG Browser pin writer in the base.
    // Nothing changes the reservation, singleton owner, grant, or Runtime.
    assert_eq!(
        f.db.execute(
            "UPDATE yoi_catalog.worker_registry SET retention_state='pinned'
         WHERE workspace_id=$1 AND runtime_id=$2 AND worker_id=$3",
            &[&f.workspace, &RUNTIME_ID, &id],
        )
        .await
        .unwrap(),
        1
    );
    let before = f.observe_launch(&f.db, FIRST).await.unwrap();
    let selection = cleanup_selection(&f.cleanup_plan().await, id, true);
    let blocked = body_at(
        reply(f.execute_cleanup(&selection)).await,
        StatusCode::CONFLICT,
    );
    assert!(
        blocked["diagnostics"]
            .as_array()
            .unwrap()
            .iter()
            .any(|d| d["code"] == "workspace_cleanup_worker_blocked"),
        "{blocked}"
    );
    assert!(blocked.get("results").is_none(), "{blocked}");
    body_at(
        reply(f.create_worker(&singleton_create("while-pinned"))).await,
        StatusCode::CONFLICT,
    );
    assert_eq!(f.observe_launch(&f.db, FIRST).await, Some(before));
    assert_eq!(
        f.singleton_owner(&f.db).await,
        (RUNTIME_ID.into(), id.into(), 1)
    );
    f.assert_parent(id).await;
    assert_eq!(
        f.runtime.list_workers().unwrap()[0].worker_id.to_string(),
        id
    );
    f.assert_catalog_counts(1, 1).await;
    server.shutdown().unwrap();
    f.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn unsupported_input_never_reserves_a_singleton() {
    let f = WorkerProduct::start(true).await;
    let server = f.serve();
    assert_eq!(ready(&server, &f.http).await, f.backend);
    let mut unsupported = singleton_create("unsupported-initial-input");
    unsupported["initial_submit"] = json!([{"kind":"text","content":"must not be dispatched"}]);
    let refusal = body_at(
        reply(f.create_worker(&unsupported)).await,
        StatusCode::BAD_REQUEST,
    );
    assert!(
        refusal.to_string().contains("without initial input"),
        "{refusal}"
    );
    assert!(f.runtime.list_workers().unwrap().is_empty());
    f.assert_catalog_counts(0, 0).await;
    let owners =
        f.db.query_one(
            "SELECT count(*) FROM yoi_catalog.worker_singleton_owners WHERE workspace_id=$1",
            &[&f.workspace],
        )
        .await
        .unwrap();
    assert_eq!(owners.get::<_, i64>(0), 0);
    server.shutdown().unwrap();
    f.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn unknown_create_cannot_dispatch_again_or_release_the_singleton() {
    let mut f = WorkerProduct::start(true).await;
    let server = f.serve();
    assert_eq!(ready(&server, &f.http).await, f.backend);
    // Cut only the fixture listener: the product cannot observe acceptance;
    // PostgreSQL and the Backend HTTP server are still online.
    f.stop_listener().await;
    let unknown = body_at(
        reply(f.create_worker(&singleton_create(FIRST))).await,
        StatusCode::BAD_GATEWAY,
    );
    assert_eq!(unknown["yoi_startup"]["operation"]["acceptance"], "unknown");
    let saved = f.observe_launch(&f.db, FIRST).await.unwrap();
    let id = saved["worker"].as_str().unwrap();
    assert_eq!(
        saved,
        json!({"worker":id,"state":"reserved","generation":1,"singleton":SINGLETON,
                            "registered":false,"revoked":0,"receipt":null})
    );
    // Restore only transport. Exact re-presentation must not execute create
    // now that the same Runtime can receive it. Compare the retained outcome.
    f.restart_listener().await;
    let duplicate = body_at(
        reply(f.create_worker(&singleton_create(FIRST))).await,
        StatusCode::BAD_GATEWAY,
    );
    assert_eq!(duplicate["yoi_startup"], unknown["yoi_startup"]);
    body_at(
        reply(f.create_worker(&singleton_create("while-unknown"))).await,
        StatusCode::CONFLICT,
    );
    assert_eq!(f.observe_launch(&f.db, FIRST).await, Some(saved.clone()));
    assert_eq!(
        f.singleton_owner(&f.db).await,
        (RUNTIME_ID.into(), id.into(), 1)
    );
    f.assert_catalog_counts(1, 0).await;
    assert!(f.runtime.list_workers().unwrap().is_empty());
    server.shutdown().unwrap();
    f.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn retirement_freeze_transport_failure_preserves_pre_claim_removal_across_restart() {
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    const LAUNCH: &str = "retirement-freeze-transport";
    let mut f = WorkerProduct::start(true).await;
    let server = f.serve();
    ready(&server, &f.http).await;
    let first = body_at(
        reply(f.create_worker(&singleton_create(LAUNCH))).await,
        StatusCode::OK,
    );
    let id = first["worker_id"].as_str().unwrap();
    f.stop_worker_for_cleanup(id).await;
    let launch = f.observe_launch(&f.db, LAUNCH).await.unwrap();
    let plan = f.cleanup_plan().await;
    let selection = cleanup_selection(&plan, id, false);
    assert!(plan.workers[0].removal_operation_id.is_none());

    // Pause the fresh admission INSERT after preflight. Disconnect the Runtime
    // before admission can commit, so the exact freeze cannot be confirmed.
    // This is not a missing receipt after a successful retention claim.
    f.db.batch_execute("BEGIN; LOCK TABLE yoi_catalog.worker_removal_operations IN SHARE MODE")
        .await
        .unwrap();
    let execute = tokio::spawn(reply(f.execute_cleanup(&selection)));
    tokio::time::timeout(Duration::from_secs(4), async {
        loop {
            let wait =
                f.db.query_one(
                    "SELECT EXISTS(SELECT 1 FROM pg_locks
                  WHERE relation='yoi_catalog.worker_removal_operations'::regclass
                    AND mode='RowExclusiveLock' AND NOT granted)",
                    &[],
                )
                .await
                .unwrap();
            if wait.get::<_, bool>(0) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("cleanup reached the fresh removal INSERT");
    f.stop_listener().await;
    f.db.batch_execute("COMMIT").await.unwrap();
    let response = body_at(execute.await.unwrap(), StatusCode::OK);
    let [item] = response["results"].as_array().unwrap().as_slice() else {
        panic!("expected one cleanup result: {response}");
    };
    assert_eq!(item["target_id"], selection["worker_target_ids"][0]);
    assert_eq!(item["status"], "unknown", "{response}");
    assert_eq!(
        item["message"],
        "worker_removal_outcome_unconfirmed: Runtime removal freeze outcome unconfirmed; this request did not dispatch retention."
    );

    let assert_preserved = async |f: &WorkerProduct| {
        let saved = f.db.query_one(
            "SELECT o.operation_id, o.state, o.dispatch_phase, o.completion_fingerprint,
                    o.blockers_json, NOT EXISTS (
                      SELECT 1 FROM yoi_catalog.worker_session_archives WHERE operation_id=o.operation_id
                      UNION ALL
                      SELECT 1 FROM yoi_catalog.worker_diagnostics_archives WHERE operation_id=o.operation_id
                      UNION ALL
                      SELECT 1 FROM yoi_catalog.worker_tombstones WHERE operation_id=o.operation_id
                      UNION ALL
                      SELECT 1 FROM yoi_catalog.worker_retention_audit_events WHERE operation_id=o.operation_id
                    )
             FROM yoi_catalog.worker_removal_operations o
             WHERE o.workspace_id=$1 AND o.runtime_id=$2 AND o.worker_id=$3",
            &[&f.workspace, &RUNTIME_ID, &id],
        ).await.unwrap();
        assert_eq!(saved.get::<_, &str>(1), "executing");
        assert_eq!(saved.get::<_, &str>(2), "initial_freeze");
        assert!(saved.get::<_, Option<String>>(3).is_none());
        assert_eq!(saved.get::<_, &str>(4), "[]");
        assert!(saved.get::<_, bool>(5), "unexpected retention or audit row");
        assert_eq!(
            f.observe_launch(&f.db, LAUNCH).await.as_ref(),
            Some(&launch)
        );
        assert_eq!(
            f.singleton_owner(&f.db).await,
            (RUNTIME_ID.into(), id.into(), 1)
        );
        let workers = f.runtime.list_workers().unwrap();
        let [worker] = workers.as_slice() else {
            panic!("expected the single stopped Worker: {workers:?}");
        };
        assert_eq!(worker.worker_id.to_string(), id);
        assert_eq!(
            f.runtime
                .worker_detail(&worker.worker_ref)
                .unwrap()
                .lifecycle,
            WorkerLifecycleState::Stopped
        );
        saved.get::<_, String>(0)
    };
    let operation = assert_preserved(&f).await;
    server.shutdown().unwrap();

    // Restore transport and restart the Server, but never resubmit cleanup.
    // Count and block any unexpected freeze or retention send from startup.
    let mutation_calls = Arc::new(AtomicUsize::new(0));
    let probe = mutation_calls.clone();
    f.restart_listener_with(move |router| {
        router.layer(axum::middleware::from_fn(
            move |request: axum::extract::Request, next: axum::middleware::Next| {
                let probe = probe.clone();
                async move {
                    use axum::response::IntoResponse;
                    let path = request.uri().path();
                    if request.method() == axum::http::Method::POST
                        && (path.ends_with("/retention/freeze")
                            || path.ends_with("/retention/execute"))
                    {
                        probe.fetch_add(1, Ordering::SeqCst);
                        return axum::http::StatusCode::SERVICE_UNAVAILABLE.into_response();
                    }
                    next.run(request).await
                }
            },
        ))
    })
    .await;
    let restarted = f.serve();
    ready(&restarted, &f.http).await;
    let retained = f.cleanup_plan().await;
    let [candidate] = retained.workers.as_slice() else {
        panic!("expected one retained cleanup candidate: {retained:?}");
    };
    assert_eq!(candidate.worker_id, id);
    assert_eq!(
        candidate.removal_operation_id.as_deref(),
        Some(operation.as_str())
    );
    assert_eq!(assert_preserved(&f).await, operation);
    f.assert_parent(id).await;
    restarted.shutdown().unwrap();
    f.stop_listener().await;
    assert_eq!(mutation_calls.load(Ordering::SeqCst), 0);
    f.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn runtime_retirement_without_catalog_commit_does_not_release_singleton() {
    let f = WorkerProduct::start(true).await;
    let server = f.serve();
    ready(&server, &f.http).await;
    let first = body_at(
        reply(f.create_worker(&singleton_create(FIRST))).await,
        StatusCode::OK,
    );
    let old_id = first["worker_id"].as_str().unwrap();
    f.stop_worker_for_cleanup(old_id).await;
    let plan = f.cleanup_plan().await;
    let selection = cleanup_selection(&plan, old_id, false);
    body_at(
        reply(
            f.http
                .post(f.runtime_url("cleanup-executions"))
                .json(&selection),
        )
        .await,
        StatusCode::UNAUTHORIZED,
    );
    f.db.batch_execute(
        "CREATE FUNCTION yoi_catalog.fixture_decline_removal_commit() RETURNS trigger LANGUAGE plpgsql
         AS $$ BEGIN RAISE EXCEPTION 'fixture failure after verified receipt'; END $$;
         CREATE TRIGGER fixture_decline_removal_commit BEFORE UPDATE OF state
         ON yoi_catalog.worker_removal_operations
         FOR EACH ROW WHEN (NEW.state='succeeded') EXECUTE FUNCTION yoi_catalog.fixture_decline_removal_commit();",
    ).await.unwrap();
    let response = body_at(reply(f.execute_cleanup(&selection)).await, StatusCode::OK);
    assert_eq!(response["results"][0]["status"], "unknown", "{response}");
    assert!(
        response["results"][0]["message"]
            .as_str()
            .unwrap()
            .contains("worker_removal_commit_unconfirmed")
    );
    assert!(f.runtime.list_workers().unwrap().is_empty());
    let pending =
        f.db.query_one(
            "SELECT operation_id,state,completion_fingerprint,
        (SELECT count(*) FROM yoi_catalog.worker_session_archives WHERE worker_id=$1),
        (SELECT count(*) FROM yoi_catalog.worker_tombstones WHERE worker_id=$1)
        FROM yoi_catalog.worker_removal_operations WHERE worker_id=$1",
            &[&old_id],
        )
        .await
        .unwrap();
    let operation: String = pending.get(0);
    assert_eq!(pending.get::<_, String>(1), "executing");
    assert!(pending.get::<_, Option<String>>(2).is_none());
    assert_eq!((pending.get::<_, i64>(3), pending.get::<_, i64>(4)), (0, 0));
    assert_eq!(
        f.observe_launch(&f.db, FIRST).await.unwrap()["state"],
        "created"
    );
    assert_eq!(f.singleton_owner(&f.db).await.2, 1);
    body_at(
        reply(f.create_worker(&singleton_create("blocked-successor"))).await,
        StatusCode::CONFLICT,
    );

    // Restart the Server; recover the saved operation via a newly verified plan.
    // Do not replay the unknown destructive request. With an operation ID the
    // existing cleanup route performs Runtime receipt reconciliation only.
    server.shutdown().unwrap();
    f.db.batch_execute(
        "DROP TRIGGER fixture_decline_removal_commit ON yoi_catalog.worker_removal_operations;
         DROP FUNCTION yoi_catalog.fixture_decline_removal_commit();",
    )
    .await
    .unwrap();
    let restarted = f.serve();
    ready(&restarted, &f.http).await;
    let retained = f.cleanup_plan().await;
    let candidate = retained
        .workers
        .iter()
        .find(|c| c.worker_id == old_id)
        .unwrap();
    assert_eq!(
        candidate.removal_operation_id.as_deref(),
        Some(operation.as_str())
    );
    let reconciled = body_at(
        reply(f.execute_cleanup(&cleanup_selection(&retained, old_id, false))).await,
        StatusCode::OK,
    );
    assert_eq!(
        reconciled["results"][0]["status"], "deleted",
        "{reconciled}"
    );
    body_at(reply(f.parent_request(old_id)).await, StatusCode::FORBIDDEN);
    let committed =
        f.db.query_one(
            "SELECT o.state,o.completion_fingerprint,a.archive_id,t.archive_id,e.event_kind
         FROM yoi_catalog.worker_removal_operations o
         JOIN yoi_catalog.worker_session_archives a USING (operation_id)
         JOIN yoi_catalog.worker_tombstones t USING (operation_id)
         JOIN yoi_catalog.worker_retention_audit_events e USING (operation_id)
         WHERE o.operation_id=$1 AND o.worker_id=$2",
            &[&operation, &old_id],
        )
        .await
        .unwrap();
    assert_eq!(committed.get::<_, String>(0), "succeeded");
    assert!(committed.get::<_, Option<String>>(1).is_some());
    assert_eq!(committed.get::<_, String>(2), committed.get::<_, String>(3));
    assert_eq!(committed.get::<_, String>(4), "worker_removed");
    assert_eq!(
        f.observe_launch(&f.db, FIRST).await.unwrap()["state"],
        "removed"
    );
    restarted.shutdown().unwrap();
    f.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn product_worker_drive_respects_issued_ceiling_retirement_and_restart() {
    let local = ProcessFixture::new("worker-drive-storage").unwrap();
    let root = local.root().canonicalize().unwrap();
    let f = WorkerProduct::start_with_drive(true, Some(&root)).await;
    let server = f.serve();
    assert_eq!(ready(&server, &f.http).await, f.backend);
    let mut payload = singleton_create(FIRST);
    payload["authorization"]["assignment"]["grants"] = json!([
        {"kind":"namespace","value":{"namespace":"ticket","keys":["ticket.relation.read"]}},
        {"kind":"namespace","value":{"namespace":"drive","keys":["drive.root","drive.create_text","drive.read_text","drive.request_status"]}}
    ]);
    let created = body_at(reply(f.create_worker(&payload)).await, StatusCode::OK);
    let worker = created["worker_id"].as_str().unwrap();
    assert!(
        f.runtime
            .list_workers()
            .unwrap()
            .iter()
            .any(|w| w.worker_id.to_string() == worker)
    );
    f.assert_parent(worker).await;
    let drive = format!("/api/w/{}/drive", f.workspace);
    let signed = |worker: &str, method: reqwest::Method, suffix: &str, body: Vec<u8>| {
        let path = format!("{drive}/{suffix}");
        let proof = RuntimeRequestSourceSigner::from_identity(&f.runtime_key)
            .issue(
                &f.backend,
                &f.workspace,
                Some(worker),
                WORKSPACE_REQUEST_PERMISSION,
                method.as_str(),
                &path,
                &body,
                chrono::Utc::now().timestamp(),
                60,
            )
            .unwrap();
        f.http
            .request(method, format!("{}{path}", f.backend))
            .header(RUNTIME_REQUEST_SOURCE_PROOF_HEADER, proof)
            .header("content-type", "application/json")
            .body(body)
    };
    use worker::feature::builtin::drive::backend::{DriveBackend, DriveError};
    use worker_runtime::worker_source::RuntimeOwnedWorkspaceClient;
    let client = |id: &str| {
        DriveBackend::new(std::sync::Arc::new(
            RuntimeOwnedWorkspaceClient::new(&f.workspace, &f.backend, RUNTIME_ID, id)
                .with_runtime_request_source(&f.runtime_key, &f.backend),
        ))
    };
    // Use the actual Drive client, including its signed /authorization/check
    // preflight; a direct HTTP mutation alone would miss that dependency.
    let backend = client(worker);
    let worker_root = backend.root().await.unwrap().entry;
    let mutate = |worker: &str, operation: Value| {
        signed(
            worker,
            reqwest::Method::POST,
            "mutate",
            serde_json::to_vec(&operation).unwrap(),
        )
    };
    let create = |id: &str| {
        json!({"request_id":id,"mutation":{
            "operation":"create_text","parent":worker_root,"name":format!("{id}.txt"),"content_type":"text/plain","text":"issued authority"
        }})
    };
    let saved = backend
        .mutate(serde_json::from_value(create("by-worker")).unwrap())
        .await
        .unwrap();
    let text = backend
        .read(&saved.entry.as_ref().unwrap().entry, 64)
        .await
        .unwrap();
    assert_eq!(text.text, "issued authority");
    let saved = serde_json::to_value(saved).unwrap();
    let entry = &saved["entry"]["entry"];
    body_at(
        reply(mutate(
            worker,
            json!({"request_id":"no-delete","mutation":{
                "operation":"delete","id":entry,"expected_mutation_id":"by-worker"
            }}),
        ))
        .await,
        StatusCode::FORBIDDEN,
    );
    let second = body_at(
        reply(f.create_worker(&account_create_payload("without-drive"))).await,
        StatusCode::OK,
    );
    let without = second["worker_id"].as_str().unwrap();
    assert!(matches!(
        client(without).root().await,
        Err(DriveError::Authorization { denied: true, .. })
    ));
    body_at(
        reply(signed(without, reqwest::Method::GET, "root", vec![]).bearer_auth(f.owner_token()))
            .await,
        StatusCode::FORBIDDEN,
    );
    server.shutdown().unwrap();
    let restarted = f.serve();
    assert_eq!(ready(&restarted, &f.http).await, f.backend);
    let receipt = body_at(
        reply(signed(
            worker,
            reqwest::Method::GET,
            "requests/by-worker",
            vec![],
        ))
        .await,
        StatusCode::OK,
    );
    assert_eq!(receipt["response"], saved);

    // Keep a separate live Worker for the trust revocation contrast: a
    // retired Worker would deny the use even with an active Runtime binding.
    payload["singleton_key"] = Value::Null;
    payload["control_operation_id"] = json!("with-drive-not-retired");
    let live = body_at(reply(f.create_worker(&payload)).await, StatusCode::OK);
    let live = live["worker_id"].as_str().unwrap();
    let revoke = || {
        f.http
            .delete(f.runtime_url("trust-key"))
            .bearer_auth(f.owner_token())
            .json(&json!({"expected_binding_id":"create-generation-1"}))
    };

    f.stop_worker_for_cleanup(worker).await;
    let attempt = cleanup_selection(&f.cleanup_plan().await, worker, false);
    let storage = root.join("server/feature-storage");
    let lease = fs::File::open(
        storage
            .join(".lifecycle")
            .join(format!("{}.lock", f.workspace)),
    )
    .unwrap();
    let local_db = rusqlite::Connection::open(
        storage
            .join(&f.workspace)
            .join("features/workspace-drive.sqlite"),
    )
    .unwrap();
    // Hold the native writer with an independent connection. Observe that the
    // actual signed HTTP write is pending with the scope lease, rather than
    // manufacturing a Drive caller's lease in the test.
    local_db.execute_batch("BEGIN IMMEDIATE").unwrap();
    let in_flight = tokio::spawn(mutate(live, create("while-trust-active")).send());
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        loop {
            match lease.try_lock() {
                Ok(()) => lease.unlock().unwrap(),
                Err(fs::TryLockError::WouldBlock) if !in_flight.is_finished() => break,
                Err(error) => panic!("Drive lifecycle lease: {error}"),
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("signed Drive mutation reached the lifecycle lease");
    let ((status, body), revoked) =
        tokio::join!(reply(f.execute_cleanup(&attempt)), reply(revoke()));
    if status.is_success() {
        assert_ne!(body["results"][0]["status"], "deleted", "{body}");
    }
    assert!(
        f.runtime
            .list_workers()
            .unwrap()
            .iter()
            .any(|w| w.worker_id.to_string() == worker)
    );
    body_at(revoked, StatusCode::SERVICE_UNAVAILABLE);
    assert!(!in_flight.is_finished());
    assert_eq!(
        local_db
            .query_row(
                "SELECT count(*) FROM drive_receipts WHERE request_id='while-trust-active'",
                [],
                |row| row.get::<_, i64>(0)
            )
            .unwrap(),
        0
    );
    assert_eq!(f.db.query_one("SELECT count(*) FROM yoi_catalog.worker_removal_operations WHERE workspace_id=$1 AND worker_id=$2", &[&f.workspace,&worker]).await.unwrap().get::<_, i64>(0), 0);
    local_db.execute_batch("ROLLBACK").unwrap();
    let published = in_flight.await.unwrap().unwrap();
    assert_eq!(
        published.status(),
        StatusCode::OK,
        "{}",
        published.text().await.unwrap()
    );
    drop(local_db);
    let plan = cleanup_selection(&f.cleanup_plan().await, worker, false);
    let removed = body_at(reply(f.execute_cleanup(&plan)).await, StatusCode::OK);
    assert_eq!(removed["results"][0]["status"], "deleted", "{removed}");
    body_at(
        reply(mutate(worker, create("after-retirement"))).await,
        StatusCode::FORBIDDEN,
    );
    body_at(reply(revoke()).await, StatusCode::OK);
    body_at(
        reply(mutate(live, create("after-trust-revoke"))).await,
        StatusCode::UNAUTHORIZED,
    );
    for id in ["after-retirement", "after-trust-revoke"] {
        let refused = body_at(
            reply(
                f.http
                    .get(format!("{}{drive}/requests/{id}", f.backend))
                    .bearer_auth(f.owner_token()),
            )
            .await,
            StatusCode::OK,
        );
        assert_eq!(refused["state"], "uncommitted");
    }
    let node = entry["node_id"].as_str().unwrap();
    let retained = body_at(
        reply(
            f.http
                .get(format!(
                    "{}{drive}/read-text?entry_workspace_id={}&id={node}",
                    f.backend, f.workspace
                ))
                .bearer_auth(f.owner_token()),
        )
        .await,
        StatusCode::OK,
    );
    assert_eq!(retained["text"], "issued authority");
    restarted.shutdown().unwrap();
    f.finish().await;
    local.cleanup().unwrap();
}
