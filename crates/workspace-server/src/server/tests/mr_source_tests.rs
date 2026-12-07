//! Normal signed MR OPEN connects real policy/SQLite, Runtime HTTP, production
//! Controller routes and an isolated Git materialization; no model or UI is run.
use super::*;

fn git(root: &Path, args: &[&str]) -> String {
    let output = std::process::Command::new("git")
        .arg("-C")
        .arg(root)
        .args(args)
        .output()
        .unwrap();
    assert!(output.status.success(), "{args:?}: {output:?}");
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

struct SourceFixture {
    provider: Fixture,
    binding: worker_runtime::working_directory::WorkingDirectoryBinding,
    ticket: String,
}
impl SourceFixture {
    async fn new() -> Self {
        let provider = Fixture::new().await;
        git(provider._dir.path(), &["branch", "work/mr-source"]);
        let (_, Json(created)) = create_workspace_working_directory(
            &provider.api,
            TEST_WORKSPACE_ID,
            Some(RUNTIME),
            BrowserWorkingDirectoryCreateRequest {
                runtime_id: Some(RUNTIME.into()),
                display_name: None,
                repository_key: "test-repository".into(),
                selector: Some("work/mr-source".into()),
                operation_id: Some("mr-source-workdir".into()),
            },
        )
        .await
        .unwrap();
        provider
            .change(
                "mr-source-connect",
                Some(&created.item.working_directory_id),
            )
            .await
            .unwrap();
        let binding = worker_runtime::working_directory::RuntimeGitMaterializer::new(
            provider
                ._dir
                .path()
                .join(".test-embedded-runtime-store/provider-workdirs"),
        )
        .bind_working_directory(&created.item.working_directory_id, None)
        .unwrap();
        let mut input = ticket::NewTicket::new("MR current logical-only source");
        set_test_ticket_target(&mut input, "test-repository", "develop");
        let ticket = browser_ticket_backend(&provider.api)
            .unwrap()
            .create(input)
            .unwrap()
            .id;
        Self {
            provider,
            binding,
            ticket,
        }
    }
    async fn open(&self) -> (StatusCode, Value) {
        let f = &self.provider;
        public_request(
            &f.api,
            signed_request(
                &f.api,
                &f.identity,
                &f.child,
                &format!("/tickets/{}/merge-request", self.ticket),
                json!({"repository_key":"test-repository", "selector_from":"work/mr-source",
                "selector_to":"develop", "summary":"logical-only source regression"}),
            ),
        )
        .await
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mr_open_accepts_current_logical_source_without_local_projection() {
    let f = SourceFixture::new().await;
    let api = f.provider.api.clone();
    let child = f.provider.child.clone();
    let observed = tokio::task::spawn_blocking(move || api.runtime.worker(&child).unwrap())
        .await
        .unwrap();
    assert!(
        observed.workdir_attachments.is_empty(),
        "reproduce logical-only Worker"
    );
    assert_eq!(
        f.binding.status().summary.cleanliness.as_deref(),
        Some("clean")
    );
    let (status, body) = f.open().await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body["merge_request_id"].is_string(), "{body}");
}

impl SourceFixture {
    async fn refused(&self, code: &str) {
        let (status, body) = self.open().await;
        assert!(!status.is_success(), "unexpected admission: {body}");
        assert!(
            body.to_string().contains(code),
            "expected {code}: {status}: {body}"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mr_open_rechecks_actual_git_not_saved_clean_catalog() {
    let f = SourceFixture::new().await;
    std::fs::write(f.binding.root().join("untracked.txt"), "dirty").unwrap();
    f.refused("source_workdir_dirty").await;
    std::fs::remove_file(f.binding.root().join("untracked.txt")).unwrap();
    git(f.binding.root(), &["checkout", "-b", "wrong-selector"]);
    f.refused("source_workdir_ref_mismatch").await;
    git(f.binding.root(), &["checkout", "work/mr-source"]);
    git(
        f.binding.root(),
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.invalid",
            "commit",
            "--allow-empty",
            "-m",
            "unpublished",
        ],
    );
    f.refused("source_workdir_ref_mismatch").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mr_open_rejects_detached_link_even_with_runtime_projection_remaining() {
    let f = SourceFixture::new().await;
    let link = f
        .provider
        .api
        .store
        .list_worker_workdir_links(TEST_WORKSPACE_ID, &f.provider.child)
        .unwrap()
        .pop()
        .unwrap();
    // Inject the stale-Runtime half of a disconnect, never import it as authority.
    f.provider
        .api
        .store
        .detach_worker_workdir_connection(
            TEST_WORKSPACE_ID,
            &f.provider.child,
            &link.alias,
            &link.connection_id,
            &Utc::now().to_rfc3339(),
        )
        .unwrap();
    f.refused("merge_request_source_workdir_missing").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mr_open_rejects_revoked_profile_read_scope() {
    let f = SourceFixture::new().await;
    set_profile(&f.provider.api, "empty");
    f.refused("readable Workdir authority").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mr_open_rejects_multiple_exact_source_aliases() {
    let f = SourceFixture::new().await;
    let (_, Json(created)) = create_workspace_working_directory(
        &f.provider.api,
        TEST_WORKSPACE_ID,
        Some(RUNTIME),
        BrowserWorkingDirectoryCreateRequest {
            runtime_id: Some(RUNTIME.into()),
            display_name: None,
            repository_key: "test-repository".into(),
            selector: Some("work/mr-source".into()),
            operation_id: Some("second-source-workdir".into()),
        },
    )
    .await
    .unwrap();
    let mutation = Mutation {
        operation_id: "second-source-connect".into(),
        target: f.provider.target(),
        alias: "other-source".into(),
        expected_connection: None,
        desired: Some(Desired {
            working_directory_id: created.item.working_directory_id,
            capabilities: Caps::READ_WRITE,
        }),
    };
    let (status, body) = f
        .provider
        .manage("change", serde_json::to_value(mutation).unwrap())
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    f.refused("merge_request_source_workdir_ambiguous").await;
}
