#[cfg(test)]
use crate::command_test_support::CollectCommand as _;
use crate::http::{
    ProviderWorkdirSourcePolicy, WorkdirSessionOperation, WorkdirSessionOperationResult,
    dispatch_workdir_session_operation,
};

use crate::{
    BoundedReadLimits, CommandOutputRequest, CommandRequest, EditRequest, ExternalWorkdirRoot,
    GlobRequest, GrepOutputMode, GrepRequest, LocalWorkdirSession, ReadRequest, Workdir,
    WorkdirError, WorkdirPath, WorkdirSession, WorkdirSessionCapabilities,
    WorkdirSessionCapability, WorkdirToolScopePermission, WorkdirToolScopeRule, WriteRequest,
};

fn external_session(root: &tempfile::TempDir, limits: BoundedReadLimits) -> LocalWorkdirSession {
    LocalWorkdirSession::external_read_only(Workdir::new("external-workdir-1"), root.path(), limits)
        .unwrap()
}

fn source_rule(target: &str, permission: WorkdirToolScopePermission) -> WorkdirToolScopeRule {
    WorkdirToolScopeRule {
        target: WorkdirPath::new_scoped(target).unwrap(),
        permission,
        recursive: true,
        symlink_policy: manifest::SymlinkPolicy::Resolved,
    }
}

fn source_policy() -> ProviderWorkdirSourcePolicy {
    ProviderWorkdirSourcePolicy {
        authority_id: "current-profile".into(),
        allow: vec![source_rule("", WorkdirToolScopePermission::Write)],
        deny: Vec::new(),
        capabilities: WorkdirSessionCapabilities::ALL,
    }
}

fn policy_read(path: &str) -> ReadRequest {
    ReadRequest {
        path: WorkdirPath::new(path).unwrap(),
        offset: 0,
        limit: 10,
        max_bytes: 1024,
    }
}

fn policy_command(command: &str, cwd: &str) -> CommandRequest {
    CommandRequest {
        start_id: uuid::Uuid::now_v7().to_string(),
        transport_byte_budget: crate::MAX_COMMAND_TRANSPORT_BYTES,
        command: command.into(),
        timeout_secs: 5,
        cwd: WorkdirPath::new(cwd).unwrap(),
        tool_call_id: None,
    }
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn source_policy_preserves_pinned_root_read_bounds_and_symlink_rejection() {
    let parent = tempfile::tempdir().unwrap();
    let approved = parent.path().join("shared");
    let moved = parent.path().join("original");
    std::fs::create_dir(&approved).unwrap();
    std::fs::write(approved.join("item.txt"), "approved").unwrap();
    std::fs::write(approved.join("large.txt"), vec![b'x'; 4097]).unwrap();
    std::os::unix::fs::symlink("item.txt", approved.join("link.txt")).unwrap();
    let session = LocalWorkdirSession::external_read_write(
        Workdir::new("policy-pinned"),
        &approved,
        BoundedReadLimits::new(4096, 1024).unwrap(),
    )
    .unwrap();
    let base = session.scope();
    std::fs::rename(&approved, &moved).unwrap();
    let replacement = tempfile::tempdir().unwrap();
    std::fs::write(replacement.path().join("item.txt"), "replacement").unwrap();
    std::os::unix::fs::symlink(replacement.path(), &approved).unwrap();

    // Apply after the ambient root has changed, then use the CLI's guard order.
    let view = session
        .with_source_policy(&source_policy())
        .unwrap()
        .with_operation_guard(
            std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            std::time::Instant::now() + std::time::Duration::from_secs(5),
        );
    assert!(std::sync::Arc::ptr_eq(&base, &view.scope()));
    assert_eq!(view.workdir(), session.workdir());
    let result = dispatch_workdir_session_operation(
        &view,
        WorkdirSessionOperation::Read(policy_read("item.txt")),
    )
    .await
    .unwrap();
    let WorkdirSessionOperationResult::Read(read) = result else {
        panic!("expected Read")
    };
    assert_eq!(read.bytes, b"approved");
    assert!(matches!(
        WorkdirSession::read(&view, policy_read("large.txt")).await,
        Err(WorkdirError::InvalidArgument(_))
    ));
    assert!(
        WorkdirSession::read(&view, policy_read("link.txt"))
            .await
            .is_err()
    );
    WorkdirSession::write(
        &view,
        WriteRequest {
            path: WorkdirPath::new("created.txt").unwrap(),
            content: b"pinned".to_vec(),
            expected_hash: None,
        },
    )
    .await
    .unwrap();
    assert_eq!(std::fs::read(moved.join("created.txt")).unwrap(), b"pinned");
    assert!(!replacement.path().join("created.txt").exists());
}

#[tokio::test]
async fn source_policy_deny_write_preserves_read_and_unrelated_write_without_mutating_siblings() {
    let root = tempfile::tempdir().unwrap();
    std::fs::create_dir(root.path().join("protected")).unwrap();
    std::fs::write(root.path().join("protected/item.txt"), "original").unwrap();
    let session = LocalWorkdirSession::external_read_write(
        Workdir::new("policy-deny"),
        root.path(),
        BoundedReadLimits::EXTERNAL_DEFAULT,
    )
    .unwrap();
    let mut policy = source_policy();
    policy
        .deny
        .push(source_rule("protected", WorkdirToolScopePermission::Write));
    let view = session
        .with_source_policy(&policy)
        .unwrap()
        .with_source_policy(&source_policy())
        .unwrap()
        .with_operation_guard(
            std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            std::time::Instant::now() + std::time::Duration::from_secs(30),
        );
    let sibling = session.with_source_policy(&source_policy()).unwrap();
    let observed = WorkdirSession::read(&view, policy_read("protected/item.txt"))
        .await
        .unwrap();
    assert_eq!(observed.bytes, b"original");
    let denied = WorkdirSession::write(
        &view,
        WriteRequest {
            path: WorkdirPath::new("protected/item.txt").unwrap(),
            content: b"denied".to_vec(),
            expected_hash: Some(observed.content_hash),
        },
    )
    .await;
    assert!(denied.is_err());
    assert!(
        WorkdirSession::edit(
            &view,
            EditRequest {
                path: WorkdirPath::new("protected/item.txt").unwrap(),
                old_string: "original".into(),
                new_string: "denied".into(),
                replace_all: false,
                expected_hash: observed.content_hash,
            },
        )
        .await
        .is_err()
    );
    let observation = view
        .checkout_observe(WorkdirPath::new("protected/item.txt").unwrap())
        .await
        .unwrap();
    assert_eq!(
        observation.capabilities,
        WorkdirSessionCapabilities::READ_ONLY
    );
    assert!(
        view.checkout_execute(crate::CheckoutRequest {
            target: observation.path,
            validator: observation.validator,
            operation: crate::CheckoutOperation::Write {
                content: b"denied".to_vec(),
                expected_hash: observed.content_hash,
            },
        })
        .await
        .is_err()
    );
    assert!(
        view.authorize_scope_path(crate::WorkdirScopeAuthorizationRequest {
            path: WorkdirPath::new("protected/item.txt").unwrap(),
            permission: WorkdirToolScopePermission::Write,
            rules: source_policy().allow,
        })
        .await
        .is_err()
    );
    WorkdirSession::write(
        &view,
        WriteRequest {
            path: WorkdirPath::new("unrelated.txt").unwrap(),
            content: b"allowed".to_vec(),
            expected_hash: None,
        },
    )
    .await
    .unwrap();
    assert_eq!(
        std::fs::read(root.path().join("protected/item.txt")).unwrap(),
        b"original"
    );
    assert!(
        view.environment()
            .restrictions
            .iter()
            .any(|text| text.contains("protected"))
    );
    assert!(session.environment().restrictions.is_empty());
    WorkdirSession::write(
        &sibling,
        WriteRequest {
            path: WorkdirPath::new("protected/other.txt").unwrap(),
            content: b"sibling".to_vec(),
            expected_hash: None,
        },
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn source_policy_read_deny_filters_native_and_checkout_searches() {
    let root = tempfile::tempdir().unwrap();
    std::fs::write(root.path().join("visible.txt"), "visible").unwrap();
    std::fs::write(root.path().join("secret.txt"), "secret").unwrap();
    let session = external_session(&root, BoundedReadLimits::EXTERNAL_DEFAULT);
    let mut policy = source_policy();
    policy
        .deny
        .push(source_rule("secret.txt", WorkdirToolScopePermission::Read));
    let view = session.with_source_policy(&policy).unwrap();
    assert!(
        WorkdirSession::read(&view, policy_read("secret.txt"))
            .await
            .is_err()
    );
    let request = GlobRequest {
        pattern: "*.txt".into(),
        path: WorkdirPath::root(),
        limit: 10,
    };
    let native = view.glob(request.clone()).await.unwrap();
    let checked = view
        .checkout_search(crate::CheckoutSearchRequest::new(
            crate::CheckoutSearchOperation::Glob(request),
        ))
        .await
        .unwrap();
    let crate::CheckoutSearchResult::Glob(checked) = checked else {
        panic!("expected Glob")
    };
    assert_eq!(native.paths, vec![WorkdirPath::new("visible.txt").unwrap()]);
    assert_eq!(checked.paths, native.paths);
}

#[tokio::test]
async fn source_policy_empty_stays_empty_even_when_attenuated_again() {
    let root = tempfile::tempdir().unwrap();
    std::fs::write(root.path().join("item.txt"), "original").unwrap();
    let session = LocalWorkdirSession::external_with_capabilities_pinned(
        Workdir::new("policy-empty"),
        ExternalWorkdirRoot::pin(root.path()).unwrap(),
        BoundedReadLimits::EXTERNAL_DEFAULT,
        WorkdirSessionCapabilities::ALL,
    )
    .unwrap();
    let mut policy = source_policy();
    policy.allow.clear();
    let view = session
        .with_source_policy(&policy)
        .unwrap()
        .with_source_policy(&source_policy())
        .unwrap();
    assert_eq!(view.capabilities(), WorkdirSessionCapabilities::EMPTY);
    assert_eq!(view.environment().scope, Some(Vec::new()));
    assert!(
        WorkdirSession::read(&view, policy_read("item.txt"))
            .await
            .is_err()
    );
    assert!(view.checkout_observe(WorkdirPath::root()).await.is_err());
    assert!(
        view.authorize_scope_path(crate::WorkdirScopeAuthorizationRequest {
            path: WorkdirPath::new("item.txt").unwrap(),
            permission: WorkdirToolScopePermission::Read,
            rules: source_policy().allow,
        })
        .await
        .is_err()
    );
    assert!(
        view.start_command(policy_command("printf forbidden", ""))
            .await
            .is_err()
    );
    assert_eq!(
        WorkdirSession::read(&session, policy_read("item.txt"))
            .await
            .unwrap()
            .bytes,
        b"original",
    );
}

#[tokio::test]
async fn source_policy_cannot_widen_base_readonly_scope_or_capabilities() {
    let root = tempfile::tempdir().unwrap();
    let session = external_session(&root, BoundedReadLimits::EXTERNAL_DEFAULT);
    let view = session.with_source_policy(&source_policy()).unwrap();
    assert_eq!(view.capabilities(), WorkdirSessionCapabilities::READ_ONLY);
    assert_eq!(
        view.environment().scope.unwrap()[0].permission,
        WorkdirToolScopePermission::Read,
    );
    assert!(matches!(
        WorkdirSession::write(
            &view,
            WriteRequest {
                path: WorkdirPath::new("created.txt").unwrap(),
                content: b"denied".to_vec(),
                expected_hash: None,
            },
        )
        .await,
        Err(WorkdirError::Unsupported(WorkdirSessionCapability::Write))
    ));
    assert!(!root.path().join("created.txt").exists());
}

#[tokio::test]
async fn source_policy_intersects_caps_root_permission_and_live_base_scope() {
    let root = tempfile::tempdir().unwrap();
    std::fs::write(root.path().join("item.txt"), "original").unwrap();
    let session = LocalWorkdirSession::external_read_write(
        Workdir::new("policy-live-base"),
        root.path(),
        BoundedReadLimits::EXTERNAL_DEFAULT,
    )
    .unwrap();
    let mut policy = source_policy();
    policy.capabilities = WorkdirSessionCapabilities::READ_ONLY;
    let view = session.with_source_policy(&policy).unwrap();
    assert_eq!(view.capabilities(), WorkdirSessionCapabilities::READ_ONLY);
    assert!(
        WorkdirSession::read(&view, policy_read("item.txt"))
            .await
            .is_ok()
    );

    let mut readonly = source_policy();
    readonly.allow[0].permission = WorkdirToolScopePermission::Read;
    let readonly = session.with_source_policy(&readonly).unwrap();
    let write = || WriteRequest {
        path: WorkdirPath::new("created.txt").unwrap(),
        content: b"denied".to_vec(),
        expected_hash: None,
    };
    assert!(matches!(
        WorkdirSession::write(&view, write()).await,
        Err(WorkdirError::Unsupported(WorkdirSessionCapability::Write))
    ));
    assert!(WorkdirSession::write(&readonly, write()).await.is_err());
    assert_eq!(
        readonly.environment().scope.unwrap()[0].permission,
        WorkdirToolScopePermission::Read,
    );
    let writer = session.with_source_policy(&source_policy()).unwrap();
    session
        .shared_scope()
        .update(|scope| {
            scope.with_added_deny_rules([manifest::ScopeRule {
                target: root.path().to_path_buf(),
                permission: manifest::Permission::Write,
                recursive: true,
                symlink_policy: manifest::SymlinkPolicy::Resolved,
            }])
        })
        .unwrap();
    assert!(WorkdirSession::write(&writer, write()).await.is_err());
    assert!(
        WorkdirSession::read(&writer, policy_read("item.txt"))
            .await
            .is_ok()
    );

    session
        .shared_scope()
        .update(|_| Ok(manifest::Scope::empty()))
        .unwrap();
    assert!(
        WorkdirSession::read(&view, policy_read("item.txt"))
            .await
            .is_err()
    );
    assert!(view.environment().scope.unwrap().is_empty());
    assert!(
        WorkdirSession::read(
            &session.with_source_policy(&source_policy()).unwrap(),
            policy_read("item.txt"),
        )
        .await
        .is_err()
    );
    assert!(!root.path().join("created.txt").exists());
}

#[test]
fn source_policy_rejects_unsupported_shapes_without_changing_the_base() {
    let root = tempfile::tempdir().unwrap();
    let session = external_session(&root, BoundedReadLimits::EXTERNAL_DEFAULT);
    let base = session.scope();
    let valid = source_policy();
    let mut invalid = Vec::new();
    let mut policy = valid.clone();
    policy.allow.push(policy.allow[0].clone());
    invalid.push(policy);
    let mut policy = valid.clone();
    policy.allow[0].recursive = false;
    invalid.push(policy);
    let mut policy = valid.clone();
    policy.allow[0].target = WorkdirPath::new("subtree").unwrap();
    invalid.push(policy);
    let mut policy = valid.clone();
    policy.allow[0].target = WorkdirPath::new_scoped("/host/root").unwrap();
    invalid.push(policy);
    for target in ["../escape", "sub/../escape", "/host/secret"] {
        // Some malformed paths can already be refused by the shared path type.
        if let Ok(target) = WorkdirPath::new_scoped(target) {
            let mut policy = valid.clone();
            policy.deny.push(WorkdirToolScopeRule {
                target,
                permission: WorkdirToolScopePermission::Read,
                recursive: true,
                symlink_policy: manifest::SymlinkPolicy::Resolved,
            });
            invalid.push(policy);
        }
    }
    for policy in invalid {
        assert!(matches!(
            session.with_source_policy(&policy),
            Err(WorkdirError::InvalidArgument(_))
        ));
    }
    assert!(std::sync::Arc::ptr_eq(&base, &session.scope()));
    assert!(session.environment().restrictions.is_empty());
    let unpinned = LocalWorkdirSession::new(
        manifest::Scope::writable(root.path()).unwrap(),
        root.path().to_path_buf(),
    );
    assert!(unpinned.with_source_policy(&valid).is_err());
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn source_policy_siblings_share_command_handles_and_keep_pinned_cwd() {
    let parent = tempfile::tempdir().unwrap();
    let approved = parent.path().join("shared");
    std::fs::create_dir_all(approved.join("blocked")).unwrap();
    std::fs::write(approved.join("item.txt"), "approved").unwrap();
    let session = LocalWorkdirSession::external_with_capabilities_pinned(
        Workdir::new("policy-command"),
        ExternalWorkdirRoot::pin(&approved).unwrap(),
        BoundedReadLimits::EXTERNAL_DEFAULT,
        WorkdirSessionCapabilities::ALL,
    )
    .unwrap()
    .with_command_host(crate::CommandHost::unconfined())
    .unwrap();
    let mut policy = source_policy();
    policy
        .deny
        .push(source_rule("blocked", WorkdirToolScopePermission::Read));
    let first = session.with_source_policy(&policy).unwrap();
    let second = session.with_source_policy(&source_policy()).unwrap();
    assert!(
        first
            .start_command(policy_command("touch forbidden", "blocked"))
            .await
            .is_err()
    );
    assert!(!approved.join("blocked/forbidden").exists());
    std::fs::rename(&approved, parent.path().join("original")).unwrap();
    std::fs::create_dir(&approved).unwrap();
    std::fs::write(approved.join("item.txt"), "replacement").unwrap();
    let request = policy_command("cat item.txt", "");
    let handle = first.start_command(request.clone()).await.unwrap();
    assert_eq!(second.start_command(request).await.unwrap(), handle);
    let output = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        second.collect_command_output(CommandOutputRequest {
            handle: handle.clone(),
            cursor: 0,
            limit: 1024,
            wait: true,
        }),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(output.content, "approved");
    assert_eq!(output.status, crate::CommandStatus::Completed);
    let mut no_command = source_policy();
    no_command.capabilities = WorkdirSessionCapabilities::READ_ONLY;
    let attenuated = session.with_source_policy(&no_command).unwrap();
    assert!(matches!(
        attenuated.command_status(handle.clone()).await,
        Err(WorkdirError::Unsupported(WorkdirSessionCapability::Command))
    ));
    assert!(attenuated.subscribe_command_events().is_none());
    assert!(attenuated.command_snapshot().is_empty());
    session
        .shared_scope()
        .update(|_| Ok(manifest::Scope::empty()))
        .unwrap();
    assert!(
        first
            .start_command(policy_command("printf forbidden", ""))
            .await
            .is_err()
    );
    // Policy changes never discard the original command owner or its cleanup path.
    session.cancel_command(handle).await.unwrap();
    session.close().await.unwrap();
}

#[tokio::test]
async fn external_local_provider_is_strictly_read_only() {
    let root = tempfile::tempdir().unwrap();
    std::fs::write(root.path().join("item.txt"), "original").unwrap();
    let session = external_session(&root, BoundedReadLimits::new(4096, 1024).unwrap());

    assert_eq!(
        session.capabilities(),
        WorkdirSessionCapabilities::READ_ONLY
    );

    let write = WorkdirSession::write(
        &session,
        WriteRequest {
            path: WorkdirPath::new("item.txt").unwrap(),
            content: b"changed".to_vec(),
            expected_hash: None,
        },
    )
    .await
    .unwrap_err();
    assert!(matches!(
        write,
        WorkdirError::Unsupported(WorkdirSessionCapability::Write)
    ));

    let edit = WorkdirSession::edit(
        &session,
        EditRequest {
            path: WorkdirPath::new("item.txt").unwrap(),
            old_string: "original".to_string(),
            new_string: "changed".to_string(),
            replace_all: false,
            expected_hash: [0; 32],
        },
    )
    .await
    .unwrap_err();
    assert!(matches!(
        edit,
        WorkdirError::Unsupported(WorkdirSessionCapability::Edit)
    ));

    let command = WorkdirSession::start_command(
        &session,
        CommandRequest {
            start_id: uuid::Uuid::now_v7().to_string(),
            transport_byte_budget: crate::MAX_COMMAND_TRANSPORT_BYTES,
            command: "echo changed > item.txt".to_string(),
            timeout_secs: 1,

            cwd: WorkdirPath::root(),

            tool_call_id: None,
        },
    )
    .await
    .unwrap_err();
    assert!(matches!(
        command,
        WorkdirError::Unsupported(WorkdirSessionCapability::Command)
    ));
    assert_eq!(
        std::fs::read_to_string(root.path().join("item.txt")).unwrap(),
        "original"
    );
}

#[tokio::test]
async fn external_local_provider_read_write_is_filesystem_only() {
    let root = tempfile::tempdir().unwrap();
    std::fs::write(root.path().join("item.txt"), "original").unwrap();
    let session = LocalWorkdirSession::external_read_write(
        Workdir::new("external-workdir-rw"),
        root.path(),
        BoundedReadLimits::new(4096, 1024).unwrap(),
    )
    .unwrap();

    assert_eq!(
        session.capabilities(),
        WorkdirSessionCapabilities::READ_WRITE
    );
    assert!(
        !session
            .capabilities()
            .supports(WorkdirSessionCapability::Command)
    );

    let observed = WorkdirSession::read(
        &session,
        ReadRequest {
            path: WorkdirPath::new("item.txt").unwrap(),
            offset: 0,
            limit: 10,
            max_bytes: 1024,
        },
    )
    .await
    .unwrap();
    WorkdirSession::edit(
        &session,
        EditRequest {
            path: WorkdirPath::new("item.txt").unwrap(),
            old_string: "original".to_string(),
            new_string: "changed".to_string(),
            replace_all: false,
            expected_hash: observed.content_hash,
        },
    )
    .await
    .unwrap();
    WorkdirSession::write(
        &session,
        WriteRequest {
            path: WorkdirPath::new("created.txt").unwrap(),
            content: b"created".to_vec(),
            expected_hash: None,
        },
    )
    .await
    .unwrap();

    assert_eq!(
        std::fs::read_to_string(root.path().join("item.txt")).unwrap(),
        "changed"
    );
    assert_eq!(
        std::fs::read_to_string(root.path().join("created.txt")).unwrap(),
        "created"
    );
    let command = WorkdirSession::start_command(
        &session,
        CommandRequest {
            start_id: uuid::Uuid::now_v7().to_string(),
            transport_byte_budget: crate::MAX_COMMAND_TRANSPORT_BYTES,
            command: "touch command-ran".to_string(),
            timeout_secs: 1,

            cwd: WorkdirPath::root(),

            tool_call_id: None,
        },
    )
    .await
    .unwrap_err();
    assert!(matches!(
        command,
        WorkdirError::Unsupported(WorkdirSessionCapability::Command)
    ));
    assert!(!root.path().join("command-ran").exists());
}

#[tokio::test]
async fn external_command_permission_is_explicit_and_independent_from_file_access() {
    let root = tempfile::tempdir().unwrap();
    std::fs::write(root.path().join("item.txt"), "private").unwrap();
    let pinned = ExternalWorkdirRoot::pin(root.path()).unwrap();
    let session = LocalWorkdirSession::external_with_capabilities_pinned(
        Workdir::new("external-workdir-command"),
        pinned,
        BoundedReadLimits::new(4096, 1024).unwrap(),
        WorkdirSessionCapabilities::COMMAND_ONLY,
    )
    .unwrap()
    .with_command_host(crate::CommandHost::unconfined())
    .unwrap();

    assert_eq!(
        session.capabilities(),
        WorkdirSessionCapabilities::COMMAND_ONLY
    );
    assert!(matches!(
        session
            .read(ReadRequest {
                path: WorkdirPath::new("item.txt").unwrap(),
                offset: 0,
                limit: 10,
                max_bytes: 1024,
            })
            .await,
        Err(WorkdirError::Unsupported(WorkdirSessionCapability::Read))
    ));

    let handle = session
        .start_command(CommandRequest {
            start_id: uuid::Uuid::now_v7().to_string(),
            transport_byte_budget: crate::MAX_COMMAND_TRANSPORT_BYTES,
            command: "printf command-ok".to_string(),
            timeout_secs: 5,

            cwd: WorkdirPath::root(),

            tool_call_id: None,
        })
        .await
        .unwrap();
    let output = session
        .collect_command_output(CommandOutputRequest {
            handle,
            cursor: 0,
            limit: 1024,
            wait: true,
        })
        .await
        .unwrap();
    assert_eq!(output.content, "command-ok");
    assert_eq!(output.exit_code, Some(0));
}

#[test]
fn external_write_category_never_implicitly_enables_read() {
    let root = tempfile::tempdir().unwrap();
    let pinned = ExternalWorkdirRoot::pin(root.path()).unwrap();
    let error = LocalWorkdirSession::external_with_capabilities_pinned(
        Workdir::new("external-workdir-invalid-write"),
        pinned,
        BoundedReadLimits::new(4096, 1024).unwrap(),
        WorkdirSessionCapabilities::WRITE_ONLY,
    )
    .unwrap_err();
    assert!(error.to_string().contains("WRITE requires READ"));
}

#[tokio::test]
async fn common_dispatcher_preserves_operation_result_pairing_and_capabilities() {
    let root = tempfile::tempdir().unwrap();
    std::fs::write(root.path().join("item.txt"), "visible").unwrap();
    let session = external_session(&root, BoundedReadLimits::new(4096, 1024).unwrap());

    let result = dispatch_workdir_session_operation(
        &session,
        WorkdirSessionOperation::Read(ReadRequest {
            path: WorkdirPath::new("item.txt").unwrap(),
            offset: 0,
            limit: 10,
            max_bytes: 1024,
        }),
    )
    .await
    .unwrap();
    assert!(matches!(
        result,
        WorkdirSessionOperationResult::Read(ref result) if result.bytes == b"visible"
    ));

    let error = dispatch_workdir_session_operation(
        &session,
        WorkdirSessionOperation::Write(WriteRequest {
            path: WorkdirPath::new("item.txt").unwrap(),
            content: b"blocked".to_vec(),
            expected_hash: None,
        }),
    )
    .await
    .unwrap_err();
    assert!(matches!(
        error,
        WorkdirError::Unsupported(WorkdirSessionCapability::Write)
    ));
}

#[tokio::test]
async fn external_local_provider_rejects_absolute_and_parent_paths() {
    let root = tempfile::tempdir().unwrap();
    let outside = tempfile::NamedTempFile::new().unwrap();
    let session = external_session(&root, BoundedReadLimits::new(4096, 1024).unwrap());

    assert!(WorkdirPath::new("../outside.txt").is_err());
    let absolute = WorkdirPath::new_scoped(outside.path().to_string_lossy()).unwrap();
    let error = WorkdirSession::read(
        &session,
        ReadRequest {
            path: absolute,
            offset: 0,
            limit: 10,
            max_bytes: 1024,
        },
    )
    .await
    .unwrap_err();
    assert!(matches!(error, WorkdirError::InvalidPath(_)));
}

#[tokio::test]
async fn external_local_provider_enforces_source_and_response_bounds() {
    let root = tempfile::tempdir().unwrap();
    std::fs::write(root.path().join("large.log"), vec![b'x'; 2048]).unwrap();
    std::fs::write(root.path().join("small.log"), b"0123456789\n").unwrap();
    let session = external_session(&root, BoundedReadLimits::new(1024, 4).unwrap());

    let error = WorkdirSession::read(
        &session,
        ReadRequest {
            path: WorkdirPath::new("large.log").unwrap(),
            offset: 0,
            limit: 10,
            max_bytes: usize::MAX,
        },
    )
    .await
    .unwrap_err();
    assert!(matches!(error, WorkdirError::InvalidArgument(_)));

    let bounded = WorkdirSession::read(
        &session,
        ReadRequest {
            path: WorkdirPath::new("small.log").unwrap(),
            offset: 0,
            limit: 10,
            max_bytes: usize::MAX,
        },
    )
    .await
    .unwrap();
    assert_eq!(bounded.bytes, b"0123");
    assert!(bounded.truncated);
}

#[cfg(unix)]
#[tokio::test]
async fn external_local_provider_rejects_symlink_roots_and_traversal() {
    use std::os::unix::fs::symlink;

    let root = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    std::fs::write(outside.path().join("secret.txt"), "secret").unwrap();
    symlink(
        outside.path().join("secret.txt"),
        root.path().join("outside.txt"),
    )
    .unwrap();
    std::fs::write(root.path().join("inside.txt"), "inside").unwrap();
    symlink(
        root.path().join("inside.txt"),
        root.path().join("inside-link.txt"),
    )
    .unwrap();
    let session = external_session(&root, BoundedReadLimits::new(4096, 1024).unwrap());

    for path in ["outside.txt", "inside-link.txt"] {
        let error = WorkdirSession::read(
            &session,
            ReadRequest {
                path: WorkdirPath::new(path).unwrap(),
                offset: 0,
                limit: 10,
                max_bytes: 1024,
            },
        )
        .await
        .unwrap_err();
        let classification = match &error {
            WorkdirError::DenialContext { source, .. } => source.as_ref(),
            error => error,
        };
        assert_ne!(
            error.denial_reason(),
            Some(crate::WorkdirDenialReason::OsPermissionDenied)
        );
        assert!(
            matches!(
                classification,
                WorkdirError::SymlinkOutOfScope { .. } | WorkdirError::OutOfScope(_)
            ),
            "unexpected error for {path}: {error:?}"
        );
    }

    let parent = tempfile::tempdir().unwrap();
    let root_link = parent.path().join("shared-root");
    symlink(root.path(), &root_link).unwrap();
    let error = LocalWorkdirSession::external_read_only(
        Workdir::new("external-workdir-2"),
        &root_link,
        BoundedReadLimits::new(4096, 1024).unwrap(),
    )
    .unwrap_err();
    assert_eq!(
        error.denial_reason(),
        Some(crate::WorkdirDenialReason::ExternalRootSymlink)
    );
    assert!(matches!(error, WorkdirError::Denied(_)));
}

#[cfg(unix)]
#[tokio::test]
async fn external_read_write_provider_rejects_symlink_mutation_escape() {
    use std::os::unix::fs::symlink;

    let root = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    std::fs::write(outside.path().join("secret.txt"), "secret").unwrap();
    symlink(
        outside.path().join("secret.txt"),
        root.path().join("outside.txt"),
    )
    .unwrap();
    let session = LocalWorkdirSession::external_read_write(
        Workdir::new("external-workdir-rw-symlink"),
        root.path(),
        BoundedReadLimits::new(4096, 1024).unwrap(),
    )
    .unwrap();

    let error = WorkdirSession::write(
        &session,
        WriteRequest {
            path: WorkdirPath::new("outside.txt").unwrap(),
            content: b"escaped".to_vec(),
            expected_hash: None,
        },
    )
    .await
    .unwrap_err();
    let classification = match &error {
        WorkdirError::DenialContext { source, .. } => source.as_ref(),
        error => error,
    };
    assert_ne!(
        error.denial_reason(),
        Some(crate::WorkdirDenialReason::OsPermissionDenied)
    );
    assert!(
        matches!(
            classification,
            WorkdirError::SymlinkOutOfScope { .. }
                | WorkdirError::OutOfScope(_)
                | WorkdirError::Denied(_)
        ),
        "unexpected error: {error:?}"
    );
    assert_eq!(
        std::fs::read_to_string(outside.path().join("secret.txt")).unwrap(),
        "secret"
    );
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn external_grep_honors_ignore_files_below_search_root() {
    let root = tempfile::tempdir().unwrap();
    for (directory, ignore_file) in [
        ("search/gitignore-rules", ".gitignore"),
        ("search/ignore-rules", ".ignore"),
    ] {
        let directory = root.path().join(directory);
        std::fs::create_dir_all(&directory).unwrap();
        std::fs::write(directory.join(ignore_file), "ignored.txt\n").unwrap();
        std::fs::write(directory.join("ignored.txt"), "needle ignored\n").unwrap();
        std::fs::write(directory.join("visible.txt"), "needle visible\n").unwrap();
    }
    let session = external_session(&root, BoundedReadLimits::new(4096, 1024).unwrap());

    let result = WorkdirSession::grep(
        &session,
        GrepRequest {
            pattern: "needle".to_string(),
            path: WorkdirPath::new("search").unwrap(),
            glob: Some("*.txt".to_string()),
            file_type: None,
            case_insensitive: false,
            before_context: 0,
            after_context: 0,
            multiline: false,
            output_mode: GrepOutputMode::FilesWithMatches,
            limit: 10,
            offset: 0,
        },
    )
    .await
    .unwrap();

    assert!(result.output.contains("search/gitignore-rules/visible.txt"));
    assert!(result.output.contains("search/ignore-rules/visible.txt"));
    assert!(!result.output.contains("ignored.txt"));
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn external_grep_honors_gitignore_above_a_nested_search_root() {
    let root = tempfile::tempdir().unwrap();
    std::fs::create_dir(root.path().join("nested")).unwrap();
    std::fs::write(root.path().join(".gitignore"), "nested/ignored.txt\n").unwrap();
    std::fs::write(root.path().join("nested/ignored.txt"), "needle ignored\n").unwrap();
    std::fs::write(root.path().join("nested/visible.txt"), "needle visible\n").unwrap();
    let session = external_session(&root, BoundedReadLimits::new(4096, 1024).unwrap());

    let result = WorkdirSession::grep(
        &session,
        GrepRequest {
            pattern: "needle".to_string(),
            path: WorkdirPath::new("nested").unwrap(),
            glob: Some("*.txt".to_string()),
            file_type: None,
            case_insensitive: false,
            before_context: 0,
            after_context: 0,
            multiline: false,
            output_mode: GrepOutputMode::FilesWithMatches,
            limit: 10,
            offset: 0,
        },
    )
    .await
    .unwrap();

    assert!(result.output.contains("nested/visible.txt"));
    assert!(!result.output.contains("nested/ignored.txt"));

    std::fs::write(root.path().join(".gitignore"), "nested/\n").unwrap();
    let explicit_ignored_root = WorkdirSession::grep(
        &session,
        GrepRequest {
            pattern: "needle".to_string(),
            path: WorkdirPath::new("nested").unwrap(),
            glob: Some("*.txt".to_string()),
            file_type: None,
            case_insensitive: false,
            before_context: 0,
            after_context: 0,
            multiline: false,
            output_mode: GrepOutputMode::FilesWithMatches,
            limit: 10,
            offset: 0,
        },
    )
    .await
    .unwrap();
    assert!(explicit_ignored_root.output.contains("nested/visible.txt"));
    assert!(explicit_ignored_root.output.contains("nested/ignored.txt"));

    let outside = tempfile::tempdir().unwrap();
    std::fs::write(outside.path().join("ignore-rules"), "nested/visible.txt\n").unwrap();
    std::fs::remove_file(root.path().join(".gitignore")).unwrap();
    std::os::unix::fs::symlink(
        outside.path().join("ignore-rules"),
        root.path().join(".gitignore"),
    )
    .unwrap();
    let glob_with_symlinked_ignore = WorkdirSession::glob(
        &session,
        GlobRequest {
            pattern: "*.txt".to_string(),
            path: WorkdirPath::new("").unwrap(),
            limit: 10,
        },
    )
    .await
    .unwrap();
    assert!(
        glob_with_symlinked_ignore
            .paths
            .iter()
            .any(|path| path.as_str() == "nested/visible.txt")
    );
    let symlink_error = WorkdirSession::grep(
        &session,
        GrepRequest {
            pattern: "needle".to_string(),
            path: WorkdirPath::new("nested").unwrap(),
            glob: Some("*.txt".to_string()),
            file_type: None,
            case_insensitive: false,
            before_context: 0,
            after_context: 0,
            multiline: false,
            output_mode: GrepOutputMode::FilesWithMatches,
            limit: 10,
            offset: 0,
        },
    )
    .await
    .unwrap_err();
    let classification = match &symlink_error {
        WorkdirError::DenialContext { source, .. } => source.as_ref(),
        error => error,
    };
    assert!(matches!(classification, WorkdirError::OutOfScope(_)));
    assert_ne!(
        symlink_error.denial_reason(),
        Some(crate::WorkdirDenialReason::OsPermissionDenied)
    );
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn external_local_provider_keeps_pre_grant_root_when_path_changes_before_session_creation() {
    let parent = tempfile::tempdir().unwrap();
    let approved = parent.path().join("shared");
    std::fs::create_dir(&approved).unwrap();
    std::fs::write(approved.join("approved.txt"), "approved needle").unwrap();

    // This is the CLI's approval/open boundary. Remote grant creation happens
    // only after this descriptor has been pinned.
    let pinned = ExternalWorkdirRoot::pin(&approved).unwrap();
    std::fs::rename(&approved, parent.path().join("approved-original")).unwrap();
    std::fs::create_dir(&approved).unwrap();
    std::fs::write(approved.join("replacement.txt"), "replacement needle").unwrap();

    let session = LocalWorkdirSession::external_read_only_pinned(
        Workdir::new("external-workdir-pre-grant-pin"),
        pinned,
        BoundedReadLimits::new(4096, 1024).unwrap(),
    )
    .unwrap();
    let read = WorkdirSession::read(
        &session,
        ReadRequest {
            path: WorkdirPath::new("approved.txt").unwrap(),
            offset: 0,
            limit: 10,
            max_bytes: 1024,
        },
    )
    .await
    .unwrap();
    assert_eq!(read.bytes, b"approved needle");

    let glob = WorkdirSession::glob(
        &session,
        GlobRequest {
            pattern: "*.txt".to_string(),
            path: WorkdirPath::new("").unwrap(),
            limit: 10,
        },
    )
    .await
    .unwrap();
    assert_eq!(
        glob.paths
            .iter()
            .map(|path| path.as_str())
            .collect::<Vec<_>>(),
        vec!["approved.txt"]
    );

    let grep = WorkdirSession::grep(
        &session,
        GrepRequest {
            pattern: "needle".to_string(),
            path: WorkdirPath::new("").unwrap(),
            glob: Some("*.txt".to_string()),
            file_type: None,
            case_insensitive: false,
            before_context: 0,
            after_context: 0,
            multiline: false,
            output_mode: GrepOutputMode::FilesWithMatches,
            limit: 10,
            offset: 0,
        },
    )
    .await
    .unwrap();
    assert!(grep.output.contains("approved.txt"));
    assert!(!grep.output.contains("replacement.txt"));

    let outside = tempfile::tempdir().unwrap();
    std::fs::write(outside.path().join("secret.txt"), "secret needle").unwrap();
    std::fs::remove_file(approved.join("replacement.txt")).unwrap();
    std::fs::remove_dir(&approved).unwrap();
    std::os::unix::fs::symlink(outside.path(), &approved).unwrap();

    let glob_after_symlink_swap = WorkdirSession::glob(
        &session,
        GlobRequest {
            pattern: "*.txt".to_string(),
            path: WorkdirPath::new("").unwrap(),
            limit: 10,
        },
    )
    .await
    .unwrap();
    assert_eq!(
        glob_after_symlink_swap
            .paths
            .iter()
            .map(|path| path.as_str())
            .collect::<Vec<_>>(),
        vec!["approved.txt"]
    );
    let grep_after_symlink_swap = WorkdirSession::grep(
        &session,
        GrepRequest {
            pattern: "needle".to_string(),
            path: WorkdirPath::new("").unwrap(),
            glob: Some("*.txt".to_string()),
            file_type: None,
            case_insensitive: false,
            before_context: 0,
            after_context: 0,
            multiline: false,
            output_mode: GrepOutputMode::FilesWithMatches,
            limit: 10,
            offset: 0,
        },
    )
    .await
    .unwrap();
    assert!(grep_after_symlink_swap.output.contains("approved.txt"));
    assert!(!grep_after_symlink_swap.output.contains("secret.txt"));
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn external_read_write_uses_pinned_root_for_conflict_and_commit() {
    let parent = tempfile::tempdir().unwrap();
    let approved = parent.path().join("shared");
    let approved_original = parent.path().join("approved-original");
    std::fs::create_dir(&approved).unwrap();
    std::fs::write(approved.join("item.txt"), "approved").unwrap();
    let session = LocalWorkdirSession::external_read_write(
        Workdir::new("external-workdir-pinned-rw"),
        &approved,
        BoundedReadLimits::EXTERNAL_DEFAULT,
    )
    .unwrap();

    std::fs::rename(&approved, &approved_original).unwrap();
    std::fs::create_dir(&approved).unwrap();

    let conflict = WorkdirSession::write(
        &session,
        WriteRequest {
            path: WorkdirPath::new("item.txt").unwrap(),
            content: b"unexpected".to_vec(),
            expected_hash: None,
        },
    )
    .await
    .unwrap_err();
    assert!(matches!(conflict, WorkdirError::Conflict(_)));
    assert_eq!(
        std::fs::read_to_string(approved_original.join("item.txt")).unwrap(),
        "approved"
    );
    assert!(!approved.join("item.txt").exists());

    let observed = WorkdirSession::read(
        &session,
        ReadRequest {
            path: WorkdirPath::new("item.txt").unwrap(),
            offset: 0,
            limit: 10,
            max_bytes: 1024,
        },
    )
    .await
    .unwrap();
    WorkdirSession::write(
        &session,
        WriteRequest {
            path: WorkdirPath::new("item.txt").unwrap(),
            content: b"updated".to_vec(),
            expected_hash: Some(observed.content_hash),
        },
    )
    .await
    .unwrap();
    assert_eq!(
        std::fs::read_to_string(approved_original.join("item.txt")).unwrap(),
        "updated"
    );
    assert!(!approved.join("item.txt").exists());
}

#[tokio::test]
async fn external_read_write_rejects_oversized_preimages_and_edit_results_before_commit() {
    let root = tempfile::tempdir().unwrap();
    let limit = crate::external::MAX_EXTERNAL_WRITE_BYTES;
    let oversized_content = vec![b'x'; limit + 1];
    std::fs::write(root.path().join("oversized.txt"), &oversized_content).unwrap();
    std::fs::write(root.path().join("growth.txt"), vec![b'x'; limit]).unwrap();
    let high_replacement_content = vec![b'x'; crate::external::MAX_EXTERNAL_RESULT_ITEMS + 1];
    std::fs::write(
        root.path().join("high-replacements.txt"),
        &high_replacement_content,
    )
    .unwrap();
    let session = LocalWorkdirSession::external_read_write(
        Workdir::new("external-workdir-bounded-rw"),
        root.path(),
        BoundedReadLimits::EXTERNAL_DEFAULT,
    )
    .unwrap();

    let oversized_observed = WorkdirSession::read(
        &session,
        ReadRequest {
            path: WorkdirPath::new("oversized.txt").unwrap(),
            offset: 0,
            limit: 1,
            max_bytes: 1,
        },
    )
    .await
    .unwrap();
    let write_error = WorkdirSession::write(
        &session,
        WriteRequest {
            path: WorkdirPath::new("oversized.txt").unwrap(),
            content: b"small".to_vec(),
            expected_hash: Some(oversized_observed.content_hash),
        },
    )
    .await
    .unwrap_err();
    assert!(matches!(write_error, WorkdirError::InvalidArgument(_)));
    assert_eq!(
        std::fs::read(root.path().join("oversized.txt")).unwrap(),
        oversized_content
    );
    let edit_error = WorkdirSession::edit(
        &session,
        EditRequest {
            path: WorkdirPath::new("oversized.txt").unwrap(),
            old_string: "x".to_string(),
            new_string: "y".to_string(),
            replace_all: false,
            expected_hash: oversized_observed.content_hash,
        },
    )
    .await
    .unwrap_err();
    assert!(matches!(edit_error, WorkdirError::InvalidArgument(_)));
    assert_eq!(
        std::fs::read(root.path().join("oversized.txt")).unwrap(),
        oversized_content
    );

    let growth_observed = WorkdirSession::read(
        &session,
        ReadRequest {
            path: WorkdirPath::new("growth.txt").unwrap(),
            offset: 0,
            limit: 1,
            max_bytes: 1,
        },
    )
    .await
    .unwrap();
    let growth_error = WorkdirSession::edit(
        &session,
        EditRequest {
            path: WorkdirPath::new("growth.txt").unwrap(),
            old_string: "x".to_string(),
            new_string: "yy".to_string(),
            replace_all: true,
            expected_hash: growth_observed.content_hash,
        },
    )
    .await
    .unwrap_err();
    assert!(matches!(growth_error, WorkdirError::InvalidArgument(_)));
    assert_eq!(
        std::fs::read(root.path().join("growth.txt")).unwrap(),
        vec![b'x'; limit]
    );

    let high_replacement_observed = WorkdirSession::read(
        &session,
        ReadRequest {
            path: WorkdirPath::new("high-replacements.txt").unwrap(),
            offset: 0,
            limit: 1,
            max_bytes: 1,
        },
    )
    .await
    .unwrap();
    let high_replacement_error = WorkdirSession::edit(
        &session,
        EditRequest {
            path: WorkdirPath::new("high-replacements.txt").unwrap(),
            old_string: "x".to_string(),
            new_string: "y".to_string(),
            replace_all: true,
            expected_hash: high_replacement_observed.content_hash,
        },
    )
    .await
    .unwrap_err();
    assert!(matches!(
        high_replacement_error,
        WorkdirError::InvalidArgument(_)
    ));
    assert_eq!(
        std::fs::read(root.path().join("high-replacements.txt")).unwrap(),
        high_replacement_content
    );
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn external_local_provider_pins_the_approved_root_across_directory_replacement() {
    let parent = tempfile::tempdir().unwrap();
    let approved = parent.path().join("shared");
    std::fs::create_dir(&approved).unwrap();
    std::fs::write(approved.join("item.txt"), "approved").unwrap();
    let session = LocalWorkdirSession::external_read_only(
        Workdir::new("external-workdir-pinned-root"),
        &approved,
        BoundedReadLimits::new(4096, 1024).unwrap(),
    )
    .unwrap();

    std::fs::rename(&approved, parent.path().join("approved-original")).unwrap();
    std::fs::create_dir(&approved).unwrap();
    std::fs::write(approved.join("item.txt"), "replacement").unwrap();

    let read = WorkdirSession::read(
        &session,
        ReadRequest {
            path: WorkdirPath::new("item.txt").unwrap(),
            offset: 0,
            limit: 10,
            max_bytes: 1024,
        },
    )
    .await
    .unwrap();
    assert_eq!(read.bytes, b"approved");
}
