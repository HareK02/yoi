use super::*;

#[tokio::test]
async fn capacity_retains_attachment_connection_and_provider_values() {
    // Distinct large decimal values prove forwarding, not a local-host fallback
    // or a lossy JSON-number conversion. Zero free is a successful observation.
    let result = json!({
        "path":"nested", "observed_at_epoch_millis":1234,
        "total_bytes":"18446744073709551615", "free_bytes":"0",
        "available_bytes":"0", "inodes":{"total":"17","free":"0"}
    });
    let client = Arc::new(RecordingWorkspaceClient::new(vec![response(json!({
        "operation":"filesystem_capacity", "result":result
    }))]));
    let session = WorkspaceAttachedWorkdirSession::handle(client.clone(), "checkout");
    let observed = session
        .filesystem_capacity(workdir::FilesystemCapacityRequest {
            path: workdir::WorkdirPath::new("nested").unwrap(),
        })
        .await
        .unwrap();
    assert_eq!(serde_json::to_value(observed).unwrap(), result);
    let requests = client.requests();
    assert_eq!(requests.len(), 1);
    let body: serde_json::Value =
        serde_json::from_str(requests[0].body.as_deref().unwrap()).unwrap();
    assert_eq!(body["target_workdir"], "checkout");
    assert_eq!(body["expected_connection_id"], "fixture-connection");
    assert_eq!(body["operation"]["operation"], "filesystem_capacity");
    assert_eq!(body["operation"]["request"]["path"], "nested");
}

#[tokio::test]
async fn capacity_rejects_wrong_operation_result_without_local_fallback() {
    let client = Arc::new(RecordingWorkspaceClient::new(vec![response(json!({
        "operation":"stat", "result":{"path":"nested", "kind":"directory", "size":0}
    }))]));
    let session = WorkspaceAttachedWorkdirSession::handle(client.clone(), "checkout");
    assert!(
        session
            .filesystem_capacity(workdir::FilesystemCapacityRequest {
                path: workdir::WorkdirPath::new("nested").unwrap(),
            })
            .await
            .is_err()
    );
    assert_eq!(client.requests().len(), 1);
}

#[tokio::test]
async fn checked_capacity_retains_all_scope_layers_without_provider_substitution() {
    let result = json!({
        "path":"nested", "observed_at_epoch_millis":5678,
        "total_bytes":"9007199254740993", "free_bytes":"100",
        "available_bytes":"1", "inodes":null
    });
    let client = Arc::new(RecordingWorkspaceClient::new(vec![response(json!({
        "operation":"checked_filesystem_capacity", "result":result
    }))]));
    let session = WorkspaceAttachedWorkdirSession::handle(client.clone(), "checkout");
    let mut checked =
        workdir::CheckedFilesystemCapacityRequest::new(workdir::FilesystemCapacityRequest {
            path: workdir::WorkdirPath::new("nested").unwrap(),
        });
    checked
        .scope_layers
        .push(vec![workdir::WorkdirToolScopeRule {
            target: workdir::WorkdirPath::new("nested").unwrap(),
            permission: workdir::WorkdirToolScopePermission::Read,
            recursive: false,
            symlink_policy: manifest::SymlinkPolicy::Resolved,
        }]);
    let observed = session
        .checked_filesystem_capacity(checked.clone())
        .await
        .unwrap();
    assert_eq!(serde_json::to_value(observed).unwrap(), result);
    let requests = client.requests();
    let body: serde_json::Value =
        serde_json::from_str(requests[0].body.as_deref().unwrap()).unwrap();
    assert_eq!(body["expected_connection_id"], "fixture-connection");
    assert_eq!(
        body["operation"]["operation"],
        "checked_filesystem_capacity"
    );
    assert_eq!(
        body["operation"]["request"],
        serde_json::to_value(checked).unwrap()
    );
}
