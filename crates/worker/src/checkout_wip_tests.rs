//! Exercises native checkout interactions through the real WIP Client/HTTP codec.
use super::*;
use tempfile::TempDir;
use workdir::{
    LocalWorkdirSession, WorkdirAttachmentAlias, WorkdirSessionCapabilities, WorkdirSessionHandle,
    WorkdirSessionRouter,
};

fn session(dir: &TempDir, read_only: bool) -> WorkdirSessionHandle {
    let caps = if read_only {
        WorkdirSessionCapabilities::READ_ONLY
    } else {
        WorkdirSessionCapabilities::READ_WRITE
    };
    Arc::new(LocalWorkdirSession::materialized(
        dir.path().to_path_buf(),
        dir.path().to_path_buf(),
        manifest::SharedScope::new(manifest::Scope::writable(dir.path()).unwrap()),
        caps,
    ))
}
fn runtime(router: Arc<WorkdirSessionRouter>, enabled: bool, read_only: bool) -> WipRuntime {
    let mut registry = WipMountRegistry::new();
    crate::checkout::mount_checkouts(
        &mut registry,
        router,
        tools::Tracker::new(),
        enabled,
        read_only,
    )
    .unwrap();
    WipRuntime::new(
        WipHost::new(registry),
        SecurityContext::new("checkout-test-worker"),
        0,
    )
    .unwrap()
}
async fn interface(r: &WipRuntime, path: &str) -> wip_protocol::InterfaceReference {
    r.tree(path.into(), 0, true).await.unwrap();
    let p = r.host.projection_live(path).await.unwrap().unwrap();
    r.prepare_call_observations(path.into(), true)
        .await
        .unwrap();
    p.interface
}
pub(super) fn contract(operation: &str) -> crate::file_operation::Contract {
    use crate::file_operation::Contract as C;
    match operation {
        "read" => C::ReadLines,
        "search" => C::SearchText,
        "edit" => C::Edit,
        "write" => C::Write,
        "list" => C::List,
        "glob" => C::Glob,
        "grep" => C::Grep,
        "create_file" => C::CreateFile,
        _ => panic!("unknown file operation {operation}"),
    }
}
async fn call(
    r: &WipRuntime,
    path: &str,
    operation: &str,
    args: Json,
) -> Result<ToolOutput, ToolError> {
    interface(r, path).await;
    let i = contract(operation).reference();
    r.call(path.into(), i, operation.into(), args, Default::default())
        .await
}

#[tokio::test]
async fn checkout_wip_search_preserves_root_and_nested_ignore_rules_and_links() {
    let dir = TempDir::new().unwrap();
    std::fs::create_dir(dir.path().join(".git")).unwrap();
    std::fs::create_dir(dir.path().join("nested")).unwrap();
    for (name, content) in [
        (".ignore", "root-denied.txt\npriority.txt\n"),
        (".gitignore", "git-denied.txt\n"),
        ("nested/.gitignore", "!priority.txt\nnested-denied.txt\n"),
    ] {
        std::fs::write(dir.path().join(name), content).unwrap();
    }
    for name in [
        "visible.txt",
        "root-denied.txt",
        "git-denied.txt",
        "nested/visible.txt",
        "nested/root-denied.txt",
        "nested/git-denied.txt",
        "nested/priority.txt",
        "nested/nested-denied.txt",
    ] {
        std::fs::write(dir.path().join(name), "needle fixture\n").unwrap();
    }
    let source = session(&dir, false);
    let router = Arc::new(WorkdirSessionRouter::new());
    router
        .attach(WorkdirAttachmentAlias::new("main").unwrap(), source.clone())
        .unwrap();
    let r = runtime(router, true, false);
    for base in ["", "nested"] {
        let ordinary = source
            .glob(workdir::GlobRequest {
                path: workdir::WorkdirPath::new(base).unwrap(),
                pattern: "**/*.txt".into(),
                limit: 100,
            })
            .await
            .unwrap();
        let expected = ordinary
            .paths
            .iter()
            .map(|path| format!("/checkouts/main/{}", path.as_str()))
            .collect::<Vec<_>>();
        assert_eq!(expected.len(), if base.is_empty() { 2 } else { 1 });
        let route = if base.is_empty() {
            "/checkouts/main"
        } else {
            "/checkouts/main/nested"
        };
        for (operation, args) in [
            ("glob", json!({"pattern":"**/*.txt"})),
            (
                "grep",
                json!({"pattern":"needle","output_mode":"files_with_matches"}),
            ),
        ] {
            let output = call(&r, route, operation, args).await.unwrap();
            let result: Json = serde_json::from_str(output.content.as_deref().unwrap()).unwrap();
            let mut paths = result["items"]
                .as_array()
                .unwrap()
                .iter()
                .map(|item| item["entry"].as_str().unwrap().to_string())
                .collect::<Vec<_>>();
            // Grep retains traversal order; Glob sorts its result paths.
            paths.sort();
            assert_eq!(paths, expected, "{operation} at {route}");
            for path in paths {
                assert!(r.host.projection_live(&path).await.unwrap().is_some());
            }
            assert!(!output.content.unwrap().contains("denied.txt"));
        }
    }
}

#[tokio::test]
async fn checkout_wip_native_roundtrip_search_read_edit_write_create() {
    let dir = TempDir::new().unwrap();
    std::fs::create_dir_all(dir.path().join("src/deep")).unwrap();
    std::fs::write(
        dir.path().join("src/deep/a.txt"),
        "first\nneedle needle\nlast\n",
    )
    .unwrap();
    let router = Arc::new(WorkdirSessionRouter::new());
    router
        .attach(
            WorkdirAttachmentAlias::new("main").unwrap(),
            session(&dir, false),
        )
        .unwrap();
    let r = runtime(router, true, false);
    let root = r.host.observe_live("/", 2).await.unwrap();
    assert_eq!(root.children.unwrap()[0].object.name, "checkouts");
    let file = "/checkouts/main/src/deep/a.txt";
    let glob = call(&r, "/checkouts/main", "glob", json!({"pattern":"**/*.txt"}))
        .await
        .unwrap();
    assert!(glob.content.unwrap().contains(file));
    let grep = call(
        &r,
        "/checkouts/main/src",
        "grep",
        json!({"pattern":"needle","output_mode":"files_with_matches"}),
    )
    .await
    .unwrap();
    let grep_result: Json = serde_json::from_str(grep.content.as_deref().unwrap()).unwrap();
    assert_eq!(grep_result["items"][0]["entry"], file);
    let followed = grep_result["items"][0]["entry"].as_str().unwrap();
    assert_eq!(followed, file);
    assert!(
        call(
            &r,
            file,
            "edit",
            json!({"old_string":"needle","new_string":"done"})
        )
        .await
        .is_err()
    );
    let read = call(&r, file, "read", json!({"offset":1,"limit":1}))
        .await
        .unwrap();
    assert!(read.content.unwrap().contains("needle needle"));
    assert!(
        call(
            &r,
            file,
            "edit",
            json!({"old_string":"needle","new_string":"done"})
        )
        .await
        .is_err()
    );
    call(
        &r,
        file,
        "edit",
        json!({"old_string":"needle","new_string":"done","replace_all":true}),
    )
    .await
    .unwrap();
    assert_eq!(
        std::fs::read_to_string(dir.path().join("src/deep/a.txt")).unwrap(),
        "first\ndone done\nlast\n"
    );
    call(&r, file, "write", json!({"content":"saved\n"}))
        .await
        .unwrap();
    let reread = call(&r, file, "read", json!({})).await.unwrap();
    assert!(reread.content.unwrap().contains("saved"));
    call(
        &r,
        "/checkouts/main/src",
        "create_file",
        json!({"path":"new/deeper.txt","content":"created\n"}),
    )
    .await
    .unwrap();
    assert_eq!(
        std::fs::read_to_string(dir.path().join("src/new/deeper.txt")).unwrap(),
        "created\n"
    );
    assert!(
        call(
            &r,
            "/checkouts/main/src",
            "create_file",
            json!({"path":"new/deeper.txt","content":"overwrite"})
        )
        .await
        .is_err()
    );
    call(&r, "/checkouts/main/src/new/deeper.txt", "read", json!({}))
        .await
        .unwrap();
}

#[tokio::test]
async fn checkout_wip_multiple_aliases_read_only_and_escape_rejection() {
    let a = TempDir::new().unwrap();
    let b = TempDir::new().unwrap();
    std::fs::write(a.path().join("a.txt"), "A").unwrap();
    std::fs::write(b.path().join("b.txt"), "B").unwrap();
    let router = Arc::new(WorkdirSessionRouter::new());
    router
        .attach(
            WorkdirAttachmentAlias::new("a").unwrap(),
            session(&a, false),
        )
        .unwrap();
    router
        .attach(WorkdirAttachmentAlias::new("b").unwrap(), session(&b, true))
        .unwrap();
    let r = runtime(router, true, false);
    let observed = r.host.observe_live("/checkouts", 2).await.unwrap();
    assert_eq!(observed.children.unwrap().len(), 2);
    let bfile = r
        .host
        .projection_live("/checkouts/b/b.txt")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        bfile
            .descriptor
            .operations
            .iter()
            .map(|o| o.name.as_str())
            .collect::<Vec<_>>(),
        vec!["read"]
    );
    assert!(
        r.host
            .projection_live("/checkouts/b/a.txt")
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        r.host
            .projection_live("/checkouts/a/../b/b.txt")
            .await
            .is_err()
    );
    assert!(
        call(
            &r,
            "/checkouts/a",
            "glob",
            json!({"pattern":"*","path":"../b"})
        )
        .await
        .is_err()
    );
    assert!(
        call(
            &r,
            "/checkouts/a",
            "create_file",
            json!({"path":"/outside.txt","content":"bad"})
        )
        .await
        .is_err()
    );
    assert!(
        call(
            &r,
            "/checkouts/a/a.txt",
            "read",
            json!({"target_workdir":"b"})
        )
        .await
        .is_err()
    );
    assert!(
        call(
            &r,
            "/checkouts/a/a.txt",
            "read",
            json!({"file_path":"b.txt"})
        )
        .await
        .is_err()
    );
}

#[tokio::test]
async fn checkout_wip_detach_alias_reuse_and_restore_fence_old_references() {
    let a = TempDir::new().unwrap();
    let b = TempDir::new().unwrap();
    std::fs::write(a.path().join("file.txt"), "same").unwrap();
    std::fs::write(b.path().join("file.txt"), "same").unwrap();
    let router = Arc::new(WorkdirSessionRouter::new());
    let alias = WorkdirAttachmentAlias::new("main").unwrap();
    router.attach(alias.clone(), session(&a, false)).unwrap();
    let r = runtime(router.clone(), true, false);
    let path = "/checkouts/main/file.txt";
    call(&r, path, "read", json!({})).await.unwrap();
    let old = r.host.projection_live(path).await.unwrap().unwrap();
    router.detach(&alias).await.unwrap();
    assert!(r.host.projection_live(path).await.unwrap().is_none());
    assert_eq!(
        r.host
            .fetch_interface_live(&old.interface)
            .await
            .unwrap()
            .validator,
        old.interface_validator
    );
    router.attach(alias, session(&b, false)).unwrap();
    let new = r.host.projection_live(path).await.unwrap().unwrap();
    assert_eq!(old.interface, new.interface);
    assert_ne!(old.object.validator, new.object.validator);
    assert_eq!(
        r.host
            .fetch_interface_live(&old.interface)
            .await
            .unwrap()
            .validator,
        old.interface_validator
    );
    assert!(
        call(
            &r,
            path,
            "write",
            json!({"content":"must read new attachment"})
        )
        .await
        .is_err()
    );
    let restored = runtime(router, true, false);
    let next = restored.host.projection_live(path).await.unwrap().unwrap();
    assert_eq!(new.interface, next.interface);
    assert_ne!(new.object.validator, next.object.validator);
    assert_eq!(
        restored
            .host
            .fetch_interface_live(&new.interface)
            .await
            .unwrap()
            .validator,
        new.interface_validator
    );
    assert_eq!(
        std::fs::read_to_string(b.path().join("file.txt")).unwrap(),
        "same"
    );
}

#[tokio::test]
async fn checkout_wip_provider_validator_rejects_same_content_inode_substitution() {
    let dir = TempDir::new().unwrap();
    std::fs::write(dir.path().join("file.txt"), "same").unwrap();
    let router = Arc::new(WorkdirSessionRouter::new());
    router
        .attach(
            WorkdirAttachmentAlias::new("main").unwrap(),
            session(&dir, false),
        )
        .unwrap();
    let r = runtime(router, true, false);
    let path = "/checkouts/main/file.txt";
    call(&r, path, "read", json!({})).await.unwrap();
    let p = r.host.projection_live(path).await.unwrap().unwrap();
    std::fs::write(dir.path().join("replacement"), "same").unwrap();
    std::fs::rename(dir.path().join("replacement"), dir.path().join("file.txt")).unwrap();
    // Call the captured handler directly: provider must reject even if Host validation was earlier.
    let out = p
        .handler
        .call(
            "write",
            &BTreeMap::from([("content".into(), Value::String("bad".into()))]),
            WipCallContext {
                result_namespaces: Default::default(),
                execution: Default::default(),
                security_context: "checkout-test-worker".into(),
            },
        )
        .await;
    let Err(WipOperationError::ProtocolWithFailure { error, failure }) = out else {
        panic!("stale provider validator must retain its rejection and cause")
    };
    assert_eq!(error.code, ProtocolErrorCode::ValidatorMismatch);
    let report: serde_json::Value =
        serde_json::from_str(failure.content.as_deref().unwrap()).unwrap();
    assert_eq!(report["failure"]["details"]["classification"], "conflict");
    assert_eq!(report["result"]["conflict_code"], "checkout_stale");
    assert_eq!(report["result"]["error_class"], "structured_conflict");
    assert_eq!(
        std::fs::read_to_string(dir.path().join("file.txt")).unwrap(),
        "same"
    );
}

#[tokio::test]
async fn checkout_read_only_feature_hides_and_rejects_mutations_on_writable_provider() {
    use crate::file_operation::Contract;
    let dir = TempDir::new().unwrap();
    std::fs::write(dir.path().join("file.txt"), "original").unwrap();
    let router = Arc::new(WorkdirSessionRouter::new());
    router
        .attach(
            WorkdirAttachmentAlias::new("main").unwrap(),
            session(&dir, false),
        )
        .unwrap();
    let r = runtime(router, true, true);
    let file = r
        .host
        .projection_live("/checkouts/main/file.txt")
        .await
        .unwrap()
        .unwrap();
    assert!(
        file.object
            .interfaces
            .contains(&Contract::ReadLines.reference())
    );
    assert!(
        !file
            .object
            .interfaces
            .contains(&Contract::Write.reference())
    );
    assert!(!file.object.interfaces.contains(&Contract::Edit.reference()));
    let directory = r
        .host
        .projection_live("/checkouts/main")
        .await
        .unwrap()
        .unwrap();
    assert!(
        !directory
            .object
            .interfaces
            .contains(&Contract::CreateFile.reference())
    );
    for (handler, operation) in [
        (&file.handler, "write"),
        (&file.handler, "edit"),
        (&directory.handler, "create_file"),
    ] {
        let denied = handler
            .call(
                operation,
                &BTreeMap::new(),
                WipCallContext {
                    result_namespaces: Default::default(),
                    execution: Default::default(),
                    security_context: "fixture".into(),
                },
            )
            .await;
        assert!(
            matches!(denied, Err(WipOperationError::Protocol(e)) if e.code == ProtocolErrorCode::PermissionDenied)
        );
    }
    let read = call(&r, "/checkouts/main/file.txt", "read", json!({}))
        .await
        .unwrap();
    assert!(read.content.unwrap().contains("original"));
    assert_eq!(
        std::fs::read_to_string(dir.path().join("file.txt")).unwrap(),
        "original"
    );
}

#[tokio::test]
async fn checkout_wip_feature_off_is_unpublished_and_enabled_compatibility_is_replaced() {
    let dir = TempDir::new().unwrap();
    std::fs::write(dir.path().join("file.txt"), "secret").unwrap();
    let router = Arc::new(WorkdirSessionRouter::new());
    router
        .attach(
            WorkdirAttachmentAlias::new("main").unwrap(),
            session(&dir, false),
        )
        .unwrap();
    let r = runtime(router.clone(), false, false);
    assert!(
        r.host
            .projection_live("/checkouts/main/file.txt")
            .await
            .unwrap()
            .is_none()
    );
    assert!(r.host.observe_live("/checkouts", 1).await.is_err());
    let mut registry = WipMountRegistry::new();
    crate::checkout::mount_checkouts(
        &mut registry,
        router.clone(),
        tools::Tracker::new(),
        true,
        false,
    )
    .unwrap();
    for def in tools::routed_builtin_tools(
        router,
        tools::Tracker::new(),
        tools::bash_output::BashOutputView::new(),
    ) {
        let (meta, tool) = def();
        let p = compatibility_projection(meta, tool).unwrap();
        registry.mount(p).unwrap();
    }
    for tool in ["Read", "Edit", "Write", "Glob", "Grep"] {
        assert!(!registry.routes().any(|p| p == format!("/tools/{tool}")));
    }
    assert!(registry.routes().any(|p| p == "/tools/Bash"));
}

#[tokio::test]
async fn checkout_wip_bounded_observation_and_deep_subtree_collision() {
    let dir = TempDir::new().unwrap();
    let router = Arc::new(WorkdirSessionRouter::new());
    router
        .attach(
            WorkdirAttachmentAlias::new("main").unwrap(),
            session(&dir, false),
        )
        .unwrap();
    let mut registry = WipMountRegistry::new();
    crate::checkout::mount_checkouts(&mut registry, router, tools::Tracker::new(), true, false)
        .unwrap();
    let placeholder = registry.mounts["/checkouts"].resolved();
    let mut collision = placeholder.clone();
    collision.route = "/checkouts/main/a".into();
    collision.object.name = "a".into();
    assert!(matches!(
        registry.mount(collision),
        Err(WipMountError::RouteCollision { .. })
    ));
    let host = WipHost::new(registry);
    assert_eq!(
        host.observe_live("/checkouts", 33).await.unwrap_err().code,
        ProtocolErrorCode::ResourceLimitExceeded
    );
}

#[tokio::test]
async fn checkout_wip_post_operation_validators_support_cached_chains() {
    let dir = TempDir::new().unwrap();
    std::fs::write(dir.path().join("file.txt"), "old\n").unwrap();
    let router = Arc::new(WorkdirSessionRouter::new());
    router
        .attach(
            WorkdirAttachmentAlias::new("main").unwrap(),
            session(&dir, false),
        )
        .unwrap();
    let r = runtime(router, true, false);
    let path = "/checkouts/main/file.txt";
    interface(&r, path).await;
    // No rediscovery or Interface refresh between any of these operations.
    for (op, args) in [
        ("read", json!({})),
        ("edit", json!({"old_string":"old","new_string":"edited"})),
        ("write", json!({"content":"saved\n"})),
        ("read", json!({})),
    ] {
        r.call(
            path.into(),
            contract(op).reference(),
            op.into(),
            args,
            Default::default(),
        )
        .await
        .unwrap();
    }
    assert_eq!(
        std::fs::read_to_string(dir.path().join("file.txt")).unwrap(),
        "saved\n"
    );
    let parent = "/checkouts/main";
    interface(&r, parent).await;
    let i = contract("create_file").reference();
    for name in ["one.txt", "nested/two.txt"] {
        r.call(
            parent.into(),
            i.clone(),
            "create_file".into(),
            json!({"path":name,"content":"new"}),
            Default::default(),
        )
        .await
        .unwrap();
    }
    assert_eq!(
        std::fs::read_to_string(dir.path().join("nested/two.txt")).unwrap(),
        "new"
    );
}

#[tokio::test]
async fn checkout_wip_scoped_child_search_and_revoke_cannot_expose_siblings() {
    use workdir::{
        WorkdirPath, WorkdirToolBroker, WorkdirToolScope, WorkdirToolScopePermission as Permission,
        WorkdirToolScopeRule,
    };
    let dir = TempDir::new().unwrap();
    std::fs::create_dir(dir.path().join("child")).unwrap();
    std::fs::write(dir.path().join("child/a.txt"), "visible needle").unwrap();
    std::fs::write(dir.path().join("private-sibling-name.txt"), "hidden needle").unwrap();
    let broker = Arc::new(WorkdirToolBroker::new(session(&dir, false)));
    let lease = broker
        .scope(WorkdirToolScope {
            rules: vec![WorkdirToolScopeRule {
                target: WorkdirPath::new("child").unwrap(),
                permission: Permission::Write,
                recursive: true,
                symlink_policy: Default::default(),
            }],
            cwd: WorkdirPath::new("child").unwrap(),
            command: false,
        })
        .await
        .unwrap();
    let parent_router = Arc::new(WorkdirSessionRouter::new());
    parent_router
        .attach(
            WorkdirAttachmentAlias::new("parent").unwrap(),
            broker.tool_session(),
        )
        .unwrap();
    let parent = runtime(parent_router, true, false);
    let parent_file = parent
        .host
        .projection_live("/checkouts/parent/child/a.txt")
        .await
        .unwrap()
        .unwrap();
    assert!(
        !parent_file
            .descriptor
            .operations
            .iter()
            .any(|op| op.name == "write" || op.name == "edit")
    );
    let child_router = Arc::new(WorkdirSessionRouter::new());
    child_router
        .attach(
            WorkdirAttachmentAlias::new("child").unwrap(),
            lease.tool_session(),
        )
        .unwrap();
    let child = runtime(child_router, true, false);
    let observed = child
        .host
        .observe_live("/checkouts/child", 2)
        .await
        .unwrap();
    assert!(observed.children.unwrap().is_empty());
    for (op, args) in [
        ("list", json!({"limit":1})),
        ("glob", json!({"pattern":"**/*"})),
        (
            "grep",
            json!({"pattern":"needle","output_mode":"files_with_matches"}),
        ),
    ] {
        let output = call(&child, "/checkouts/child", op, args)
            .await
            .unwrap()
            .content
            .unwrap();
        assert!(output.contains("/checkouts/child/a.txt"));
        assert!(!output.contains("private-sibling-name"));
        assert!(!output.contains("hidden needle"));
    }
    assert!(
        child
            .host
            .projection_live("/checkouts/child/private-sibling-name.txt")
            .await
            .unwrap()
            .is_none()
    );
    let file = "/checkouts/child/a.txt";
    interface(&child, file).await;
    let i = contract("write").reference();
    child
        .call(
            file.into(),
            contract("read").reference(),
            "read".into(),
            json!({}),
            Default::default(),
        )
        .await
        .unwrap();
    child
        .call(
            file.into(),
            i.clone(),
            "write".into(),
            json!({"content":"changed"}),
            Default::default(),
        )
        .await
        .unwrap();
    lease.close().await.unwrap();
    assert!(child.host.projection_live(file).await.unwrap().is_none());
    assert!(
        child
            .call(
                file.into(),
                i,
                "write".into(),
                json!({"content":"after revoke"}),
                Default::default()
            )
            .await
            .is_err()
    );
    assert_eq!(
        std::fs::read_to_string(dir.path().join("child/a.txt")).unwrap(),
        "changed"
    );
}

pub(super) fn json_content(output: ToolOutput) -> Json {
    serde_json::from_str(output.content.as_deref().unwrap()).unwrap()
}
pub(super) async fn model_operation(
    r: Arc<WipRuntime>,
    name: &str,
    args: Json,
) -> Result<ToolOutput, ToolError> {
    let (_, tool) = wip_tool_definitions(r)
        .into_iter()
        .map(|definition| definition())
        .find(|(meta, _)| meta.name == name)
        .unwrap();
    tool.execute(&args.to_string(), Default::default()).await
}
pub(super) async fn model_inspect(r: Arc<WipRuntime>, path: &str) -> Json {
    json_content(
        model_operation(r, "Inspect", json!({"path":path}))
            .await
            .unwrap(),
    )
}
pub(super) async fn model_invoke(
    r: Arc<WipRuntime>,
    inspected: &Json,
    operation: &str,
    arguments: Json,
) -> Result<ToolOutput, ToolError> {
    let reference = inspected["interfaces"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| &item["reference"])
        .find(|r| {
            Some(wip_protocol::InterfaceReference {
                scope: r["scope"].as_str().unwrap().into(),
                name: r["name"].as_str().unwrap().into(),
            })
            .and_then(|r| crate::file_operation::Contract::from_reference(&r))
            .is_some_and(|c| c.operation() == operation)
        })
        .unwrap_or(&inspected["interfaces"][0]["reference"]);
    model_operation(r, "Invoke", json!({"path":inspected["path"], "interface":reference, "operation":operation, "arguments":arguments})).await
}

#[tokio::test]
async fn checkout_depth_boundaries_are_independent_of_empty_small_or_large_contents() {
    for count in [0, 2, 1100] {
        let dir = TempDir::new().unwrap();
        std::fs::create_dir_all(dir.path().join("nested/deep")).unwrap();
        for n in 0..count {
            std::fs::write(dir.path().join(format!("file-{n}")), "fixture").unwrap();
        }
        let router = Arc::new(WorkdirSessionRouter::new());
        router
            .attach(
                WorkdirAttachmentAlias::new("main").unwrap(),
                session(&dir, true),
            )
            .unwrap();
        let r = runtime(router, true, false);
        let one = r.host.observe_live("/checkouts", 1).await.unwrap();
        assert!(one.children.unwrap()[0].children.is_none());
        for depth in [2, 32] {
            let observation = r.host.observe_live("/checkouts", depth).await.unwrap();
            let entrances = observation.children.unwrap();
            assert_eq!(entrances.len(), 1);
            assert_eq!(entrances[0].children, Some(vec![]));
        }
        let world = r.host.observe_live("/", 32).await.unwrap();
        assert_eq!(
            world.children.unwrap()[0].children.as_ref().unwrap()[0].children,
            Some(vec![])
        );
        for path in ["/checkouts/main", "/checkouts/main/nested/deep"] {
            assert!(
                r.host
                    .observe_live(path, 0)
                    .await
                    .unwrap()
                    .children
                    .is_none()
            );
            assert_eq!(
                r.host.observe_live(path, 1).await.unwrap().children,
                Some(vec![])
            );
        }
    }
}

#[tokio::test]
async fn checkout_model_list_glob_grep_entries_are_lazy_and_never_become_tree_edges() {
    let dir = TempDir::new().unwrap();
    std::fs::create_dir_all(dir.path().join("empty")).unwrap();
    std::fs::create_dir_all(dir.path().join("nested/deep")).unwrap();
    std::fs::write(dir.path().join("nested/deep/a.txt"), "needle\n").unwrap();
    std::fs::write(dir.path().join("z.txt"), "needle\n").unwrap();
    let router = Arc::new(WorkdirSessionRouter::new());
    router
        .attach(
            WorkdirAttachmentAlias::new("main").unwrap(),
            session(&dir, true),
        )
        .unwrap();
    let r = Arc::new(runtime(router, true, false));
    let entrance = model_inspect(r.clone(), "/checkouts/main").await;
    assert_eq!(entrance["path"], "/checkouts/main");
    assert_eq!(entrance["interfaces"][0]["reference"]["scope"], "/");
    let projection = r
        .host
        .projection_live("/checkouts/main")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        entrance["object_signature"],
        wip_text_view::render_object_at(&projection.object, "/checkouts/main").unwrap()
    );
    assert!(entrance["interfaces"][0].get("signature").is_none());
    let definition = model_inspect(
        r.clone(),
        entrance["interfaces"][0]["path"].as_str().unwrap(),
    )
    .await;
    assert_eq!(
        definition["interface_signature"],
        wip_text_view::render_interface(&wip_text_view::Interface {
            reference: &projection.interface,
            descriptor: &projection.descriptor
        })
        .unwrap()
    );
    assert!(
        definition["interface_signature"]
            .as_str()
            .unwrap()
            .contains("entry")
    );
    let mut after = None;
    let mut items = vec![];
    loop {
        let mut args = json!({"limit":1});
        if let Some(cursor) = after {
            args["after"] = cursor;
        }
        let page = json_content(
            model_invoke(r.clone(), &entrance, "list", args)
                .await
                .unwrap(),
        );
        assert_eq!(page["items"].as_array().unwrap().len(), 1);
        items.push(page["items"][0].clone());
        if page["truncated"] == false {
            assert!(page.get("after").is_none());
            break;
        }
        after = Some(page["after"].clone());
    }
    assert_eq!(
        items
            .iter()
            .map(|item| item["entry"].clone())
            .collect::<Vec<_>>(),
        vec![
            json!("/checkouts/main/empty"),
            json!("/checkouts/main/nested"),
            json!("/checkouts/main/z.txt")
        ]
    );
    assert_eq!(items[0]["kind"], "directory");
    assert_eq!(items[2]["kind"], "file");
    let empty = model_inspect(r.clone(), items[0]["entry"].as_str().unwrap()).await;
    assert_eq!(
        json_content(
            model_invoke(r.clone(), &empty, "list", json!({}))
                .await
                .unwrap()
        )["items"],
        json!([])
    );
    let deep = model_inspect(r.clone(), "/checkouts/main/nested/deep").await;
    assert_eq!(deep["interfaces"][0]["reference"]["scope"], "/");
    for (operation, args) in [
        ("list", json!({})),
        ("glob", json!({"pattern":"*.txt"})),
        (
            "grep",
            json!({"pattern":"needle", "output_mode":"files_with_matches"}),
        ),
    ] {
        let found = json_content(
            model_invoke(r.clone(), &deep, operation, args)
                .await
                .unwrap(),
        );
        let path = found["items"][0]["entry"].as_str().unwrap();
        assert_eq!(path, "/checkouts/main/nested/deep/a.txt");
        // No result-wide eager acquisition by Host or Client.
        if operation == "list" {
            let state = r.state.lock().unwrap();
            assert!(state.client.object(&state.session, path).is_none());
        }
        let inspected = model_inspect(r.clone(), path).await;
        let read = json_content(
            model_invoke(r.clone(), &inspected, "read", json!({}))
                .await
                .unwrap(),
        );
        assert!(read["content"].as_str().unwrap().contains("needle"));
    }
    let tree = json_content(
        model_operation(r.clone(), "Tree", json!({"path":"/checkouts", "depth":8}))
            .await
            .unwrap(),
    );
    assert_eq!(tree["tree"]["children"][0]["children"], json!([]));
    std::fs::remove_file(dir.path().join("nested/deep/a.txt")).unwrap();
    assert!(
        model_operation(
            r,
            "Inspect",
            json!({"path":"/checkouts/main/nested/deep/a.txt", "refresh":true})
        )
        .await
        .is_err()
    );
}

#[tokio::test]
async fn common_scope_rejects_wrong_namespace_scope_ref_and_old_target_authority() {
    let dir = TempDir::new().unwrap();
    std::fs::write(dir.path().join("a.txt"), "same\n").unwrap();
    let router = Arc::new(WorkdirSessionRouter::new());
    let main = WorkdirAttachmentAlias::new("main").unwrap();
    router.attach(main.clone(), session(&dir, true)).unwrap();
    router
        .attach(
            WorkdirAttachmentAlias::new("main-extra").unwrap(),
            session(&dir, true),
        )
        .unwrap();
    let r = runtime(router.clone(), true, false);
    let path = "/checkouts/main/a.txt";
    let p = r.host.projection_live(path).await.unwrap().unwrap();
    let fetched = r.host.fetch_interface_live(&p.interface).await.unwrap();
    assert!(
        fetched.scope_ref.is_some(),
        "common namespace uses the Host root scope"
    );
    // Ordinary content changes do not terminate the entrance's Interface lifetime.
    std::fs::write(dir.path().join("new.txt"), "fixture").unwrap();
    assert_eq!(
        r.host
            .fetch_interface_live(&p.interface)
            .await
            .unwrap()
            .interface,
        p.interface
    );
    let request = |reference, scope_ref| CallOperationRequest {
        target: wip_protocol::Target {
            path: path.into(),
            validator: p.object.validator.clone(),
        },
        interface: wip_protocol::InterfaceTarget {
            reference,
            scope_ref,
            validator: fetched.validator.clone(),
        },
        operation: "read".into(),
        arguments: BTreeMap::new(),
    };
    for scope in ["/checkouts/main-extra", "/checkouts/main/a"] {
        let mut wrong = p.interface.clone();
        wrong.scope = scope.into();
        assert!(r.host.fetch_interface_live(&wrong).await.is_err());
        let forged = request(wrong, None);
        let result = r
            .host
            .call(
                forged,
                WipCallContext {
                    result_namespaces: Default::default(),
                    execution: Default::default(),
                    security_context: "fixture".into(),
                },
            )
            .await;
        assert!(
            matches!(result,Err(WipOperationError::Protocol(e)) if e.code == ProtocolErrorCode::InterfaceMismatch)
        );
    }
    let forged = request(p.interface.clone(), Some("old".into()));
    assert!(
        matches!(r.host.call(forged, WipCallContext { result_namespaces: Default::default(), execution:Default::default(),security_context:"fixture".into() }).await, Err(WipOperationError::Protocol(e)) if e.code == ProtocolErrorCode::InterfaceMismatch)
    );
    router.detach(&main).await.unwrap();
    router.attach(main, session(&dir, true)).unwrap();
    let forged = request(p.interface.clone(), None);
    assert!(
        matches!(r.host.call(forged, WipCallContext { result_namespaces: Default::default(), execution:Default::default(),security_context:"fixture".into() }).await, Err(WipOperationError::Protocol(e)) if e.code == ProtocolErrorCode::ValidatorMismatch)
    );
}

fn observed_common_request(
    path: &str,
    validator: Option<Vec<u8>>,
    fetched: &FetchInterfaceResponse,
    operation: &str,
) -> CallOperationRequest {
    CallOperationRequest {
        target: wip_protocol::Target {
            path: path.into(),
            validator,
        },
        interface: wip_protocol::InterfaceTarget {
            reference: fetched.interface.clone(),
            scope_ref: fetched.scope_ref.clone(),
            validator: fetched.validator.clone(),
        },
        operation: operation.into(),
        arguments: BTreeMap::new(),
    }
}
fn file_context() -> WipCallContext {
    WipCallContext {
        result_namespaces: Default::default(),
        execution: Default::default(),
        security_context: "file-contract-test".into(),
    }
}

#[tokio::test]
async fn shared_contract_survives_one_attachment_update_but_old_object_authority_never_transfers() {
    let left = TempDir::new().unwrap();
    let right = TempDir::new().unwrap();
    for root in [&left, &right] {
        std::fs::write(root.path().join("a.txt"), "same\n").unwrap();
    }
    std::fs::write(left.path().join("b.txt"), "same\n").unwrap();
    let router = Arc::new(WorkdirSessionRouter::new());
    let alias = WorkdirAttachmentAlias::new("left").unwrap();
    router.attach(alias.clone(), session(&left, false)).unwrap();
    router
        .attach(
            WorkdirAttachmentAlias::new("right").unwrap(),
            session(&right, true),
        )
        .unwrap();
    let r = runtime(router.clone(), true, false);
    let path = "/checkouts/left/a.txt";
    let other = "/checkouts/right/a.txt";
    let first = r.host.projection_live(path).await.unwrap().unwrap();
    let same_bytes = r
        .host
        .projection_live("/checkouts/left/b.txt")
        .await
        .unwrap()
        .unwrap();
    let independent = r.host.projection_live(other).await.unwrap().unwrap();
    assert_eq!(first.interface, independent.interface);
    assert_eq!(first.descriptor, independent.descriptor);
    assert_ne!(first.object.validator, same_bytes.object.validator);
    let definition = r.host.fetch_interface_live(&first.interface).await.unwrap();
    let request =
        observed_common_request(path, first.object.validator.clone(), &definition, "read");
    assert!(r.host.call(request.clone(), file_context()).await.is_ok());
    // Replace the same path with a different inode containing exactly the same bytes.
    std::fs::write(left.path().join("replacement"), "same\n").unwrap();
    std::fs::rename(left.path().join("replacement"), left.path().join("a.txt")).unwrap();
    assert!(
        matches!(r.host.call(request.clone(),file_context()).await,Err(WipOperationError::Protocol(e)) if e.code==ProtocolErrorCode::ValidatorMismatch)
    );
    assert_eq!(
        r.host
            .fetch_interface_live(&first.interface)
            .await
            .unwrap()
            .validator,
        definition.validator
    );
    assert!(
        r.host
            .call(
                observed_common_request(
                    other,
                    independent.object.validator.clone(),
                    &definition,
                    "read"
                ),
                file_context()
            )
            .await
            .is_ok()
    );
    call(&r, path, "read", json!({})).await.unwrap();
    router.detach(&alias).await.unwrap();
    router.attach(alias, session(&left, false)).unwrap();
    assert!(
        matches!(r.host.call(request,file_context()).await,Err(WipOperationError::Protocol(e)) if e.code==ProtocolErrorCode::ValidatorMismatch)
    );
    assert!(
        r.host
            .call(
                observed_common_request(other, independent.object.validator, &definition, "read"),
                file_context()
            )
            .await
            .is_ok()
    );
    call(&r, path, "read", json!({})).await.unwrap();
    let before_restore = r.host.projection_live(path).await.unwrap().unwrap();
    let restored = runtime(router, true, false);
    let restored_definition = restored
        .host
        .fetch_interface_live(&first.interface)
        .await
        .unwrap();
    assert_eq!(definition.descriptor, restored_definition.descriptor);
    assert_eq!(definition.validator, restored_definition.validator);
    assert!(
        matches!(restored.host.call(observed_common_request(path,before_restore.object.validator,&restored_definition,"read"),file_context()).await,Err(WipOperationError::Protocol(e)) if e.code==ProtocolErrorCode::ValidatorMismatch)
    );
    call(&restored, path, "read", json!({})).await.unwrap();
}

#[tokio::test]
async fn shared_readonly_contract_rejects_wrong_membership_operation_and_interface_validator() {
    let dir = TempDir::new().unwrap();
    std::fs::write(dir.path().join("a.txt"), "雪.*\r\nother\n").unwrap();
    let router = Arc::new(WorkdirSessionRouter::new());
    router
        .attach(
            WorkdirAttachmentAlias::new("main").unwrap(),
            session(&dir, true),
        )
        .unwrap();
    let r = Arc::new(runtime(router, true, false));
    let path = "/checkouts/main/a.txt";
    let observed = model_inspect(r.clone(), path).await;
    let read = json_content(
        model_invoke(r.clone(), &observed, "read", json!({"limit":1}))
            .await
            .unwrap(),
    );
    assert_eq!(
        read,
        json!({"content":"     1\t雪.*\n","next_offset":1,"truncated":true})
    );
    let searched = json_content(
        model_invoke(
            r.clone(),
            &observed,
            "search",
            json!({"pattern":".*","limit":1}),
        )
        .await
        .unwrap(),
    );
    assert_eq!(
        searched,
        json!({"matches":[{"line":1,"text":"雪.*"}],"next_offset":1,"truncated":true})
    );
    let p = r.host.projection_live(path).await.unwrap().unwrap();
    let read = r
        .host
        .fetch_interface_live(&contract("read").reference())
        .await
        .unwrap();
    let write = r
        .host
        .fetch_interface_live(&contract("write").reference())
        .await
        .unwrap();
    assert!(
        matches!(r.host.call(observed_common_request(path,p.object.validator.clone(),&write,"write"),file_context()).await,Err(WipOperationError::Protocol(e)) if e.code==ProtocolErrorCode::InterfaceMismatch)
    );
    assert!(
        matches!(r.host.call(observed_common_request(path,p.object.validator.clone(),&read,"missing"),file_context()).await,Err(WipOperationError::Protocol(e)) if e.code==ProtocolErrorCode::OperationNotFound)
    );
    let mut stale = observed_common_request(path, p.object.validator.clone(), &read, "read");
    stale.interface.validator = Some(vec![0]);
    assert!(
        matches!(r.host.call(stale,file_context()).await,Err(WipOperationError::Protocol(e)) if e.code==ProtocolErrorCode::InterfaceValidatorMismatch)
    );
    let mut legacy = observed_common_request(path, p.object.validator, &read, "read");
    legacy.interface.reference = InterfaceReference {
        scope: "/checkouts/main".into(),
        name: "yoi.checkout/old/file/v1#target/old".into(),
    };
    assert!(
        matches!(r.host.call(legacy,file_context()).await,Err(WipOperationError::Protocol(e)) if e.code==ProtocolErrorCode::InterfaceMismatch)
    );
    assert_eq!(
        std::fs::read_to_string(dir.path().join("a.txt")).unwrap(),
        "雪.*\r\nother\n"
    );
}

// The fixture substitutes only a binary source. Real Host/Client/model tools, fixed common
// descriptors, membership, validators and output decoding stay on their production path.
struct ReadonlyBytes {
    bytes: Arc<Vec<u8>>,
    version: Arc<std::sync::atomic::AtomicU64>,
    captured: u64,
}
impl ReadonlyBytes {
    fn projection(&self) -> WipProjection {
        let contract = crate::file_operation::Contract::ReadBytes;
        WipProjection {
            route: "/virtual".into(),
            capability: "virtual:bytes".into(),
            kind: WipProjectionKind::Native,
            object: Object {
                name: "virtual".into(),
                documentation: Default::default(),
                interfaces: vec![contract.reference()],
                r#ref: None,
                validator: Some(self.captured.to_be_bytes().to_vec()),
            },
            interface: contract.reference(),
            descriptor: contract.descriptor(),
            interface_validator: Some(contract.validator()),
            handler: Arc::new(Self {
                bytes: self.bytes.clone(),
                version: self.version.clone(),
                captured: self.captured,
            }),
        }
    }
}
#[async_trait]
impl WipOperationHandler for ReadonlyBytes {
    async fn call(
        &self,
        op: &str,
        args: &BTreeMap<String, Value>,
        _: WipCallContext,
    ) -> Result<WipOperationOutput, WipOperationError> {
        if op != "read_bytes" {
            return Err(WipOperationError::Protocol(protocol_error(
                ProtocolErrorCode::OperationNotFound,
                "readonly bytes",
            )));
        }
        if self.captured != self.version.load(Ordering::SeqCst) {
            return Err(WipOperationError::Protocol(protocol_error(
                ProtocolErrorCode::ValidatorMismatch,
                "virtual source replaced",
            )));
        }
        let (offset, limit) = crate::file_operation::byte_range(args)?;
        if offset > self.bytes.len() as u64 {
            return Err(WipOperationError::Protocol(protocol_error(
                ProtocolErrorCode::InvalidArguments,
                "past EOF",
            )));
        }
        let end = (offset as usize + limit).min(self.bytes.len());
        Ok(WipOperationOutput::native(
            crate::file_operation::bytes_result(
                args,
                &self.bytes[offset as usize..end],
                end == self.bytes.len(),
            )?,
        ))
    }
}
#[async_trait]
impl WipSubtreeProvider for ReadonlyBytes {
    async fn publication(&self, path: &str) -> Result<Option<WipPublication>, ProtocolError> {
        Ok((path == "/virtual").then(|| {
            let current = Self {
                bytes: self.bytes.clone(),
                version: self.version.clone(),
                captured: self.version.load(Ordering::SeqCst),
            };
            WipPublication {
                projection: current.projection(),
                scope: None,
            }
        }))
    }
    async fn children(&self, _: &str) -> Result<Vec<String>, ProtocolError> {
        Ok(vec![])
    }
}
#[tokio::test]
async fn common_bytes_read_long_lines_invalid_utf8_arbitrary_boundaries_and_eof_without_write_authority()
 {
    use base64::Engine as _;
    let mut bytes = "雪".as_bytes().to_vec();
    bytes.extend_from_slice(&[0xff, 0, 0xc0]);
    bytes.extend(vec![b'x'; 100_000]);
    let bytes = Arc::new(bytes);
    let dir = TempDir::new().unwrap();
    std::fs::write(dir.path().join("raw"), bytes.as_ref()).unwrap();
    let router = Arc::new(WorkdirSessionRouter::new());
    router
        .attach(
            WorkdirAttachmentAlias::new("main").unwrap(),
            session(&dir, true),
        )
        .unwrap();
    let source = Arc::new(ReadonlyBytes {
        bytes: bytes.clone(),
        version: Arc::new(std::sync::atomic::AtomicU64::new(1)),
        captured: 1,
    });
    let mut registry = WipMountRegistry::new();
    crate::checkout::mount_checkouts(&mut registry, router, tools::Tracker::new(), true, false)
        .unwrap();
    registry.allocate_namespace("virtual", "virtual").unwrap();
    registry.mount(source.projection()).unwrap();
    registry
        .mount_subtree(WipSubtreeMount {
            root: "/virtual".into(),
            provider: source.clone(),
        })
        .unwrap();
    let r = Arc::new(WipRuntime::from_mounts(registry, "bytes-test".into()).unwrap());
    let virtual_inspect = model_inspect(r.clone(), "/virtual").await;
    let reference = virtual_inspect["interfaces"][0]["reference"].clone();
    let checkout = model_inspect(r.clone(), "/checkouts/main/raw").await;
    assert!(
        checkout["interfaces"]
            .as_array()
            .unwrap()
            .iter()
            .any(|i| i["reference"] == reference)
    );
    for path in ["/virtual", "/checkouts/main/raw"] {
        for offset in [0, 1, 2, 3, 5, 80_000, bytes.len()] {
            let output=json_content(model_operation(r.clone(),"Invoke",json!({"path":path,"interface":reference,"operation":"read","arguments":{"offset":offset,"limit":17}})).await.unwrap());
            let end = (offset + 17).min(bytes.len());
            assert_eq!(output["encoding"], "base64");
            assert_eq!(output["offset"], offset);
            assert_eq!(output["next_offset"], end);
            assert_eq!(output["eof"], end == bytes.len());
            assert_eq!(
                base64::engine::general_purpose::STANDARD
                    .decode(output["data"].as_str().unwrap())
                    .unwrap(),
                bytes[offset..end]
            );
        }
        for arguments in [
            json!({"limit":0}),
            json!({"limit":32769}),
            json!({"offset":-1}),
            json!({"offset":9_007_199_254_740_991i64}),
            json!({"offset":bytes.len()+1}),
            json!({"file_path":"other"}),
        ] {
            assert!(model_operation(r.clone(),"Invoke",json!({"path":path,"interface":reference,"operation":"read","arguments":arguments})).await.is_err());
        }
        assert!(model_operation(r.clone(),"Invoke",json!({"path":path,"interface":{"scope":"/","name":"yoi.file/write-text/v1"},"operation":"write","arguments":{"content":"lost"}})).await.is_err());
    }
    let fetched = r
        .host
        .fetch_interface_live(&crate::file_operation::Contract::ReadBytes.reference())
        .await
        .unwrap();
    let mut request = observed_common_request(
        "/virtual",
        Some(1u64.to_be_bytes().to_vec()),
        &fetched,
        "read",
    );
    source.version.store(2, Ordering::SeqCst);
    assert!(
        matches!(r.host.call(request.clone(),file_context()).await,Err(WipOperationError::Protocol(e)) if e.code==ProtocolErrorCode::ValidatorMismatch)
    );
    request.target.validator = Some(2u64.to_be_bytes().to_vec());
    assert!(r.host.call(request, file_context()).await.is_ok());
    assert_eq!(
        std::fs::read(dir.path().join("raw")).unwrap(),
        bytes.as_ref().clone()
    );
}

#[tokio::test]
async fn scope_downgrade_changes_object_membership_not_common_contract_and_read_remains_available()
{
    let dir = TempDir::new().unwrap();
    std::fs::write(dir.path().join("a"), "same").unwrap();
    let scope = manifest::SharedScope::new(manifest::Scope::writable(dir.path()).unwrap());
    let session = Arc::new(LocalWorkdirSession::materialized(
        dir.path().into(),
        dir.path().into(),
        scope.clone(),
        WorkdirSessionCapabilities::READ_WRITE,
    ));
    let router = Arc::new(WorkdirSessionRouter::new());
    router
        .attach(WorkdirAttachmentAlias::new("main").unwrap(), session)
        .unwrap();
    let r = Arc::new(runtime(router, true, false));
    let path = "/checkouts/main/a";
    let old = model_inspect(r.clone(), path).await;
    let current = r.host.projection_live(path).await.unwrap().unwrap();
    let definition = r
        .host
        .fetch_interface_live(&contract("read").reference())
        .await
        .unwrap();
    scope
        .update(|_| {
            manifest::Scope::from_config(&manifest::ScopeConfig {
                allow: vec![manifest::ScopeRule {
                    target: dir.path().into(),
                    permission: manifest::Permission::Read,
                    recursive: true,
                    symlink_policy: manifest::SymlinkPolicy::Resolved,
                }],
                deny: vec![],
            })
        })
        .unwrap();
    assert!(model_operation(r.clone(),"Invoke",json!({"path":path,"interface":contract_json("write"),"operation":"write","arguments":{"content":"lost"}})).await.is_err());
    let new = json_content(
        model_operation(r.clone(), "Inspect", json!({"path":path,"refresh":true}))
            .await
            .unwrap(),
    );
    assert_ne!(old["object_signature"], new["object_signature"]);
    assert!(
        !new["interfaces"]
            .as_array()
            .unwrap()
            .iter()
            .any(|i| i["reference"]["name"] == "yoi.file/write-text/v1")
    );
    assert_eq!(
        r.host
            .fetch_interface_live(&contract("read").reference())
            .await
            .unwrap()
            .validator,
        definition.validator
    );
    assert!(
        matches!(r.host.call(observed_common_request(path,current.object.validator,&definition,"read"),file_context()).await,Err(WipOperationError::Protocol(e)) if e.code==ProtocolErrorCode::ValidatorMismatch)
    );
    assert_eq!(
        json_content(
            model_invoke(r.clone(), &new, "read", json!({}))
                .await
                .unwrap()
        )["content"],
        "     1\tsame\n"
    );
}
fn contract_json(operation: &str) -> Json {
    let r = contract(operation).reference();
    json!({"scope":r.scope,"name":r.name})
}

#[test]
fn common_contract_registration_rejects_descriptor_redefinition_and_domain_operation_injection() {
    let source = ReadonlyBytes {
        bytes: Arc::new(vec![]),
        version: Arc::new(std::sync::atomic::AtomicU64::new(1)),
        captured: 1,
    };
    let mut registry = WipMountRegistry::new();
    registry.allocate_namespace("virtual", "virtual").unwrap();
    let mut invalid = source.projection();
    invalid.descriptor.operations[0]
        .parameters
        .push(ParameterDeclaration {
            name: "target_override".into(),
            required: false,
            documentation: Default::default(),
            r#type: TypeExpr::String,
        });
    assert!(matches!(
        registry.mount(invalid),
        Err(WipMountError::InvalidProjection { .. })
    ));
    let projection = source.projection();
    registry.mount(projection.clone()).unwrap();
    let mut extension = projection.descriptor.clone();
    extension.operations[0].name = "erase".into();
    assert!(matches!(
        registry.contribute_operations(WipOperationContribution {
            route: "/virtual".into(),
            contributor: "other".into(),
            interface: projection.interface,
            descriptor: extension,
            handler: projection.handler
        }),
        Err(WipMountError::InterfaceCollision { .. })
    ));
}

pub(super) async fn failed_text_read_cannot_authorize_mutation(
    source: WorkdirSessionHandle,
    disk_file: &std::path::Path,
    oversized: &str,
    operation: &str,
) {
    let original = format!("{oversized}\nknown\n");
    std::fs::write(disk_file, &original).unwrap();
    let router = Arc::new(WorkdirSessionRouter::new());
    router
        .attach(WorkdirAttachmentAlias::new("main").unwrap(), source)
        .unwrap();
    let r = Arc::new(runtime(router, true, false));
    let inspected = model_inspect(r.clone(), "/checkouts/main/text").await;
    let arguments = if operation == "write" {
        json!({"content":"changed"})
    } else {
        json!({"old_string":"known","new_string":"changed"})
    };
    let failure = model_invoke(r.clone(), &inspected, "read", json!({"limit":1}))
        .await
        .unwrap_err();
    assert!(
        failure.to_string().contains("ResourceLimitExceeded"),
        "{failure}"
    );
    let denied = model_invoke(r.clone(), &inspected, operation, arguments.clone()).await;
    assert!(denied.is_err(), "failed read authorized {operation}");
    let denied = denied.unwrap_err();
    assert!(denied.to_string().contains("InvalidArguments"), "{denied}");
    assert_eq!(std::fs::read_to_string(disk_file).unwrap(), original);
    model_invoke(r.clone(), &inspected, "read", json!({"offset":1,"limit":1}))
        .await
        .unwrap();
    // A failed read must neither grant new authority nor erase an earlier successful Read.
    assert!(
        model_invoke(r.clone(), &inspected, "read", json!({"limit":1}))
            .await
            .is_err()
    );
    model_invoke(r, &inspected, operation, arguments)
        .await
        .unwrap();
    let expected = if operation == "write" {
        "changed".to_string()
    } else {
        original.replace("known", "changed")
    };
    assert_eq!(std::fs::read_to_string(disk_file).unwrap(), expected);
}

#[tokio::test]
async fn failed_text_read_does_not_authorize_write() {
    for oversized in ["\"".repeat(50_000), "x".repeat(65_530)] {
        let dir = TempDir::new().unwrap();
        failed_text_read_cannot_authorize_mutation(
            session(&dir, false),
            &dir.path().join("text"),
            &oversized,
            "write",
        )
        .await;
    }
}

#[tokio::test]
async fn failed_text_read_does_not_authorize_edit() {
    for oversized in ["\"".repeat(50_000), "x".repeat(65_530)] {
        let dir = TempDir::new().unwrap();
        failed_text_read_cannot_authorize_mutation(
            session(&dir, false),
            &dir.path().join("text"),
            &oversized,
            "edit",
        )
        .await;
    }
}

pub(super) async fn assert_long_utf8_search_refuses_incomplete_line(
    source: WorkdirSessionHandle,
    directory: &std::path::Path,
) {
    let original = format!("{}needle\nnext\n", "雪".repeat(22_000));
    std::fs::write(directory.join("text"), &original).unwrap();
    for (name, text) in [
        ("normal", "雪\nneedle\nnext\n"),
        ("unterminated", "雪\nneedle\nnext"),
    ] {
        std::fs::write(directory.join(name), text).unwrap();
    }
    let router = Arc::new(WorkdirSessionRouter::new());
    router
        .attach(WorkdirAttachmentAlias::new("main").unwrap(), source)
        .unwrap();
    let r = Arc::new(runtime(router, true, false));
    let inspected = model_inspect(r.clone(), "/checkouts/main/text").await;
    let result = model_invoke(
        r.clone(),
        &inspected,
        "search",
        json!({"pattern":"needle","limit":1}),
    )
    .await;
    assert!(
        result.is_err(),
        "search advanced over a byte-truncated UTF-8 line: {result:?}"
    );
    let failure = result.unwrap_err();
    assert!(
        failure.to_string().contains("ResourceLimitExceeded"),
        "{failure}"
    );
    let read = model_invoke(r.clone(), &inspected, "read", json!({"limit":1}))
        .await
        .unwrap_err();
    assert!(read.to_string().contains("ResourceLimitExceeded"), "{read}");
    let write = model_invoke(r.clone(), &inspected, "write", json!({"content":"lost"}))
        .await
        .unwrap_err();
    assert!(write.to_string().contains("InvalidArguments"), "{write}");
    assert_eq!(
        std::fs::read_to_string(directory.join("text")).unwrap(),
        original
    );
    for name in ["normal", "unterminated"] {
        let inspected = model_inspect(r.clone(), &format!("/checkouts/main/{name}")).await;
        for offset in 0..=3 {
            let page = json_content(
                model_invoke(
                    r.clone(),
                    &inspected,
                    "search",
                    json!({"pattern":"needle","offset":offset,"limit":1}),
                )
                .await
                .unwrap(),
            );
            assert_eq!(page["next_offset"], (offset + 1).min(3));
            assert_eq!(page["truncated"], offset < 2);
            assert_eq!(
                page["matches"],
                if offset == 1 {
                    json!([{"line":2,"text":"needle"}])
                } else {
                    json!([])
                }
            );
        }
    }
}

#[tokio::test]
async fn long_utf8_search_refuses_incomplete_line_and_preserves_line_pagination() {
    let dir = TempDir::new().unwrap();
    assert_long_utf8_search_refuses_incomplete_line(session(&dir, false), dir.path()).await;
}
