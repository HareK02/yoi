//! Generated Backend client → isolated loopback HTTP response → typed result.
//! The server response producer is substituted; authorization and persistence are
//! exercised by workspace-server's connected tests, not by this codec connection.
use runtime_api::startup::*;
use server_api::{CreateWorkspaceWorkerRequest, ServerApiClient, client_support, server_support};
use server_support::framework::{Body, Response, Router, post};

struct ServerTask(tokio::task::JoinHandle<()>);
impl Drop for ServerTask {
    fn drop(&mut self) {
        self.0.abort();
    }
}

fn request() -> CreateWorkspaceWorkerRequest {
    serde_json::from_value(serde_json::json!({
        "runtime_id": "runtime", "display_name": "Worker", "feature_connections": [],
        "authorization": {"kind": "assignment", "assignment": null},
        "control_operation_id": "fixture-create"
    }))
    .unwrap()
}

#[tokio::test]
async fn every_creation_client_decodes_actual_problem_status_and_operation_facts() {
    let timeout = WorkerCreateFailure::from_cause(
        StartupCause::Boundary(StartupBoundaryCause {
            reason: StartupBoundaryReason::Timeout,
        }),
        StartupOperationFacts {
            acceptance: CreationAcceptance::Unknown,
            execution: ExecutionOutcome::Unknown,
            finalize: None,
            backend_compensation: None,
            correlation: None,
        },
    )
    .unwrap()
    .problem(
        StartupBoundary::Browser,
        &SessionFailureVisibility::default(),
        "",
    )
    .unwrap();
    for (status, body) in [
        (409, include_bytes!("../../runtime-api/tests/fixtures/startup-browser-session-record-denied.problem.json").to_vec()),
        (502, include_bytes!("../../runtime-api/tests/fixtures/startup-browser-registration-response-lost.problem.json").to_vec()),
        (504, timeout.into_body()),
    ] {
        let DecodeStartupProblem::Known(expected) = decode_startup_problem(&body, status, PROBLEM_CONTENT_TYPE, StartupBoundary::Browser) else {
            panic!("producer fixture must have a known typed cause");
        };
        let router = ["/api/workers", "/api/w/workspace/workers", "/api/w/workspace/worker-control/workers"]
            .into_iter().fold(Router::new(), |router, path| {
                let body = body.clone();
                router.route(path, post(move || {
                    let body = body.clone();
                    async move { Response::builder().status(status).header("content-type", PROBLEM_CONTENT_TYPE).body(Body::from(body)).unwrap() }
                }))
            });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let _server = ServerTask(tokio::spawn(async move {
            server_support::framework::serve(listener, router).await.unwrap();
        }));
        let client = ServerApiClient::builder(format!("http://{address}"))
            .unwrap().request_timeout(std::time::Duration::from_secs(3)).build().unwrap();
        for result in [
            client.workspace_worker_create("workspace".into(), request()).await,
            client.workspace_worker_create_alias(request()).await,
            client.worker_control_spawn("workspace".into(), request()).await,
        ] {
            let Err(client_support::ClientError::Public { status: actual_status, error }) = result else {
                panic!("generated route must invoke the Problem decoder, not legacy Deserialize");
            };
            assert_eq!(actual_status.as_u16(), status);
            let actual = error.failure().expect("retain typed non-HTTP failure");
            assert_eq!(actual.startup().primary, expected.startup().primary);
            assert_eq!(actual.public_facts(), expected.public_facts());
        }
    }
}

#[tokio::test]
async fn creation_client_preserves_control_problem_and_rejects_unproven_representations() {
    use api_macros::HttpError;
    use protocol::control_failure::RuntimeControlCause as C;
    let error: server_api::WorkerCreateApiError = server_api::RepositoryApiError::new(
        400,
        "private-code-canary",
        "private-message-canary",
        Vec::new(),
    )
    .with_control(C::SpawnWorkdirMissing)
    .into();
    let response = error
        .custom_response()
        .expect("retain typed preflight response");
    assert_eq!(response.status, 400);
    assert_eq!(response.content_type, PROBLEM_CONTENT_TYPE);
    let base: serde_json::Value = serde_json::from_slice(&response.body).unwrap();
    assert!(!base.to_string().contains("private-"));
    let mut unsupported = base.clone();
    unsupported["yoi_failure"]["details_version"] = 999.into();
    for (status, media, body, known) in [
        (400, PROBLEM_CONTENT_TYPE, base.to_string(), true),
        (503, PROBLEM_CONTENT_TYPE, base.to_string(), false),
        (400, PROBLEM_CONTENT_TYPE, unsupported.to_string(), false),
        (
            400,
            PROBLEM_CONTENT_TYPE,
            "not-json-private-canary".into(),
            false,
        ),
        (
            400,
            PROBLEM_CONTENT_TYPE,
            "x".repeat(MAX_STARTUP_PROBLEM_BYTES + 1),
            false,
        ),
    ] {
        let app = Router::new().route(
            "/api/w/workspace/worker-control/workers",
            post(move || {
                let body = body.clone();
                async move {
                    Response::builder()
                        .status(status)
                        .header("content-type", media)
                        .body(Body::from(body))
                        .unwrap()
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let _server = ServerTask(tokio::spawn(async move {
            server_support::framework::serve(listener, app)
                .await
                .unwrap();
        }));
        let client = ServerApiClient::builder(format!("http://{address}"))
            .unwrap()
            .request_timeout(std::time::Duration::from_secs(3))
            .build()
            .unwrap();
        let result = client
            .worker_control_spawn("workspace".into(), request())
            .await;
        if known {
            let Err(client_support::ClientError::Public { status, error }) = result else {
                panic!("known control rejection")
            };
            assert_eq!(status.as_u16(), 400);
            assert!(
                error.failure().is_none(),
                "not a post-admission startup result"
            );
            let projected = error.custom_response().expect("reproject closed cause");
            let body: serde_json::Value = serde_json::from_slice(&projected.body).unwrap();
            assert_eq!(body["yoi_failure"]["reason"], "spawn_workdir_missing");
        } else {
            assert!(result.is_err());
            assert!(
                !matches!(result, Err(client_support::ClientError::Public { .. })),
                "unproven body must not become a public verdict"
            );
        }
    }
}

#[test]
fn creation_openapi_declares_gateway_timeout_with_both_error_representations() {
    let document: serde_json::Value = serde_json::from_str(
        &server_api::canonical_openapi_document()
            .unwrap()
            .to_json()
            .unwrap(),
    )
    .unwrap();
    for path in ["/api/workers", "/api/w/{workspace_id}/workers"] {
        let content = &document["paths"][path]["post"]["responses"]["504"]["content"];
        assert!(content.get("application/problem+json").is_some());
        assert!(content.get("application/json").is_some());
    }
}
