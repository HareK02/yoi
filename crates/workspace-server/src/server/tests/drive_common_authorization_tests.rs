//! Signed router -> common Subject/core authorization -> real Drive SQLite/blob store.
//! Register under subject_authorization_tests and run the normal Server lib target
//! with `drive_common_authorization`. The shared isolated fixture replaces Runtime
//! execution only; policy management, body ownership, signed worker creation,
//! request authentication and Drive persistence are production paths. No dedicated
//! Drive grant, Workdir, external model or live service is used. These representative
//! connections detect missing Backend authorization; they do not repeat the core
//! grant suite's permission matrix or claim concurrent cancellation coverage.
use super::*;

const STANDARD_EXECUTION: &str = r#"{ sets = ["conversation", "work-coordination"]; }"#;
const STANDARD_DELEGATION: &str = r#"{ sets = ["work-execution"]; }"#;
const WRITER_KEYS: &[&str] = &[
    "drive.root",
    "drive.read_text",
    "drive.create_text",
    "drive.update_text",
];

fn path(suffix: &str) -> String {
    format!("/api/w/{TEST_WORKSPACE_ID}/drive/{suffix}")
}
fn reference(id: &str) -> Value {
    json!({"workspace_id":TEST_WORKSPACE_ID,"node_id":id})
}
fn create(root: &str, name: &str, text: &str) -> Value {
    json!({"operation":"create_text","parent":reference(root),"name":name,
        "text":text,"content_type":"text/plain"})
}
async fn call(
    f: &Fixture,
    worker: &RuntimeWorkerRef,
    method: &str,
    suffix: &str,
    body: Option<Value>,
    expected: StatusCode,
) -> Value {
    let (status, result) = response(
        &f.api,
        runtime_source_request(
            &f.identity,
            Some(&worker.worker_id),
            method,
            &path(suffix),
            body.map(|body| serde_json::to_vec(&body).unwrap())
                .unwrap_or_default(),
        ),
    )
    .await;
    assert_eq!(status, expected, "{method} {suffix}: {result}");
    if expected == StatusCode::FORBIDDEN {
        assert_eq!(result["yoi_failure"]["details"]["code"], "denied");
        assert!(result["yoi_failure"]["details"].get("storage").is_none());
    }
    result
}
async fn mutate_as(
    f: &Fixture,
    worker: &RuntimeWorkerRef,
    request: &str,
    mutation: Value,
    expected: StatusCode,
) -> Value {
    call(
        f,
        worker,
        "POST",
        "mutate",
        Some(json!({"request_id":request,"mutation":mutation})),
        expected,
    )
    .await
}
async fn root(f: &Fixture, worker: &RuntimeWorkerRef) -> String {
    call(f, worker, "GET", "root", None, StatusCode::OK).await["entry"]["node_id"]
        .as_str()
        .unwrap()
        .to_owned()
}
async fn read(f: &Fixture, worker: &RuntimeWorkerRef, id: &str) -> Value {
    call(
        f,
        worker,
        "GET",
        &format!("read-text?entry_workspace_id={TEST_WORKSPACE_ID}&id={id}&max_bytes=4096"),
        None,
        StatusCode::OK,
    )
    .await
}
async fn writer(f: &Fixture, operation: &str) -> RuntimeWorkerRef {
    f.child(
        operation,
        WRITER_KEYS
            .iter()
            .map(|key| workspace_operation(key))
            .collect(),
    )
    .await
}
async fn owner_document(f: &Fixture, root: &str) -> Value {
    // Seed content via the production human API, not a store bypass. The body
    // must subsequently authorize each read through its independent policy.
    let (status, body) = response(
        &f.api,
        human_request(
            &f.owner,
            "POST",
            &path("mutate"),
            Some(json!({"request_id":"owner-document","mutation":create(root,"shared.txt","visible text")})),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn standard_body_reads_real_content_but_delegation_does_not_enable_direct_write() {
    let f = Fixture::new().await;
    f.adopt_policy(STANDARD_EXECUTION, STANDARD_DELEGATION)
        .await;
    let root = root(&f, &f.source).await;
    let saved = owner_document(&f, &root).await;
    let id = saved["entry"]["entry"]["node_id"].as_str().unwrap();
    assert_eq!(read(&f, &f.source, id).await["text"], "visible text");
    for suffix in [
        format!("metadata?entry_workspace_id={TEST_WORKSPACE_ID}&id={id}"),
        format!("list?entry_workspace_id={TEST_WORKSPACE_ID}&id={root}"),
        "search?query=shared&include_text=false".into(),
    ] {
        call(&f, &f.source, "GET", &suffix, None, StatusCode::OK).await;
    }
    mutate_as(
        &f,
        &f.source,
        "body-write",
        create(&root, "forbidden.txt", "forbidden"),
        StatusCode::FORBIDDEN,
    )
    .await;
    let listing = call(
        &f,
        &f.source,
        "GET",
        &format!("list?entry_workspace_id={TEST_WORKSPACE_ID}&id={root}"),
        None,
        StatusCode::OK,
    )
    .await;
    assert_eq!(listing["entries"].as_array().unwrap().len(), 1);

    f.adopt_policy(
        r#"{ sets = ["conversation", "work-coordination"]; exclude_namespaces = [{ namespace = "drive"; keys = ["drive.read_text"]; }]; }"#,
        STANDARD_DELEGATION,
    ).await;
    call(
        &f,
        &f.source,
        "GET",
        &format!("read-text?entry_workspace_id={TEST_WORKSPACE_ID}&id={id}&max_bytes=4096"),
        None,
        StatusCode::FORBIDDEN,
    )
    .await;
    call(
        &f,
        &f.source,
        "GET",
        &format!("metadata?entry_workspace_id={TEST_WORKSPACE_ID}&id={id}"),
        None,
        StatusCode::OK,
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn common_delegated_writer_creates_and_updates_without_dedicated_drive_grant() {
    let f = Fixture::new().await;
    f.adopt_policy(STANDARD_EXECUTION, STANDARD_DELEGATION)
        .await;
    let child = writer(&f, "drive-writer").await;
    let root = root(&f, &child).await;
    let saved = mutate_as(
        &f,
        &child,
        "create",
        create(&root, "delegated.txt", "first"),
        StatusCode::OK,
    )
    .await;
    let id = saved["entry"]["entry"]["node_id"].as_str().unwrap();
    assert_eq!(read(&f, &f.source, id).await["text"], "first");
    let updated = mutate_as(
        &f,
        &child,
        "update",
        json!({"operation":"update_text",
        "id":reference(id),"expected_mutation_id":saved["entry"]["last_mutation_id"],
        "text":"second","content_type":"text/plain"}),
        StatusCode::OK,
    )
    .await;
    assert_eq!(read(&f, &child, id).await["text"], "second");
    // Standard delegation is broader than the selected, frozen child grant.
    mutate_as(
        &f,
        &child,
        "unselected-delete",
        json!({"operation":"delete","id":reference(id),
        "expected_mutation_id":updated["entry"]["last_mutation_id"]}),
        StatusCode::FORBIDDEN,
    )
    .await;
    mutate_as(
        &f,
        &f.source,
        "body-still-read-only",
        create(&root, "body.txt", "no"),
        StatusCode::FORBIDDEN,
    )
    .await;
    assert_eq!(read(&f, &f.source, id).await["text"], "second");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn revoked_then_regranted_delegation_does_not_revive_old_drive_writer_or_replay() {
    let f = Fixture::new().await;
    f.adopt_policy(STANDARD_EXECUTION, STANDARD_DELEGATION)
        .await;
    let child = writer(&f, "before-revoke").await;
    let root = root(&f, &child).await;
    let mutation = create(&root, "before.txt", "retained");
    let saved = mutate_as(&f, &child, "committed", mutation.clone(), StatusCode::OK).await;
    let id = saved["entry"]["entry"]["node_id"].as_str().unwrap();
    let grant = f.core_grant(&child);
    // A retained pre-migration Drive row is audit data, not an alternate allow
    // path after common policy revocation. Seed through its owner-checked store.
    let legacy = f
        .api
        .store
        .create_workspace_drive_grant(&server_api::DriveGrantResponse {
            grant_id: String::new(),
            workspace_id: TEST_WORKSPACE_ID.into(),
            runtime_id: child.runtime_id.clone(),
            worker_id: child.worker_id.clone(),
            access: server_api::DriveAccess::ReadWrite,
            revoked: false,
            created_by: format!("account-{TEST_WORKSPACE_ID}"),
            created_at: String::new(),
            revoked_by: None,
            revoked_at: None,
        })
        .unwrap();
    assert!(!legacy.revoked);
    // No Drive request during the revoked interval: immutable policy history,
    // rather than an opportunistic denial cache, must prevent ABA resurrection.
    f.adopt_policy(STANDARD_EXECUTION, "{}").await;
    f.adopt_policy(STANDARD_EXECUTION, STANDARD_DELEGATION)
        .await;
    mutate_as(&f, &child, "committed", mutation, StatusCode::FORBIDDEN).await;
    mutate_as(
        &f,
        &child,
        "after-regrant",
        create(&root, "old.txt", "no"),
        StatusCode::FORBIDDEN,
    )
    .await;
    call(&f, &child, "GET", "root", None, StatusCode::FORBIDDEN).await;
    assert_eq!(f.core_grant(&child), grant);
    let fresh = writer(&f, "fresh-after-regrant").await;
    mutate_as(
        &f,
        &fresh,
        "fresh-write",
        create(&root, "fresh.txt", "yes"),
        StatusCode::OK,
    )
    .await;
    assert_eq!(read(&f, &f.source, id).await["text"], "retained");
    let listing = call(
        &f,
        &f.source,
        "GET",
        &format!("list?entry_workspace_id={TEST_WORKSPACE_ID}&id={root}"),
        None,
        StatusCode::OK,
    )
    .await;
    let names: Vec<_> = listing["entries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| entry["name"].as_str().unwrap())
        .collect();
    assert_eq!(names.len(), 2);
    assert!(names.contains(&"before.txt") && names.contains(&"fresh.txt"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn common_drive_permissions_do_not_authorize_foreign_entries_or_fake_worker_sources() {
    let f = Fixture::new().await;
    f.adopt_policy(STANDARD_EXECUTION, STANDARD_DELEGATION)
        .await;
    let child = writer(&f, "workspace-bound-writer").await;
    let root = root(&f, &child).await;
    let saved = owner_document(&f, &root).await;
    let id = saved["entry"]["entry"]["node_id"].as_str().unwrap();
    call(
        &f,
        &child,
        "GET",
        &format!("read-text?entry_workspace_id=foreign&id={id}&max_bytes=4096"),
        None,
        StatusCode::FORBIDDEN,
    )
    .await;
    let mut foreign_create = create(&root, "foreign.txt", "no");
    foreign_create["parent"]["workspace_id"] = json!("foreign");
    mutate_as(
        &f,
        &child,
        "foreign-parent",
        foreign_create,
        StatusCode::FORBIDDEN,
    )
    .await;
    mutate_as(
        &f,
        &child,
        "foreign-entry",
        json!({"operation":"update_text",
        "id":{"workspace_id":"foreign","node_id":id},
        "expected_mutation_id":saved["entry"]["last_mutation_id"],
        "text":"no","content_type":"text/plain"}),
        StatusCode::FORBIDDEN,
    )
    .await;
    let unknown = RuntimeWorkerRef::new(&f.source.runtime_id, Uuid::now_v7().to_string());
    call(&f, &unknown, "GET", "root", None, StatusCode::UNAUTHORIZED).await;
    // Even a valid human token must not make unsigned, self-claimed Runtime
    // headers fall back to browser authority.
    let mut forged = human_request(&f.owner, "GET", &path("root"), None);
    forged
        .headers_mut()
        .insert("x-yoi-runtime-id", f.source.runtime_id.parse().unwrap());
    forged
        .headers_mut()
        .insert("x-yoi-worker-id", child.worker_id.parse().unwrap());
    let (status, _) = response(&f.api, forged).await;
    assert!(
        matches!(status, StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN),
        "{status}"
    );
    assert_eq!(read(&f, &f.source, id).await["text"], "visible text");
}
