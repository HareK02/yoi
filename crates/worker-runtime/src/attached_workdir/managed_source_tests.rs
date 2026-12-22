//! Preparation proof and future-connection dispatch. Only the Workspace transport
//! is substituted; canonical pending-row authorization is tested by Server tests.
use super::*;

fn reservation() -> runtime_api::WorkerWorkdirRouteReservationRequest {
    runtime_api::WorkerWorkdirRouteReservationRequest {
        request: runtime_api::WorkerWorkdirAttachmentsOperationRequest {
            request_id: "managed-child".into(),
            expected_generation: "observed-set".into(),
            logical_workdir_attachments: vec![runtime_api::LogicalWorkdirAttachment {
                alias: workdir::WorkdirAttachmentAlias::new("source").unwrap(),
                working_directory_id: "same-workdir".into(),
                capabilities: WorkdirSessionCapabilities::ALL,
            }],
        },
        alias: workdir::WorkdirAttachmentAlias::new("source").unwrap(),
        expected_route_generation: Some(4),
        expected_runtime_owner: "actual-controller".into(),
    }
}

fn proof() -> serde_json::Value {
    json!({
        "workspace_id":"workspace/test",
        "target":{"runtime_id":"runtime-a","worker_id":"worker-a"},
        "runtime_child_id":"managed-child", "alias":"source",
        "environment": {"cwd":"sub", "scope":[{"target":"sub", "permission":"read", "recursive":true}],
            "capabilities":WorkdirSessionCapabilities::ALL, "restrictions":["provider retains its deny rules"]},
        "previous_connection":{"connection_id":"old-connection",
            "working_directory_id":"same-workdir","capabilities":WorkdirSessionCapabilities::READ_ONLY},
        "connection":{"connection_id":"prospective-connection",
            "working_directory_id":"same-workdir","capabilities":WorkdirSessionCapabilities::ALL},
    })
}

#[tokio::test]
async fn prepared_source_preserves_supplied_coordinates_and_pins_future_connection_on_dispatch() {
    let client = Arc::new(RecordingWorkspaceClient::new(vec![
        response(proof()),
        response(json!({"operation":"stat","result":{"path":"sub/file","kind":"file","size":1}})),
    ]));
    let environment: workdir::WorkdirSessionEnvironment =
        serde_json::from_value(proof()["environment"].clone()).unwrap();
    let session = WorkspaceAttachmentOpener::new(client.clone())
        .prepare_managed(
            "runtime-a",
            "worker-a",
            &reservation(),
            Some("old-connection"),
        )
        .unwrap();
    let observed = session.environment();
    assert_eq!(observed.cwd, environment.cwd);
    assert_eq!(observed.scope, environment.scope);
    assert_eq!(observed.restrictions, environment.restrictions);
    assert_eq!(observed.capabilities, WorkdirSessionCapabilities::ALL);
    assert_eq!(
        session.attachment_connection_id(),
        Some("prospective-connection")
    );
    session
        .stat(StatRequest {
            path: workdir::WorkdirPath::new("sub/file").unwrap(),
        })
        .await
        .unwrap();
    let requests = client.requests();
    assert_eq!(requests.len(), 2);
    assert!(
        requests[0]
            .path
            .ends_with("/workdir-attachments/managed-source")
    );
    let preparation: server_api::worker_workdirs::ManagedWorkerWorkdirSourceRequest =
        serde_json::from_str(requests[0].body.as_deref().unwrap()).unwrap();
    assert_eq!(preparation.child, reservation().request);
    assert!(preparation.prepare_source);
    let dispatch: workdir::workspace::WorkspaceWorkdirSessionOperationRequest =
        serde_json::from_str(requests[1].body.as_deref().unwrap()).unwrap();
    assert_eq!(dispatch.expected_connection_id, "prospective-connection");
    assert_eq!(dispatch.target_workdir, "source");
}

#[test]
fn a_local_authority_wrapper_cannot_export_the_backend_transport_marker() {
    let client = Arc::new(RecordingWorkspaceClient::new(vec![]));
    let transport = WorkspaceAttachedWorkdirSession::handle(client.clone(), "source");
    assert_eq!(
        transport.backend_owned_attachment_connection(),
        Some("fixture-connection")
    );
    let policy = workdir::WorkdirToolBroker::with_capabilities(
        transport,
        WorkdirSessionCapabilities::READ_ONLY,
    )
    .tool_session();
    assert_eq!(
        policy.attachment_connection_id(),
        Some("fixture-connection")
    );
    assert_eq!(policy.backend_owned_attachment_connection(), None);
    assert!(client.requests().is_empty());
}

#[test]
fn mismatched_prepared_proof_is_not_replaced_by_inventory_or_an_unfenced_handle() {
    for field in [
        "workspace_id",
        "runtime_child_id",
        "alias",
        "previous_connection",
    ] {
        let mut invalid = proof();
        if field == "previous_connection" {
            invalid[field]["connection_id"] = "different".into();
        } else {
            invalid[field] = "different".into();
        }
        let client = Arc::new(RecordingWorkspaceClient::new(vec![response(invalid)]));
        assert!(
            WorkspaceAttachmentOpener::new(client.clone())
                .prepare_managed(
                    "runtime-a",
                    "worker-a",
                    &reservation(),
                    Some("old-connection"),
                )
                .is_err()
        );
        assert_eq!(client.requests().len(), 1);
    }
}

#[test]
fn authorization_only_sends_exact_child_and_accepts_only_null_proof() {
    let mut child = reservation().request;
    child.logical_workdir_attachments.clear();
    let client = Arc::new(RecordingWorkspaceClient::new(vec![
        response(serde_json::Value::Null),
        response(proof()),
    ]));
    let opener = WorkspaceAttachmentOpener::new(client.clone());
    opener.authorize_managed_admission(&child).unwrap();
    assert!(opener.authorize_managed_admission(&child).is_err());
    for sent in client.requests() {
        let input: server_api::worker_workdirs::ManagedWorkerWorkdirSourceRequest =
            serde_json::from_str(sent.body.as_deref().unwrap()).unwrap();
        assert_eq!(input.child, child);
        assert!(!input.prepare_source);
    }
}
