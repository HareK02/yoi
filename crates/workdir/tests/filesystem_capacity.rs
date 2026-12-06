#![cfg(target_os = "linux")]
//! Capacity provider integration: real temporary storage, local descriptor-backed
//! observation, nested scope/read-only/router wrappers, and External wire codecs.
//! No disk filling, product processes, or live services are used.

use std::sync::Arc;
use workdir::external::{ExternalWorkdirOperation, ExternalWorkdirOperationResult};
use workdir::http::{WorkdirSessionOperation as Op, WorkdirSessionOperationResult as Output};
use workdir::*;

fn path(value: &str) -> WorkdirPath {
    WorkdirPath::new(value).unwrap()
}
fn request(value: &str) -> FilesystemCapacityRequest {
    FilesystemCapacityRequest { path: path(value) }
}
fn rule(value: &str, recursive: bool) -> WorkdirToolScopeRule {
    WorkdirToolScopeRule {
        target: path(value),
        permission: WorkdirToolScopePermission::Read,
        recursive,
        symlink_policy: manifest::SymlinkPolicy::Resolved,
    }
}
fn scope(target: &str, cwd: &str) -> WorkdirToolScope {
    WorkdirToolScope {
        rules: vec![rule(target, true)],
        cwd: path(cwd),
        command: false,
    }
}
fn local(root: &tempfile::TempDir) -> LocalWorkdirSession {
    LocalWorkdirSession::new(
        manifest::Scope::writable(root.path()).unwrap(),
        root.path().to_owned(),
    )
}
fn external(root: &tempfile::TempDir) -> LocalWorkdirSession {
    LocalWorkdirSession::external_read_only(
        Workdir::new("capacity-external"),
        root.path(),
        BoundedReadLimits::EXTERNAL_DEFAULT,
    )
    .unwrap()
}

#[tokio::test]
async fn local_capacity_measures_directory_filesystem_and_preserves_safe_output() {
    let root = tempfile::tempdir().unwrap();
    std::fs::create_dir(root.path().join("directory")).unwrap();
    let session = local(&root);
    let observed = session
        .filesystem_capacity(request("directory"))
        .await
        .unwrap();
    assert_eq!(observed.path, path("directory"));
    assert!(observed.observed_at_epoch_millis > 0);
    // Compare the actual OS total on the fixture filesystem. Free/available can
    // legitimately change between observations due to concurrent host activity.
    use std::os::fd::AsRawFd;
    let directory = std::fs::File::open(root.path().join("directory")).unwrap();
    let mut raw = std::mem::MaybeUninit::<libc::statvfs>::uninit();
    // SAFETY: directory is live and raw is writable storage for statvfs.
    assert_eq!(
        unsafe { libc::fstatvfs(directory.as_raw_fd(), raw.as_mut_ptr()) },
        0
    );
    // SAFETY: successful fstatvfs initialized raw.
    let raw = unsafe { raw.assume_init() };
    assert_eq!(
        observed.total_bytes.get() as u128,
        raw.f_blocks as u128 * raw.f_frsize as u128
    );
    let wire = serde_json::to_value(&observed).unwrap();
    for field in ["total_bytes", "free_bytes", "available_bytes"] {
        assert!(wire[field].is_string());
    }
    assert!(!wire.to_string().contains(root.path().to_str().unwrap()));
    assert_eq!(
        session.filesystem_capacity(request("")).await.unwrap().path,
        path("")
    );
}

#[tokio::test]
async fn nested_scopes_read_only_and_router_measure_in_caller_coordinates_and_revoke() {
    let root = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(root.path().join("child/deep")).unwrap();
    let source = Arc::new(external(&root));
    let broker = WorkdirToolBroker::new(source);
    let first = broker.scope(scope("child", "child")).await.unwrap();
    let nested = WorkdirToolBroker::new(first.tool_session());
    let second = nested.scope(scope("deep", "deep")).await.unwrap();
    let view: WorkdirSessionHandle = Arc::new(ReadOnlyWorkdirSession::new(second.tool_session()));
    let router = WorkdirSessionRouter::new();
    let alias = WorkdirAttachmentAlias::new("capacity").unwrap();
    let routed = router.attach(alias.clone(), view).unwrap();
    assert!(
        !routed
            .capabilities()
            .supports(WorkdirSessionCapability::Write)
    );
    assert!(
        !routed
            .capabilities()
            .supports(WorkdirSessionCapability::Command)
    );
    assert_eq!(
        routed.filesystem_capacity(request("")).await.unwrap().path,
        path("")
    );
    assert_eq!(
        routed
            .checked_filesystem_capacity(CheckedFilesystemCapacityRequest {
                request: request(""),
                scope_layers: vec![vec![rule("", false)]],
            })
            .await
            .unwrap()
            .path,
        path("")
    );
    let denied = routed
        .checked_filesystem_capacity(CheckedFilesystemCapacityRequest {
            request: request(""),
            scope_layers: vec![vec![rule("other", true)]],
        })
        .await
        .unwrap_err();
    assert!(denied.denial_reason().is_some());
    let denied = routed
        .filesystem_capacity(FilesystemCapacityRequest {
            path: WorkdirPath::new_scoped(root.path().join("outside").to_str().unwrap()).unwrap(),
        })
        .await
        .unwrap_err();
    assert_eq!(
        workdir::http::WorkdirTransportError::from_workdir_error(&denied).code,
        workdir::http::WorkdirTransportErrorCode::InvalidRequest
    );
    router.detach(&alias).await.unwrap();
    let error = routed.filesystem_capacity(request("")).await.unwrap_err();
    assert_eq!(
        error.failure_reason(),
        Some(WorkdirFailureReason::AttachmentAdmissionClosed)
    );
    second.close().await.unwrap();
    first.close().await.unwrap();
}

#[tokio::test]
async fn capacity_distinguishes_missing_non_directory_denial_and_closed_session() {
    let root = tempfile::tempdir().unwrap();
    std::fs::create_dir(root.path().join("allowed")).unwrap();
    std::fs::create_dir(root.path().join("private")).unwrap();
    std::fs::write(root.path().join("file"), b"data").unwrap();
    let session = external(&root);
    assert!(matches!(
        session.filesystem_capacity(request("missing")).await,
        Err(WorkdirError::NotFound(_))
    ));
    assert!(matches!(
        session.filesystem_capacity(request("file")).await,
        Err(WorkdirError::InvalidArgument(_))
    ));
    let denied = session
        .checked_filesystem_capacity(CheckedFilesystemCapacityRequest {
            request: request("private"),
            scope_layers: vec![vec![rule("allowed", true)]],
        })
        .await
        .unwrap_err();
    assert_eq!(
        denied.denial_reason(),
        Some(WorkdirDenialReason::CheckoutTargetDenied)
    );
    let policy = workdir::http::ProviderWorkdirSourcePolicy {
        authority_id: "capacity-policy".into(),
        allow: vec![rule("", true)],
        deny: vec![rule("private", true)],
        capabilities: WorkdirSessionCapabilities::READ_ONLY,
    };
    let view = session.with_source_policy(&policy).unwrap();
    view.filesystem_capacity(request("allowed")).await.unwrap();
    assert!(
        view.filesystem_capacity(request("private"))
            .await
            .unwrap_err()
            .denial_reason()
            .is_some()
    );
    session.close().await.unwrap();
    assert_eq!(
        session
            .filesystem_capacity(request(""))
            .await
            .unwrap_err()
            .failure_reason(),
        Some(WorkdirFailureReason::SessionClosed)
    );
}

#[tokio::test]
async fn capacity_rejects_symlink_substitution_after_scope_authorization() {
    let root = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    std::fs::create_dir(root.path().join("allowed")).unwrap();
    let session = external(&root);
    session
        .authorize_scope_path(WorkdirScopeAuthorizationRequest {
            rules: vec![rule("allowed", true)],
            path: path("allowed"),
            permission: WorkdirToolScopePermission::Read,
        })
        .await
        .unwrap();
    std::fs::rename(root.path().join("allowed"), root.path().join("old")).unwrap();
    std::os::unix::fs::symlink(outside.path(), root.path().join("allowed")).unwrap();
    let error = session
        .checked_filesystem_capacity(CheckedFilesystemCapacityRequest {
            request: request("allowed"),
            scope_layers: vec![vec![rule("allowed", true)]],
        })
        .await
        .unwrap_err();
    assert_eq!(
        error.denial_reason(),
        Some(WorkdirDenialReason::ProviderSymlinkDenied)
    );
    let safe = workdir::http::WorkdirTransportError::from_workdir_error(&error);
    assert!(
        !serde_json::to_string(&safe)
            .unwrap()
            .contains(outside.path().to_str().unwrap())
    );
}

#[tokio::test]
async fn external_capacity_wire_dispatch_reaches_real_provider_and_rejects_host_paths() {
    let root = tempfile::tempdir().unwrap();
    std::fs::create_dir(root.path().join("directory")).unwrap();
    let session = external(&root);
    for operation in [
        Op::FilesystemCapacity(request("directory")),
        Op::CheckedFilesystemCapacity(CheckedFilesystemCapacityRequest {
            request: request("directory"),
            scope_layers: vec![vec![rule("directory", true)]],
        }),
    ] {
        let checked = matches!(operation, Op::CheckedFilesystemCapacity(_));
        let wire =
            serde_json::to_vec(&ExternalWorkdirOperation::try_from(operation).unwrap()).unwrap();
        let incoming: ExternalWorkdirOperation = serde_json::from_slice(&wire).unwrap();
        let output = dispatch_workdir_session_operation(&session, incoming.into_inner())
            .await
            .unwrap();
        let wire =
            serde_json::to_vec(&ExternalWorkdirOperationResult::try_from(output).unwrap()).unwrap();
        assert!(!String::from_utf8_lossy(&wire).contains(root.path().to_str().unwrap()));
        let incoming: ExternalWorkdirOperationResult = serde_json::from_slice(&wire).unwrap();
        let result = match incoming.into_inner() {
            Output::FilesystemCapacity(result) if !checked => result,
            Output::CheckedFilesystemCapacity(result) if checked => result,
            _ => panic!("capacity operation/result pairing changed"),
        };
        assert_eq!(result.path, path("directory"));
        assert!(result.observed_at_epoch_millis > 0);
        let mut invalid = result;
        invalid.path = WorkdirPath::new_scoped("/private/host/directory").unwrap();
        assert!(
            ExternalWorkdirOperationResult::try_from(Output::FilesystemCapacity(invalid.clone()))
                .is_err()
        );
        assert!(
            ExternalWorkdirOperationResult::try_from(Output::CheckedFilesystemCapacity(invalid))
                .is_err()
        );
    }
}
