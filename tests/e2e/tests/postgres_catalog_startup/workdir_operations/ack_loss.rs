//! Fault only the delivery of a successful Runtime replacement, not its execution.

use super::*;
use axum::{
    body::{Body, Bytes},
    extract::{Request, State},
    http::{Method, header},
    middleware::{self, Next},
    response::Response,
};
use std::sync::atomic::{AtomicUsize, Ordering};
use worker_runtime::{catalog::LogicalWorkdirAttachment, identity::WorkerRef};

#[derive(Clone)]
struct LostAcknowledgement(Arc<LossProbe>);

struct LossProbe {
    target: String,
    replacements: AtomicUsize,
    dropped_successes: AtomicUsize,
}

impl LostAcknowledgement {
    async fn install(fixture: &mut WorkerProduct, worker: &WorkerRef) -> Self {
        let probe = Self(Arc::new(LossProbe {
            target: worker.worker_id.to_string(),
            replacements: AtomicUsize::new(0),
            dropped_successes: AtomicUsize::new(0),
        }));
        fixture.stop_listener().await;
        fixture
            .restart_listener_with(|app| {
                app.layer(middleware::from_fn_with_state(probe.clone(), drop_ack))
            })
            .await;
        probe
    }

    fn assert_one_attempt(&self) {
        assert_eq!(self.0.dropped_successes.load(Ordering::SeqCst), 1);
        assert_eq!(
            self.0.replacements.load(Ordering::SeqCst),
            1,
            "no repeat or inverse replacement is authorized by a lost response"
        );
    }
}

async fn drop_ack(
    State(probe): State<LostAcknowledgement>,
    request: Request,
    next: Next,
) -> Response {
    let mut drop_success = false;
    if request.method() == Method::POST
        && let Some(worker) = request
            .uri()
            .path()
            .strip_prefix("/v1/workers/")
            .and_then(|path| path.strip_suffix("/workdir-attachments"))
            .filter(|worker| !worker.contains('/'))
    {
        let index = probe.0.replacements.fetch_add(1, Ordering::SeqCst);
        drop_success = index == 0 && worker == probe.0.target;
    }
    let response = next.run(request).await;
    if !drop_success || response.status() != StatusCode::OK {
        return response;
    }
    // The original signed request and authentication reach the real Runtime
    // exactly once. Never fabricate a Runtime refusal or an Unknown response.
    // Abort its successful HTTP response body before any result can be decoded.
    let (mut parts, _accepted_body) = response.into_parts();
    parts.headers.remove(header::CONTENT_LENGTH);
    probe.0.dropped_successes.fetch_add(1, Ordering::SeqCst);
    let interrupted = futures::stream::once(async {
        Err::<Bytes, _>(std::io::Error::other(
            "fixture lost Runtime acknowledgement",
        ))
    });
    Response::from_parts(parts, Body::from_stream(interrupted))
}

fn grants() -> Value {
    json!([
        {"kind":"namespace","value":{"namespace":"filesystem","keys":["filesystem.read"]}},
        {"kind":"namespace","value":{"namespace":"workdir","keys":[
            "workdir.read", "workdir.attach", "workdir.detach",
            "workdir.attachment.read", "workdir.attachment.list"
        ]}}
    ])
}

fn assert_unconfirmed(result: (bool, String, Option<String>), operation: &str) {
    let (error, summary, content) = result;
    assert!(
        error,
        "lost {operation} response reported success: {summary}"
    );
    let report: Value = serde_json::from_str(content.as_deref().unwrap_or_default())
        .unwrap_or_else(|e| panic!("untyped {operation} failure: {e}: {summary}: {content:?}"));
    assert_eq!(report["boundary"], "observation", "{report}");
    assert_eq!(
        report["failure"]["reason"], "workdir_attachment_runtime_result_unavailable",
        "{report}"
    );
    assert_eq!(
        report["failure"]["details"]["operation"], operation,
        "{report}"
    );
    assert_eq!(report["result"]["mutation"], "not_reported", "{report}");
    assert_eq!(report["result"]["related_failures"], json!([]), "{report}");
}

async fn inventory_owner(fixture: &WorkerProduct, base: &str, id: &str) -> Value {
    let observed = response_json(
        fixture
            .http
            .get(format!("{base}/working-directories/{id}"))
            .bearer_auth(fixture_owner(fixture)),
        StatusCode::OK,
        "read occupancy without replaying the mutation",
    )
    .await;
    observed["item"]["occupied_by"].clone()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn lost_attach_ack_preserves_connection_and_single_occupancy() {
    let (mut fixture, model, _, base) = workdir_tool_fixture().await;
    let server = fixture.serve();
    assert_eq!(ready(&server, &fixture.http).await, fixture.backend);
    let id = create_tool_workdir(&fixture, &base).await;
    let worker = launch_tool_worker(
        &fixture,
        &base,
        "lost-attach-owner",
        "builtin:orchestrator",
        None,
        grants(),
    )
    .await;
    let competitor = launch_tool_worker(
        &fixture,
        &base,
        "lost-attach-competitor",
        "builtin:orchestrator",
        None,
        grants(),
    )
    .await;
    assert!(inventory_owner(&fixture, &base, &id).await.is_null());
    assert!(
        fixture
            .runtime
            .worker_detail(&worker)
            .unwrap()
            .workdir_attachments
            .is_empty()
    );

    let loss = LostAcknowledgement::install(&mut fixture, &worker).await;
    let args = || json!({"alias":"checkout", "working_directory_id":id});
    assert_unconfirmed(
        model
            .invoke(
                &fixture,
                &worker,
                "drop-real-attach-response",
                "WorkdirAttach",
                args(),
            )
            .await,
        "attach",
    );
    loss.assert_one_attempt();

    let worker_id = worker.worker_id.to_string();
    let connection = worker_workdir_connection(&fixture, &id, &worker_id).await;
    // Worker detail's `workdir_attachments` describes Runtime-local bindings.
    // This request saved a Workspace logical attachment; the Worker tool got
    // no receipt to open its local route. Use the existing logical observer.
    let observed = fixture
        .runtime
        .observe_worker_workdir_attachments(
            &worker,
            vec![LogicalWorkdirAttachment {
                alias: workdir::WorkdirAttachmentAlias::new("checkout").unwrap(),
                working_directory_id: id.clone(),
                capabilities: workdir::WorkdirSessionCapabilities::ALL,
            }],
        )
        .unwrap();
    assert_eq!(serde_json::to_value(observed).unwrap(), "matching");
    let owner = inventory_owner(&fixture, &base, &id).await;
    assert_eq!(owner["worker_id"], worker_id);
    assert_eq!(owner["runtime_id"], RUNTIME_ID);

    // A different Worker makes an independent competing request, not a retry
    // or inverse for the uncertain mutation. It must stop before Runtime sync.
    let (error, summary, content) = model
        .invoke(
            &fixture,
            &competitor,
            "occupied-after-lost-attach",
            "WorkdirAttach",
            args(),
        )
        .await;
    assert!(error, "competitor acquired an occupied Workdir: {summary}");
    let report: Value = serde_json::from_str(content.as_deref().unwrap_or_default()).unwrap();
    assert_eq!(report["failure"]["reason"], "workdir_occupied", "{report}");
    assert_eq!(
        worker_workdir_connection(&fixture, &id, &worker_id).await,
        connection
    );
    let competitor_observed = fixture
        .runtime
        .observe_worker_workdir_attachments(&competitor, Vec::new())
        .unwrap();
    assert_eq!(
        serde_json::to_value(competitor_observed).unwrap(),
        "matching"
    );
    let rows: i64 = fixture.db.query_one(
        "SELECT count(*) FROM yoi_catalog.worker_workdir_links WHERE workspace_id=$1 AND workdir_id=$2",
        &[&fixture.workspace, &id],
    ).await.unwrap().get(0);
    assert_eq!(rows, 1, "no extra lifetime or compensation record");
    loss.assert_one_attempt();
    server.shutdown().unwrap();
    fixture.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn lost_detach_ack_preserves_unlinked_history_without_restore() {
    let (mut fixture, model, workdirs, base) = workdir_tool_fixture().await;
    let server = fixture.serve();
    assert_eq!(ready(&server, &fixture.http).await, fixture.backend);
    let id = create_tool_workdir(&fixture, &base).await;
    let worker = launch_tool_worker(
        &fixture,
        &base,
        "lost-detach-owner",
        "builtin:orchestrator",
        Some(&id),
        grants(),
    )
    .await;
    let worker_id = worker.worker_id.to_string();
    let connection = worker_workdir_connection(&fixture, &id, &worker_id).await;
    assert_eq!(
        fixture
            .runtime
            .worker_detail(&worker)
            .unwrap()
            .workdir_attachments
            .len(),
        1
    );
    let linked_at: String = fixture.db.query_one(
        "SELECT linked_at FROM yoi_catalog.worker_workdir_links WHERE workspace_id=$1 AND workdir_id=$2 AND connection_id=$3",
        &[&fixture.workspace, &id, &connection],
    ).await.unwrap().get(0);

    let loss = LostAcknowledgement::install(&mut fixture, &worker).await;
    assert_unconfirmed(
        model
            .invoke(
                &fixture,
                &worker,
                "drop-real-detach-response",
                "WorkdirDetach",
                json!({"alias":"checkout"}),
            )
            .await,
        "detach",
    );
    loss.assert_one_attempt();

    let row = fixture
        .db
        .query_one(
            "SELECT runtime_id, worker_id, alias, connection_id, linked_at, unlinked_at
         FROM yoi_catalog.worker_workdir_links WHERE workspace_id=$1 AND workdir_id=$2",
            &[&fixture.workspace, &id],
        )
        .await
        .expect("exactly one historical row, no replacement lifetime");
    assert_eq!(row.get::<_, &str>(0), RUNTIME_ID);
    assert_eq!(row.get::<_, &str>(1), worker_id);
    assert_eq!(row.get::<_, &str>(2), "checkout");
    assert_eq!(row.get::<_, &str>(3), connection);
    assert_eq!(row.get::<_, &str>(4), linked_at);
    assert!(row.get::<_, Option<String>>(5).is_some());
    assert!(
        fixture
            .runtime
            .worker_detail(&worker)
            .unwrap()
            .workdir_attachments
            .is_empty()
    );
    assert!(inventory_owner(&fixture, &base, &id).await.is_null());
    // The Worker did not receive a successful detach receipt. A still-cached
    // local route must not allow file access after PG ended that lifetime.
    let (error, summary, content) = model
        .invoke(
            &fixture,
            &worker,
            "read-after-lost-detach",
            "Read",
            json!({"file_path":MARKER, "target_workdir":"checkout"}),
        )
        .await;
    assert!(error, "old route read a detached Workdir: {summary}");
    assert!(
        !content
            .as_deref()
            .unwrap_or_default()
            .contains(std::str::from_utf8(MARKER_BYTES).unwrap().trim_end())
    );
    assert!(workdirs.join(&id).join("checkout").join(MARKER).is_file());
    loss.assert_one_attempt();
    server.shutdown().unwrap();
    fixture.finish().await;
}
