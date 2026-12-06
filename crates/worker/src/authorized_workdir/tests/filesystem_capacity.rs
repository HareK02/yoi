//! Capacity stays a live point-read authorization and uses the provider's scoped
//! operation; an authorization precheck is not followed by an unscoped measurement.
use super::*;

fn capacity(path: &str) -> FilesystemCapacityRequest {
    FilesystemCapacityRequest {
        path: WorkdirPath::new(path).unwrap(),
    }
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn capacity_uses_read_only_provider_and_live_exact_path_authorization() {
    let root = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(root.path().join("allowed/nested")).unwrap();
    std::fs::create_dir(root.path().join("other")).unwrap();
    let provider = Arc::new(LocalWorkdirSession::materialized(
        root.path().to_path_buf(),
        root.path().to_path_buf(),
        manifest::SharedScope::new(manifest::Scope::writable(root.path()).unwrap()),
        WorkdirSessionCapabilities::READ_ONLY,
    ));
    let client = AuthorizationClient::new(vec![permission(READ, "allowed", true)]);
    let wrapped = authorized_workdir_session(provider, client.clone(), "attachment-id".into());
    let observed = wrapped
        .filesystem_capacity(capacity("allowed/nested"))
        .await
        .unwrap();
    assert_eq!(observed.path.as_str(), "allowed/nested");
    assert_eq!(
        client.requests.lock().unwrap().as_slice(),
        &[permission(READ, "allowed/nested", false)],
    );
    assert!(
        wrapped
            .filesystem_capacity(capacity("other"))
            .await
            .is_err()
    );
    client.revoked.store(true, Ordering::SeqCst);
    assert!(
        wrapped
            .filesystem_capacity(capacity("allowed/nested"))
            .await
            .is_err()
    );
    wrapped.close().await.unwrap();
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn capacity_host_grant_does_not_expand_provider_scope() {
    let root = tempfile::tempdir().unwrap();
    std::fs::create_dir(root.path().join("allowed")).unwrap();
    std::fs::create_dir(root.path().join("other")).unwrap();
    let client = AuthorizationClient::new(vec![permission(READ, ".", true)]);
    let provider = Arc::new(LocalWorkdirSession::materialized(
        root.path().to_path_buf(),
        root.path().to_path_buf(),
        manifest::SharedScope::new(manifest::Scope::writable(root.path().join("allowed")).unwrap()),
        WorkdirSessionCapabilities::READ_ONLY,
    ));
    let wrapped = authorized_workdir_session(provider, client, "attachment-id".into());
    wrapped
        .filesystem_capacity(capacity("allowed"))
        .await
        .unwrap();
    assert!(
        wrapped
            .filesystem_capacity(capacity("other"))
            .await
            .is_err()
    );
    wrapped.close().await.unwrap();
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn capacity_granted_subtree_rejects_resolved_symlink_escape() {
    let root = tempfile::tempdir().unwrap();
    std::fs::create_dir(root.path().join("allowed")).unwrap();
    std::fs::create_dir(root.path().join("secret")).unwrap();
    std::os::unix::fs::symlink("../secret", root.path().join("allowed/link")).unwrap();
    let client = AuthorizationClient::new(vec![permission(READ, "allowed", true)]);
    let wrapped = session(&root, client);
    assert!(
        wrapped
            .filesystem_capacity(capacity("allowed/link"))
            .await
            .is_err()
    );
    wrapped.close().await.unwrap();
}

#[tokio::test]
async fn capacity_bound_transport_failure_does_not_bypass_authorization() {
    let root = tempfile::tempdir().unwrap();
    let workspace_id = crate::WorkspaceId::new("workspace").unwrap();
    let wrapped = session(
        &root,
        crate::unavailable_workspace_client(Some(&workspace_id), "transport unavailable"),
    );
    let error = wrapped.filesystem_capacity(capacity("")).await.unwrap_err();
    assert_eq!(
        error.failure_reason(),
        Some(workdir::WorkdirFailureReason::HostAuthorizationUnavailable)
    );
    wrapped.close().await.unwrap();
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn capacity_router_cwd_preserves_point_resource_and_caller_scope_layer() {
    let root = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(root.path().join("src/visible")).unwrap();
    std::fs::create_dir(root.path().join("src/private")).unwrap();
    let client = AuthorizationClient::new(vec![permission(READ, "src", true)]);
    let router = workdir::WorkdirSessionRouter::new();
    let alias = workdir::WorkdirAttachmentAlias::new("checkout").unwrap();
    router
        .attach_at_cwd(
            alias.clone(),
            session(&root, client.clone()),
            WorkdirPath::new("src").unwrap(),
        )
        .unwrap();
    let routed = router.resolve(Some("checkout")).unwrap().session;
    let result = routed
        .filesystem_capacity(capacity("visible"))
        .await
        .unwrap();
    assert_eq!(result.path.as_str(), "visible");
    let layer = vec![WorkdirToolScopeRule {
        target: WorkdirPath::new("visible").unwrap(),
        recursive: true,
        permission: WorkdirToolScopePermission::Read,
        symlink_policy: manifest::SymlinkPolicy::Resolved,
    }];
    let mut checked = CheckedFilesystemCapacityRequest::new(capacity("visible"));
    checked.scope_layers.push(layer);
    routed
        .checked_filesystem_capacity(checked.clone())
        .await
        .unwrap();
    checked.request.path = WorkdirPath::new("private").unwrap();
    let error = routed
        .checked_filesystem_capacity(checked)
        .await
        .unwrap_err();
    assert!(
        matches!(error.classification_source(), WorkdirError::OutOfScope(_)),
        "{error:?}"
    );
    assert_eq!(
        client.requests.lock().unwrap().as_slice(),
        &[
            permission(READ, "src/visible", false),
            permission(READ, "src/visible", false),
            permission(READ, "src/private", false),
        ]
    );
    router.detach(&alias).await.unwrap();
}
