//! Local provider lifetime regressions. The passive factory substitutes only resource ownership;
//! filesystem operations and command admission/supervision/transport use production code.
use super::*;
use std::sync::atomic::AtomicUsize;

#[derive(Debug, Default)]
struct ResourceState {
    attempted: AtomicUsize,
    acquired: AtomicUsize,
    active: AtomicUsize,
    released: AtomicUsize,
    release: tokio::sync::Notify,
}

#[derive(Debug, Default)]
struct Resources {
    state: Arc<ResourceState>,
    lock: Arc<StdMutex<()>>,
    unavailable: AtomicBool,
}

#[derive(Debug)]
struct Lease(Arc<ResourceState>);

impl Drop for Lease {
    fn drop(&mut self) {
        self.0.active.fetch_sub(1, Ordering::SeqCst);
        self.0.released.fetch_add(1, Ordering::SeqCst);
        self.0.release.notify_one();
    }
}

impl WorkdirOperationResources for Resources {
    fn acquire(&self) -> Result<Vec<Arc<dyn WorkdirSessionResource>>, WorkdirError> {
        self.state.attempted.fetch_add(1, Ordering::SeqCst);
        if self.unavailable.load(Ordering::SeqCst) {
            return Err(WorkdirError::Unavailable(
                "test resource owner unavailable".into(),
            ));
        }
        self.state.acquired.fetch_add(1, Ordering::SeqCst);
        self.state.active.fetch_add(1, Ordering::SeqCst);
        Ok(vec![Arc::new(Lease(self.state.clone()))])
    }

    fn checkout_lock(&self) -> Arc<StdMutex<()>> {
        self.lock.clone()
    }
}

fn session(root: &Path, resources: &Arc<Resources>) -> LocalWorkdirSession {
    LocalWorkdirSession::new(Scope::writable(root).unwrap(), root.to_path_buf())
        .with_command_host(crate::CommandHost::unconfined())
        .unwrap()
        .with_operation_resources(resources.clone())
        .unwrap()
}

fn path(value: &str) -> WorkdirPath {
    WorkdirPath::new(value).unwrap()
}

fn read(path: WorkdirPath) -> ReadRequest {
    ReadRequest {
        path,
        offset: 0,
        limit: 10,
        max_bytes: 1024,
    }
}

fn rule() -> crate::WorkdirToolScopeRule {
    crate::WorkdirToolScopeRule {
        target: WorkdirPath::root(),
        permission: WorkdirToolScopePermission::Write,
        recursive: true,
        symlink_policy: SymlinkPolicy::Resolved,
    }
}

async fn released_after<T>(
    resources: &Resources,
    operation: impl std::future::Future<Output = Result<T, WorkdirError>>,
) -> Result<T, WorkdirError> {
    let before = resources.state.acquired.load(Ordering::SeqCst);
    let result = operation.await;
    assert_eq!(resources.state.acquired.load(Ordering::SeqCst), before + 1);
    assert_eq!(resources.state.released.load(Ordering::SeqCst), before + 1);
    assert_eq!(resources.state.active.load(Ordering::SeqCst), 0);
    result
}

#[tokio::test]
async fn idle_handles_and_clones_do_not_acquire_operation_resources() {
    let root = tempfile::tempdir().unwrap();
    let resources = Arc::new(Resources::default());
    let session = session(root.path(), &resources);
    let clone = session.clone();
    assert!(matches!(
        clone.clone().with_operation_resources(resources.clone()),
        Err(WorkdirError::Conflict(_))
    ));
    let _ = clone.environment();
    let _ = clone.command_snapshot();
    assert_eq!(resources.state.acquired.load(Ordering::SeqCst), 0);
    assert_eq!(resources.state.active.load(Ordering::SeqCst), 0);
    session.close().await.unwrap();
    assert_eq!(resources.state.acquired.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn denied_read_write_edit_do_not_acquire_resources_or_checkout_lock() {
    let root = tempfile::tempdir().unwrap();
    let resources = Arc::new(Resources::default());
    let session = LocalWorkdirSession::materialized(
        root.path().to_path_buf(),
        root.path().to_path_buf(),
        SharedScope::new(Scope::writable(root.path()).unwrap()),
        WorkdirSessionCapabilities::EMPTY,
    )
    .with_operation_resources(resources.clone())
    .unwrap();
    resources.unavailable.store(true, Ordering::SeqCst);
    let _held = resources.lock.lock().unwrap();
    assert!(matches!(
        WorkdirSession::read(&session, read(path("file.txt"))).await,
        Err(WorkdirError::Unsupported(WorkdirSessionCapability::Read))
    ));
    assert!(matches!(
        WorkdirSession::write(
            &session,
            WriteRequest {
                path: path("file.txt"),
                content: b"denied".to_vec(),
                expected_hash: None,
            }
        )
        .await,
        Err(WorkdirError::Unsupported(WorkdirSessionCapability::Write))
    ));
    assert!(matches!(
        session
            .edit(EditRequest {
                path: path("file.txt"),
                old_string: "before".into(),
                new_string: "after".into(),
                replace_all: false,
                expected_hash: [0; 32],
            })
            .await,
        Err(WorkdirError::Unsupported(WorkdirSessionCapability::Edit))
    ));
    assert_eq!(resources.state.attempted.load(Ordering::SeqCst), 0);
    assert!(!root.path().join("file.txt").exists());
}

#[tokio::test]
async fn filesystem_and_policy_operations_release_resources_on_success_and_failure() {
    let root = tempfile::tempdir().unwrap();
    let resources = Arc::new(Resources::default());
    let session = session(root.path(), &resources);
    let file = path("file.txt");
    #[cfg(target_os = "linux")]
    released_after(
        &resources,
        session.filesystem_capacity(crate::FilesystemCapacityRequest {
            path: WorkdirPath::root(),
        }),
    )
    .await
    .unwrap();
    released_after(
        &resources,
        WorkdirSession::write(
            &session,
            WriteRequest {
                path: file.clone(),
                content: b"before\n".to_vec(),
                expected_hash: None,
            },
        ),
    )
    .await
    .unwrap();
    let contents = released_after(
        &resources,
        WorkdirSession::read(&session, read(file.clone())),
    )
    .await
    .unwrap();
    assert_eq!(contents.bytes, b"before\n");
    released_after(&resources, session.stat(StatRequest { path: file.clone() }))
        .await
        .unwrap();
    released_after(
        &resources,
        WorkdirSession::read_bytes(
            &session,
            ReadBytesRequest {
                path: file.clone(),
                offset: 0,
                max_bytes: 1024,
                expected_hash: None,
            },
        ),
    )
    .await
    .unwrap();
    released_after(
        &resources,
        session.edit(EditRequest {
            path: file.clone(),
            old_string: "before".into(),
            new_string: "after".into(),
            replace_all: false,
            expected_hash: contents.content_hash,
        }),
    )
    .await
    .unwrap();
    released_after(
        &resources,
        session.list(ListRequest {
            path: WorkdirPath::root(),
            limit: 10,
            after: None,
        }),
    )
    .await
    .unwrap();
    released_after(
        &resources,
        session.glob(GlobRequest {
            path: WorkdirPath::root(),
            pattern: "*.txt".into(),
            limit: 10,
        }),
    )
    .await
    .unwrap();
    released_after(
        &resources,
        session.grep(GrepRequest {
            path: WorkdirPath::root(),
            pattern: "after".into(),
            glob: None,
            file_type: None,
            case_insensitive: false,
            before_context: 0,
            after_context: 0,
            multiline: false,
            output_mode: crate::GrepOutputMode::FilesWithMatches,
            limit: 10,
            offset: 0,
        }),
    )
    .await
    .unwrap();
    released_after(
        &resources,
        session.authorize_scope_path(WorkdirScopeAuthorizationRequest {
            path: file.clone(),
            permission: WorkdirToolScopePermission::Read,
            rules: vec![rule()],
        }),
    )
    .await
    .unwrap();
    assert!(
        released_after(
            &resources,
            session.scope_rules_overlap(WorkdirScopeOverlapRequest {
                left: rule(),
                right: rule(),
            })
        )
        .await
        .unwrap()
    );

    assert!(
        released_after(
            &resources,
            WorkdirSession::read(&session, read(path("missing")))
        )
        .await
        .is_err()
    );
    assert!(
        released_after(
            &resources,
            session.authorize_scope_path(WorkdirScopeAuthorizationRequest {
                path: file,
                permission: WorkdirToolScopePermission::Read,
                rules: Vec::new(),
            })
        )
        .await
        .is_err()
    );
    assert_eq!(
        std::fs::read(root.path().join("file.txt")).unwrap(),
        b"after\n"
    );
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn checkout_operations_release_resources_on_success_and_stale_validator() {
    let root = tempfile::tempdir().unwrap();
    std::fs::write(root.path().join("file.txt"), b"contents").unwrap();
    let resources = Arc::new(Resources::default());
    let session = session(root.path(), &resources);
    let observation = released_after(&resources, session.checkout_observe(path("file.txt")))
        .await
        .unwrap();
    let mut request = crate::CheckoutRequest {
        target: observation.path,
        validator: observation.validator,
        operation: crate::CheckoutOperation::Read {
            offset: 0,
            limit: 10,
            max_bytes: 1024,
        },
    };
    released_after(&resources, session.checkout_execute(request.clone()))
        .await
        .unwrap();
    request.validator = vec![0];
    assert!(matches!(
        released_after(&resources, session.checkout_execute(request)).await,
        Err(WorkdirError::Conflict(_))
    ));
    released_after(
        &resources,
        session.checkout_search(crate::CheckoutSearchRequest::new(
            crate::CheckoutSearchOperation::List(ListRequest {
                path: WorkdirPath::root(),
                limit: 10,
                after: None,
            }),
        )),
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn shared_resource_owner_lock_excludes_checkout_and_regular_io_across_handles() {
    let root = tempfile::tempdir().unwrap();
    std::fs::write(root.path().join("file.txt"), b"contents").unwrap();
    let resources = Arc::new(Resources::default());
    let first = session(root.path(), &resources);
    let second = session(root.path(), &resources);
    {
        let _held = resources.lock.lock().unwrap();
        for session in [&first, &second] {
            let checkout_error =
                released_after(&resources, session.checkout_observe(path("file.txt")))
                    .await
                    .unwrap_err();
            let read_error = released_after(
                &resources,
                WorkdirSession::read(session, read(path("file.txt"))),
            )
            .await
            .unwrap_err();
            for error in [checkout_error, read_error] {
                assert_eq!(
                    error.failure_reason(),
                    Some(crate::WorkdirFailureReason::ProviderBusy),
                );
            }
        }
    }
    released_after(
        &resources,
        WorkdirSession::read(&second, read(path("file.txt"))),
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn resource_acquisition_failure_prevents_filesystem_mutation_and_command_admission() {
    let root = tempfile::tempdir().unwrap();
    let resources = Arc::new(Resources::default());
    let session = session(root.path(), &resources);
    resources.unavailable.store(true, Ordering::SeqCst);
    let error = WorkdirSession::write(
        &session,
        WriteRequest {
            path: path("must-not-exist"),
            content: b"no".to_vec(),
            expected_hash: None,
        },
    )
    .await
    .unwrap_err();
    assert!(matches!(error, WorkdirError::Unavailable(_)));
    assert!(matches!(
        session.start_command(command("touch must-not-exist")).await,
        Err(WorkdirError::Unavailable(_))
    ));
    assert!(!root.path().join("must-not-exist").exists());
    assert!(session.inner.commands.lock().await.is_empty());
    assert_eq!(resources.state.active.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn command_admission_failure_releases_factory_resources() {
    let root = tempfile::tempdir().unwrap();
    let resources = Arc::new(Resources::default());
    let session = session(root.path(), &resources);
    let mut request = command("touch must-not-exist");
    request.cwd = path("missing-directory");
    assert!(
        released_after(&resources, session.start_command(request))
            .await
            .is_err()
    );
    assert!(session.inner.commands.lock().await.is_empty());
    assert!(!root.path().join("must-not-exist").exists());
}

fn command(script: &str) -> CommandRequest {
    CommandRequest {
        start_id: uuid::Uuid::now_v7().to_string(),
        command: script.into(),
        timeout_secs: 5,
        cwd: WorkdirPath::root(),
        tool_call_id: None,
        transport_byte_budget: crate::MAX_COMMAND_TRANSPORT_BYTES,
    }
}

#[tokio::test(flavor = "current_thread")]
async fn completed_command_start_replay_survives_unavailable_factory_without_resending() {
    let root = tempfile::tempdir().unwrap();
    let resources = Arc::new(Resources::default());
    let session = session(root.path(), &resources);
    let request = command("printf once >> runs");
    let handle = session.start_command(request.clone()).await.unwrap();
    tokio::time::timeout(Duration::from_secs(10), resources.state.release.notified())
        .await
        .expect("command cleanup releases the lease before replay");
    assert_eq!(
        session.command_status(handle.clone()).await.unwrap(),
        CommandStatus::Completed
    );
    resources.unavailable.store(true, Ordering::SeqCst);
    assert_eq!(
        session.start_command(request.clone()).await.unwrap(),
        handle
    );
    let mut altered = request;
    altered.command = "printf again >> runs".into();
    assert!(matches!(
        session.start_command(altered).await,
        Err(WorkdirError::Conflict(_))
    ));
    assert_eq!(resources.state.attempted.load(Ordering::SeqCst), 1);
    assert_eq!(resources.state.acquired.load(Ordering::SeqCst), 1);
    assert_eq!(resources.state.active.load(Ordering::SeqCst), 0);
    assert_eq!(session.inner.commands.lock().await.len(), 1);
    assert_eq!(std::fs::read(root.path().join("runs")).unwrap(), b"once");
    session.close().await.unwrap();
}

#[tokio::test(flavor = "current_thread")]
async fn completed_command_releases_factory_resources_with_live_session_and_retained_output() {
    let root = tempfile::tempdir().unwrap();
    let resources = Arc::new(Resources::default());
    let session = session(root.path(), &resources);
    let clone = session.clone();
    let handle = session
        .start_command(command("printf retained-output"))
        .await
        .unwrap();
    // On the sole executor the command task cannot run before admission returns.
    assert_eq!(resources.state.active.load(Ordering::SeqCst), 1);
    tokio::time::timeout(Duration::from_secs(10), resources.state.release.notified())
        .await
        .expect("command cleanup releases the lease without close or output reads");
    assert_eq!(resources.state.active.load(Ordering::SeqCst), 0);
    assert_eq!(resources.state.released.load(Ordering::SeqCst), 1);
    // A generation can now be unavailable while retained transport memory stays readable.
    resources.unavailable.store(true, Ordering::SeqCst);
    assert_eq!(
        clone.command_status(handle.clone()).await.unwrap(),
        CommandStatus::Completed
    );
    clone.cancel_command(handle.clone()).await.unwrap();
    let request = CommandOutputRequest {
        handle,
        cursor: 0,
        limit: 1024,
        wait: true,
    };
    let page = tokio::time::timeout(
        Duration::from_secs(5),
        clone.command_output(request.clone()),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(
        page.chunks
            .iter()
            .flat_map(|chunk| chunk.bytes.iter().copied())
            .collect::<Vec<_>>(),
        b"retained-output"
    );
    assert_eq!(
        page.terminal.as_ref().unwrap().status,
        CommandStatus::Completed
    );
    assert_eq!(
        page.terminal.as_ref().unwrap().output_collection,
        crate::CommandOutputCollection::Complete
    );
    assert_eq!(clone.command_output(request).await.unwrap(), page);
    assert_eq!(resources.state.acquired.load(Ordering::SeqCst), 1);
    clone.close().await.unwrap();
}
