// Real Controller, durable pending notifications and model history. Only the
// model is substituted; no Backend/provider request is needed to revoke routes.
#[tokio::test]
async fn workdir_disconnect_removes_route_and_commits_one_model_notification() {
    use workdir::{
        Workdir, WorkdirAttachmentAlias, WorkdirSessionCapabilities, WorkdirSessionRouter,
    };
    let root = TempDir::new().unwrap();
    let client = ScriptedClient::new(vec![finished_response()]);
    let requests = client.requests.clone();
    let (mut worker, store) = notification_test_worker(client).await;
    let router = Arc::new(WorkdirSessionRouter::new());
    let alias = WorkdirAttachmentAlias::new("source").unwrap();
    let source = Arc::new(workdir::LocalWorkdirSession::materialized_bound(
        Workdir::new("old-share"),
        root.path().to_path_buf(),
        root.path().to_path_buf(),
        manifest::SharedScope::new(manifest::Scope::writable(root.path()).unwrap()),
        WorkdirSessionCapabilities::ALL,
    ));
    router.attach(alias.clone(), source).unwrap();
    worker.bind_workdir_sessions(router.clone());
    let mut initialized = WorkerController::initialize(worker, root.path(), None)
        .await
        .unwrap();
    let desired = vec![(alias.clone(), "old-share".to_owned())];
    assert!(initialized.handle.workdir_attachments_conform_to(&desired));
    assert!(!initialized.handle.workdir_attachments_conform_to(&[]));
    assert!(initialized.worker.notify_buffer_handle().is_empty());
    initialized
        .handle
        .revoke_workdir_attachments("terminal-grant-1", &[])
        .unwrap();
    initialized
        .handle
        .revoke_workdir_attachments("terminal-grant-1", &[])
        .unwrap();
    assert!(router.is_empty());
    assert!(initialized.handle.workdir_attachments_conform_to(&[]));
    assert_eq!(initialized.worker.notify_buffer_handle().len(), 1);
    initialized
        .worker
        .run_text("continue with current attachments")
        .await
        .unwrap();
    let model_requests = requests.lock().unwrap();
    let supplied = format!("{:?}", model_requests.last().unwrap().items);
    assert_eq!(
        supplied.matches("Workdir share `source` has ended").count(),
        1
    );
    let mut committed = 0;
    for session in store.list_sessions().unwrap() {
        for segment in store.list_segments(session).unwrap() {
            committed += store
                .read_all(session, segment)
                .unwrap()
                .iter()
                .filter(|entry| {
                    matches!(entry, session_store::LogEntry::AnnotatedSystemItem { entry, .. }
                    if matches!(&entry.item, session_store::SystemItem::Notification { message, .. }
                        if message.contains("Workdir share `source` has ended")))
                })
                .count();
        }
    }
    assert_eq!(committed, 1);
}
