//! Worker-side integration across real Feature invocation, WIP Client/Host and the production
//! WorkspaceConfigBackend. Only WorkspaceClient transport is substituted by a deterministic router
//! retaining applied effects and modeling the published auth/CAS/response contract. These ordinary
//! worker lib tests do not replace canonical persistence/projection tests owned by Backend.
use super::*;
use crate::feature::FeatureRegistryBuilder;
use crate::feature::builtin::backend_diagnostic::tests::Capture;
use crate::hook::HookRegistryBuilder;
use crate::wip::{WipMountRegistry, WipOperationError, WipRuntime};
use crate::worker::{
    WorkspaceClient, WorkspaceClientError, WorkspaceRequest, WorkspaceRequestMethod,
    WorkspaceResponse,
};
use agen::tool::ToolExecutionContext;
use protocol::{FeatureInvocation, FeatureInvocationIdentity};
use serde::Serialize;
use serde_json::{Value as Json, json};
use server_api::*;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};
use tracing::instrument::WithSubscriber;
use wip_protocol::ProtocolErrorCode;

#[derive(Clone, Copy, Debug)]
enum AttachFault {
    ReplyLost,
    AliasMismatch,
}

#[derive(Debug)]
struct State {
    operation_denied: bool,
    denied_path: Option<String>,
    permissions: Option<Vec<server_api::authorization::ScopedPermission>>,
    authorization_status: Option<u16>,
    entrypoints: Vec<String>,
    authorizations: Vec<server_api::authorization::OperationAuthorizationRequest>,
    granted: bool,
    read_only: bool,
    active: Option<WorkspaceConfigAttachment>,
    next_connection: u64,
    entries: BTreeMap<String, (ConfigContentType, String)>,
    commits: Vec<WorkspaceConfigCommitRequest>,
    requests: Vec<WorkspaceRequest>,
    applied_commits: usize,
    malformed_read_reply: Option<&'static str>,
    malformed_observe_reply: Option<&'static str>,
    lose_postcommit_observe_reply: bool,
    fail_commit: bool,
    fail_current: Option<usize>,
    contradictory_current: bool,
    lose_commit_reply: bool,
    attach_fault: Option<AttachFault>,
    race_commit: bool,
    mismatched_commit_reply: Option<&'static str>,
}
#[derive(Debug)]
struct Router {
    workspace: &'static str,
    state: Arc<Mutex<State>>,
}
impl Router {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            workspace: "workspace-1",
            state: Arc::new(Mutex::new(State {
                operation_denied: false,
                denied_path: None,
                permissions: None,
                authorization_status: None,
                entrypoints: vec!["main.dcdl".into()],
                authorizations: Vec::new(),
                granted: true,
                read_only: false,
                active: None,
                next_connection: 0,
                entries: BTreeMap::from([
                    (
                        "main.dcdl".into(),
                        (ConfigContentType::Decodal, "model = old".into()),
                    ),
                    (
                        "profiles/team/deep/model.dcdl".into(),
                        (ConfigContentType::Decodal, "model = deep".into()),
                    ),
                ]),
                commits: Vec::new(),
                requests: Vec::new(),
                applied_commits: 0,
                malformed_read_reply: None,
                malformed_observe_reply: None,
                lose_postcommit_observe_reply: false,
                fail_commit: false,
                fail_current: None,
                contradictory_current: false,
                lose_commit_reply: false,
                attach_fault: None,
                race_commit: false,
                mismatched_commit_reply: None,
            })),
        })
    }
}
fn response<T: Serialize>(value: &T) -> WorkspaceResponse {
    WorkspaceResponse {
        content_type: None,
        status: 200,
        body: serde_json::to_string(value).unwrap(),
    }
}
fn denied(status: u16, classification: WorkspaceConfigFailureClassification) -> WorkspaceResponse {
    // Deliberately unsafe provider text must never be propagated by the adapter.
    WorkspaceResponse {
        content_type: None,
        status,
        body: serde_json::to_string(&WorkspaceConfigApiError {
            status,
            code: "test".into(),
            message: "secret-token /private/host/config".into(),
            classification,
        })
        .unwrap(),
    }
}
fn digest(content: &str) -> String {
    config_source::digest_bytes(content.as_bytes())
}
impl State {
    fn tree_digest(&self) -> String {
        config_source::ConfigTreeSnapshot::from_entries(self.entries.iter().map(
            |(path, (content_type, content))| {
                config_source::ConfigEntry::new(
                    config_source::VirtualPath::parse(path).unwrap(),
                    match content_type {
                        ConfigContentType::Decodal => config_source::ConfigContentType::Decodal,
                        ConfigContentType::Text => config_source::ConfigContentType::Text,
                    },
                    content.clone(),
                )
                .unwrap()
            },
        ))
        .unwrap()
        .digest
    }
    fn validator(&self, path: &str) -> String {
        format!(
            "wc:{}:{}:{}",
            self.active.as_ref().unwrap().connection_id,
            self.tree_digest(),
            path
        )
    }
    fn node(&self, path: &str, kind: WorkspaceConfigNodeKind) -> WorkspaceConfigNode {
        let mut operations = match kind {
            WorkspaceConfigNodeKind::File => vec!["read".into()],
            _ => vec![],
        };
        if !self.read_only {
            match kind {
                WorkspaceConfigNodeKind::File => {
                    operations.extend(["write", "edit", "delete"].map(str::to_string))
                }
                WorkspaceConfigNodeKind::Missing => operations.push("create".into()),
                WorkspaceConfigNodeKind::Directory => {
                    operations.push("create".into());
                    if path.is_empty() {
                        operations.push("apply_changes".into());
                    }
                }
            }
        }
        WorkspaceConfigNode {
            path: path.into(),
            kind,
            validator: self.validator(path),
            digest: self.entries.get(path).map(|(_, s)| digest(s)),
            content_type: self.entries.get(path).map(|(t, _)| *t),
            operations,
        }
    }
}
impl WorkspaceClient for Router {
    fn workspace_id(&self) -> Option<&str> {
        Some(self.workspace)
    }
    fn kind(&self) -> &str {
        "typed-config-router"
    }
    fn is_available(&self) -> bool {
        true
    }
    fn execute(
        &self,
        request: WorkspaceRequest,
    ) -> Result<WorkspaceResponse, WorkspaceClientError> {
        let mut state = self.state.lock().unwrap();
        if request.path.ends_with("/authorization/check") {
            let input: server_api::authorization::OperationAuthorizationRequest =
                serde_json::from_str(request.body.as_deref().unwrap()).unwrap();
            state.authorizations.push(input.clone());
            let path_denied = matches!(&input.resource, server_api::authorization::PermissionResource::WorkspaceConfig {path, ..} if state.denied_path.as_ref() == Some(path));
            let needed = server_api::authorization::ScopedPermission {
                operation: input.operation.clone(),
                resource: input.resource.clone(),
            };
            let scope = state
                .permissions
                .as_ref()
                .map(|permissions| permissions.iter().find(|grant| grant.covers(&needed)));
            let status = state.authorization_status.unwrap_or_else(|| {
                if state.operation_denied || path_denied || matches!(scope, Some(None)) {
                    403
                } else {
                    200
                }
            });
            return Ok(if status != 200 {
                crate::worker::test_host_authorization_response(status, String::new())
            } else {
                let resource = scope
                    .flatten()
                    .map(|grant| &grant.resource)
                    .unwrap_or(&input.resource);
                response(&serde_json::json!({"scope": resource}))
            });
        }
        state.requests.push(request.clone());
        let prefix = "/api/w/workspace-1/workers/self/workspace-config";
        if self.workspace != "workspace-1" || !request.path.starts_with(prefix) || !state.granted {
            return Ok(denied(
                403,
                WorkspaceConfigFailureClassification::NotCommitted,
            ));
        }
        let suffix = request.path.strip_prefix(prefix).unwrap();
        if suffix.is_empty() {
            if request.method == WorkspaceRequestMethod::Get {
                if state.contradictory_current {
                    let mut error = denied(403, WorkspaceConfigFailureClassification::NotCommitted);
                    error.status = 503;
                    return Ok(error);
                }
                if state.fail_current == Some(state.requests.len()) {
                    return Ok(WorkspaceResponse {
                        content_type: None,
                        status: 503,
                        body: "unsafe provider diagnostic /private/host/config".into(),
                    });
                }
                return Ok(response(&state.active));
            }
            let attach: WorkspaceConfigAttachRequest =
                serde_json::from_str(request.body.as_ref().unwrap()).unwrap();
            assert_eq!(attach.alias.as_deref(), Some(ATTACHMENT_ALIAS));
            if attach.access == Some(WorkspaceConfigAccess::ReadWrite) && state.read_only {
                return Ok(denied(
                    403,
                    WorkspaceConfigFailureClassification::NotCommitted,
                ));
            }
            let already_attached = state.active.is_some();
            if !already_attached {
                state.next_connection += 1;
            }
            let access = attach.access.unwrap_or(if state.read_only {
                WorkspaceConfigAccess::ReadOnly
            } else {
                WorkspaceConfigAccess::ReadWrite
            });
            state.read_only |= access == WorkspaceConfigAccess::ReadOnly;
            let attachment = WorkspaceConfigAttachment {
                workspace_id: "workspace-1".into(),
                connection_id: format!("connection-{}", state.next_connection),
                alias: ATTACHMENT_ALIAS.into(),
                working_directory_id: "logical-grant-1".into(),
                access,
                name: "Workspace configuration".into(),
                purpose: "Canonical config".into(),
                content_path: CONTENT_ROOT.into(),
                already_attached,
            };
            state.active = Some(attachment.clone());
            match state.attach_fault.take() {
                Some(AttachFault::ReplyLost) => {
                    return Err(WorkspaceClientError::Request(
                        "secret-token /private/host/config reply lost after attach".into(),
                    ));
                }
                Some(AttachFault::AliasMismatch) => {
                    let mut invalid = attachment;
                    invalid.alias = "another-alias".into();
                    return Ok(response(&invalid));
                }
                None => {}
            }
            return Ok(response(&attachment));
        }
        let input: Json = serde_json::from_str(request.body.as_ref().unwrap()).unwrap();
        if state.active.as_ref().map(|a| a.connection_id.as_str())
            != input["connection_id"].as_str()
        {
            return Ok(denied(
                409,
                WorkspaceConfigFailureClassification::NotCommitted,
            ));
        }
        match suffix {
            "/observe" => {
                if state.lose_postcommit_observe_reply && state.applied_commits > 0 {
                    return Err(WorkspaceClientError::Request(
                        "secret-token /private/host/config".into(),
                    ));
                }
                let request: WorkspaceConfigObserveRequest = serde_json::from_value(input).unwrap();
                assert!(request.depth <= 8 && request.paths.len() <= 256);
                let mut kinds =
                    BTreeMap::from([(String::new(), WorkspaceConfigNodeKind::Directory)]);
                for path in state.entries.keys() {
                    kinds.insert(path.clone(), WorkspaceConfigNodeKind::File);
                    let mut path = path.as_str();
                    while let Some((parent, _)) = path.rsplit_once('/') {
                        kinds
                            .entry(parent.into())
                            .or_insert(WorkspaceConfigNodeKind::Directory);
                        path = parent;
                    }
                }
                let mut selected = BTreeSet::new();
                for path in &request.paths {
                    selected.insert(path.clone());
                    let prefix = if path.is_empty() {
                        String::new()
                    } else {
                        format!("{path}/")
                    };
                    for child in kinds.keys() {
                        if let Some(suffix) = child.strip_prefix(&prefix)
                            && child != path
                            && suffix.split('/').count() <= request.depth as usize
                        {
                            selected.insert(child.clone());
                        }
                    }
                }
                if selected.len() > 256 {
                    return Ok(denied(
                        413,
                        WorkspaceConfigFailureClassification::NotCommitted,
                    ));
                }
                let nodes = selected
                    .into_iter()
                    .map(|p| {
                        state.node(
                            &p,
                            *kinds.get(&p).unwrap_or(&WorkspaceConfigNodeKind::Missing),
                        )
                    })
                    .collect();
                let mut result = WorkspaceConfigObserveResponse {
                    connection_id: state.active.as_ref().unwrap().connection_id.clone(),
                    validator: state.validator(""),
                    digest: state.tree_digest(),
                    entrypoints: state.entrypoints.clone(),
                    nodes,
                };
                match state.malformed_observe_reply {
                    Some("empty") => result.nodes.clear(),
                    Some("invalid-root") => result.nodes[0].kind = WorkspaceConfigNodeKind::Missing,
                    Some("no-parent") if request.depth > 0 => {
                        result.nodes.retain(|n| !n.path.is_empty())
                    }
                    Some("no-parent") => {}
                    Some("connection") => {
                        result.connection_id = "secret-token /private/host/config".into()
                    }
                    Some("entrypoints") => result.entrypoints.clear(),
                    Some("scope") => result.nodes[0].path = "outside/path.dcdl".into(),
                    None => {}
                    Some(_) => unreachable!(),
                }
                Ok(response(&result))
            }
            "/read" => {
                let request: WorkspaceConfigReadRequest = serde_json::from_value(input).unwrap();
                if request.validator != state.validator(&request.path) {
                    return Ok(denied(
                        409,
                        WorkspaceConfigFailureClassification::NotCommitted,
                    ));
                }
                let Some((content_type, content)) = state.entries.get(&request.path) else {
                    return Ok(denied(
                        404,
                        WorkspaceConfigFailureClassification::NotCommitted,
                    ));
                };
                let mut result = WorkspaceConfigReadResponse {
                    path: request.path.clone(),
                    content: content.clone(),
                    content_type: *content_type,
                    digest: digest(content),
                    validator: state.validator(&request.path),
                };
                match state.malformed_read_reply {
                    Some("identity") => result.path = "secret-token /private/host/config".into(),
                    Some("size") => result.content = "x".repeat(256 * 1024 + 1),
                    None => {}
                    Some(_) => unreachable!(),
                }
                Ok(response(&result))
            }
            "/commit" => {
                let request: WorkspaceConfigCommitRequest = serde_json::from_value(input).unwrap();
                state.commits.push(request.clone());
                if state.race_commit {
                    state.entries.get_mut("main.dcdl").unwrap().1 = "model = concurrent".into();
                    state.race_commit = false;
                }
                if state.read_only {
                    return Ok(denied(
                        403,
                        WorkspaceConfigFailureClassification::NotCommitted,
                    ));
                }
                if request.validator != state.validator("")
                    || request.request.base_digest != state.tree_digest()
                {
                    return Ok(denied(
                        409,
                        WorkspaceConfigFailureClassification::NotCommitted,
                    ));
                }
                if state.fail_commit {
                    return Ok(denied(
                        500,
                        WorkspaceConfigFailureClassification::NotCommitted,
                    ));
                }
                let mut entries = state.entries.clone();
                for change in request.request.changes {
                    match change {
                        ConfigTreeChange::Create {
                            path,
                            content_type,
                            content,
                        } => {
                            if entries.contains_key(&path) {
                                return Ok(denied(
                                    409,
                                    WorkspaceConfigFailureClassification::NotCommitted,
                                ));
                            }
                            entries.insert(path, (content_type, content));
                        }
                        ConfigTreeChange::Update {
                            path,
                            expected_digest,
                            content,
                        } => {
                            let Some((kind, old)) = entries.get(&path) else {
                                return Ok(denied(
                                    409,
                                    WorkspaceConfigFailureClassification::NotCommitted,
                                ));
                            };
                            if digest(old) != expected_digest {
                                return Ok(denied(
                                    409,
                                    WorkspaceConfigFailureClassification::NotCommitted,
                                ));
                            }
                            entries.insert(path, (*kind, content));
                        }
                        ConfigTreeChange::Delete {
                            path,
                            expected_digest,
                        } => {
                            if entries
                                .get(&path)
                                .is_none_or(|(_, s)| digest(s) != expected_digest)
                            {
                                return Ok(denied(
                                    409,
                                    WorkspaceConfigFailureClassification::NotCommitted,
                                ));
                            }
                            entries.remove(&path);
                        }
                        ConfigTreeChange::Rename {
                            from,
                            to,
                            expected_digest,
                        } => {
                            if entries
                                .get(&from)
                                .is_none_or(|(_, s)| digest(s) != expected_digest)
                                || entries.contains_key(&to)
                            {
                                return Ok(denied(
                                    409,
                                    WorkspaceConfigFailureClassification::NotCommitted,
                                ));
                            }
                            let entry = entries.remove(&from).unwrap();
                            entries.insert(to, entry);
                        }
                    }
                }
                if entries.values().any(|(_, s)| s == "INVALID") {
                    return Ok(denied(
                        400,
                        WorkspaceConfigFailureClassification::NotCommitted,
                    ));
                }
                state.entries = entries;
                state.entrypoints = request.request.entrypoints;
                state.applied_commits += 1;
                if state.lose_commit_reply {
                    state.lose_commit_reply = false;
                    return Err(WorkspaceClientError::Request(
                        "secret-token /private/host/config".into(),
                    ));
                }
                let mut result = WorkspaceConfigCommitResponse {
                    validator: state.validator(""),
                    digest: state.tree_digest(),
                };
                match state.mismatched_commit_reply.take() {
                    Some("digest") => result.digest = "different-content".into(),
                    Some("validator") => result.validator = "different-authority".into(),
                    None => {}
                    Some(_) => unreachable!("unknown fixture mismatch"),
                }
                Ok(response(&result))
            }
            _ => panic!("unregistered endpoint: {suffix}"),
        }
    }
}
fn invocation(key: &str) -> FeatureInvocation {
    FeatureInvocation {
        invocation_id: key.into(),
        identity: FeatureInvocationIdentity(INVOCATION_ID.into()),
        name: FEATURE_ID.into(),
        arguments: vec![],
    }
}
fn runtime(client: Arc<dyn WorkspaceClient>) -> (WorkspaceConfigFeature, WipRuntime) {
    let feature = WorkspaceConfigFeature::for_workspace(client, true);
    let mut mounts = WipMountRegistry::new();
    wip::mount_workspace_config_wip(&mut mounts, &feature).unwrap();
    let runtime = WipRuntime::from_mounts(mounts, "worker-1@workspace-1".into()).unwrap();
    (feature, runtime)
}
fn interface(path: &str, attached: bool) -> wip_protocol::InterfaceReference {
    crate::wip::contextual_reference(
        if attached {
            "yoi.workspace-config/node/v1"
        } else {
            "yoi.workspace-config/attachment/v1"
        },
        path,
    )
}
async fn observe_interface(runtime: &WipRuntime, path: &str, _attached: bool) {
    runtime.tree(path.into(), 0, true).await.unwrap();
    runtime
        .prepare_call_observations(path.into(), true)
        .await
        .unwrap();
}
async fn call(
    runtime: &WipRuntime,
    path: &str,
    op: &str,
    args: Json,
) -> Result<agen::tool::ToolOutput, agen::tool::ToolError> {
    runtime
        .call(
            path.into(),
            match op {
                "edit" => crate::file_operation::Contract::Edit.reference(),
                "write" => crate::file_operation::Contract::Write.reference(),
                "read_lines" => crate::file_operation::Contract::ReadLines.reference(),
                "search_text" => crate::file_operation::Contract::SearchText.reference(),
                _ => interface(path, true),
            },
            match op {
                "read_lines" => "read",
                "search_text" => "search",
                _ => op,
            }
            .into(),
            args,
            ToolExecutionContext::direct(),
        )
        .await
}

#[tokio::test]
async fn workspace_config_production_slash_deep_discover_read_edit_and_atomic_import_changes() {
    let client = Router::new();
    let (feature, runtime) = runtime(client.clone());
    let mut tools = Vec::new();
    let report = FeatureRegistryBuilder::new()
        .with_module(feature)
        .install_into_pending(&mut tools, &mut HookRegistryBuilder::default());
    assert!(tools.is_empty() && !report.has_errors());
    assert_eq!(
        report
            .chat_invocations
            .feature_completions("workspace-c")
            .len(),
        1
    );
    assert!(
        report
            .chat_invocations
            .invoke(&invocation("slash-1"))
            .await
            .unwrap()
            .message
            .starts_with("Attached")
    );
    assert!(
        report
            .chat_invocations
            .invoke(&invocation("slash-2"))
            .await
            .unwrap()
            .message
            .starts_with("Already attached")
    );
    let discovered = runtime
        .tree(CONTENT_ROOT.into(), 5, true)
        .await
        .unwrap()
        .content
        .unwrap();
    assert!(discovered.contains("profiles/team/deep/model.dcdl"));
    assert!(!discovered.contains("model = deep"));
    let path = "/workspace-config/profiles/team/deep/model.dcdl";
    observe_interface(&runtime, path, true).await;
    assert!(
        call(&runtime, path, "read", json!({}))
            .await
            .unwrap()
            .content
            .unwrap()
            .contains("model = deep")
    );
    call(
        &runtime,
        path,
        "edit",
        json!({"old_string":"deep","new_string":"changed"}),
    )
    .await
    .unwrap();
    assert_eq!(
        client.state.lock().unwrap().entries["profiles/team/deep/model.dcdl"].1,
        "model = changed"
    );
    // Client receives the new path validator automatically, no model tracking.
    call(&runtime, path, "write", json!({"content":"model = second"}))
        .await
        .unwrap();
    observe_interface(&runtime, CONTENT_ROOT, true).await;
    call(
        &runtime,
        CONTENT_ROOT,
        "apply_changes",
        json!({"changes":[
            {"$case":"create","value":{"path":"profiles/new.dcdl","content":"model = imported"}},
            {"$case":"update","value":{"path":"main.dcdl","content":"import profiles/new.dcdl"}}
        ]}),
    )
    .await
    .unwrap();
    let state = client.state.lock().unwrap();
    assert_eq!(state.entries["main.dcdl"].1, "import profiles/new.dcdl");
    assert_eq!(state.entries["profiles/new.dcdl"].1, "model = imported");
    assert_eq!(state.commits.last().unwrap().request.changes.len(), 2);
    assert!(
        state
            .requests
            .iter()
            .all(|r| !r.path.contains("session") && !r.path.contains("bash"))
    );
}

#[tokio::test]
async fn workspace_config_production_native_attach_create_delete_and_detach_end_use() {
    let client = Router::new();
    let (_, runtime) = runtime(client.clone());
    observe_interface(&runtime, CONTENT_ROOT, false).await;
    runtime
        .call(
            CONTENT_ROOT.into(),
            interface(CONTENT_ROOT, false),
            "attach".into(),
            json!({}),
            ToolExecutionContext::direct(),
        )
        .await
        .unwrap();
    let directory = "/workspace-config/profiles";
    observe_interface(&runtime, directory, true).await;
    call(
        &runtime,
        directory,
        "create",
        json!({"path":"notes.txt", "content_type":"text", "content":"configuration notes"}),
    )
    .await
    .unwrap();
    assert_eq!(
        client.state.lock().unwrap().entries["profiles/notes.txt"].0,
        ConfigContentType::Text
    );
    let path = "/workspace-config/new/nested/file.dcdl";
    observe_interface(&runtime, path, true).await;
    call(&runtime, path, "create", json!({"content":"new = true"}))
        .await
        .unwrap();
    observe_interface(&runtime, path, true).await;
    call(&runtime, path, "delete", json!({})).await.unwrap();
    assert!(
        !client
            .state
            .lock()
            .unwrap()
            .entries
            .contains_key("new/nested/file.dcdl")
    );
    client.state.lock().unwrap().active = None;
    assert!(
        call(&runtime, "/workspace-config/main.dcdl", "read", json!({}))
            .await
            .is_err()
    );
    assert!(
        runtime
            .tree("/workspace-config/main.dcdl".into(), 0, true)
            .await
            .is_err()
    );
}

#[tokio::test]
async fn workspace_config_production_revocation_ro_cross_workspace_and_cache_isolation() {
    let client = Router::new();
    let (feature, runtime) = runtime(client.clone());
    feature.attach("grant", None).await.unwrap();
    let path = "/workspace-config/main.dcdl";
    observe_interface(&runtime, path, true).await;
    client.state.lock().unwrap().granted = false;
    assert!(call(&runtime, path, "read", json!({})).await.is_err());
    assert!(feature.attach("revoked", None).await.is_err());
    client.state.lock().unwrap().granted = true;
    client.state.lock().unwrap().read_only = true;
    client.state.lock().unwrap().active.as_mut().unwrap().access = WorkspaceConfigAccess::ReadOnly;
    assert!(
        feature
            .attach("explicit-write", Some(ConfigAccess::ReadWrite))
            .await
            .is_err()
    );
    observe_interface(&runtime, path, true).await;
    let descriptor = runtime
        .inspect(
            format!(
                "{}::{}",
                serde_json::to_string(path).unwrap(),
                serde_json::to_string(&interface(path, true).name).unwrap()
            ),
            true,
        )
        .await
        .unwrap()
        .content
        .unwrap();
    let descriptor: Json = serde_json::from_str(&descriptor).unwrap();
    let signature = descriptor["interface_signature"].as_str().unwrap();
    assert!(signature.contains("operation read\n"));
    assert!(!signature.contains("operation write\n"));
    assert!(
        call(&runtime, path, "write", json!({"content":"DENIED"}))
            .await
            .is_err()
    );
    let cross = Arc::new(Router {
        workspace: "other-workspace",
        state: client.state.clone(),
    });
    let (feature, other) = runtime_for_cross(cross);
    assert!(feature.attach("cross", None).await.is_err());
    assert!(other.tree(path.into(), 0, false).await.is_err());
    assert!(client.state.lock().unwrap().commits.is_empty());
}
fn runtime_for_cross(client: Arc<dyn WorkspaceClient>) -> (WorkspaceConfigFeature, WipRuntime) {
    runtime(client)
}

#[tokio::test]
async fn workspace_config_production_stale_content_and_commit_race_never_overwrite() {
    let client = Router::new();
    let (feature, runtime) = runtime(client.clone());
    feature.attach("initial", None).await.unwrap();
    let path = "/workspace-config/main.dcdl";
    observe_interface(&runtime, path, true).await;
    client
        .state
        .lock()
        .unwrap()
        .entries
        .get_mut("main.dcdl")
        .unwrap()
        .1 = "model = external".into();
    assert!(
        call(&runtime, path, "write", json!({"content":"overwritten"}))
            .await
            .is_err()
    );
    assert!(client.state.lock().unwrap().commits.is_empty());
    observe_interface(&runtime, path, true).await;
    client.state.lock().unwrap().race_commit = true;
    assert!(
        call(&runtime, path, "write", json!({"content":"raced"}))
            .await
            .is_err()
    );
    assert_eq!(
        client.state.lock().unwrap().entries["main.dcdl"].1,
        "model = concurrent"
    );
    assert_eq!(client.state.lock().unwrap().commits.len(), 1);
}

#[tokio::test]
async fn workspace_config_production_invalid_size_save_failure_unknown_are_safe_and_not_retried() {
    let client = Router::new();
    let (feature, runtime) = runtime(client.clone());
    feature.attach("initial", None).await.unwrap();
    let path = "/workspace-config/main.dcdl";
    for content in ["INVALID".into(), "x".repeat(256 * 1024 + 1)] {
        observe_interface(&runtime, path, true).await;
        let error = call(&runtime, path, "write", json!({"content":content}))
            .await
            .unwrap_err()
            .to_string();
        assert!(!error.contains("secret-token") && !error.contains("/private/host"));
        assert_eq!(
            client.state.lock().unwrap().entries["main.dcdl"].1,
            "model = old"
        );
    }
    observe_interface(&runtime, path, true).await;
    let before = client.state.lock().unwrap().commits.len();
    assert!(
        call(
            &runtime,
            path,
            "write",
            json!({"content":"valid","validator":"model-supplied"})
        )
        .await
        .is_err()
    );
    assert_eq!(before, client.state.lock().unwrap().commits.len());
    client.state.lock().unwrap().fail_commit = true;
    assert!(
        call(&runtime, path, "write", json!({"content":"valid"}))
            .await
            .is_err()
    );
    assert_eq!(
        client.state.lock().unwrap().entries["main.dcdl"].1,
        "model = old"
    );
    client.state.lock().unwrap().fail_commit = false;
    observe_interface(&runtime, path, true).await;
    client.state.lock().unwrap().lose_commit_reply = true;
    let count = client.state.lock().unwrap().commits.len();
    let error = call(
        &runtime,
        path,
        "write",
        json!({"content":"saved-but-reply-lost"}),
    )
    .await
    .unwrap_err()
    .to_string();
    assert!(error.contains("unknown"));
    assert!(!error.contains("secret-token") && !error.contains("/private/host"));
    assert_eq!(client.state.lock().unwrap().commits.len(), count + 1);
    assert_eq!(
        client.state.lock().unwrap().entries["main.dcdl"].1,
        "saved-but-reply-lost"
    );
}

#[tokio::test]
async fn post_commit_observation_mismatch_reports_unknown_without_replaying_write() {
    for field in ["digest", "validator"] {
        let client = Router::new();
        let (feature, runtime) = runtime(client.clone());
        feature.attach("initial", None).await.unwrap();
        let path = "/workspace-config/main.dcdl";
        observe_interface(&runtime, path, true).await;
        client.state.lock().unwrap().mismatched_commit_reply = Some(field);
        let capture = Capture::default();
        let error = call(&runtime, path, "write", json!({"content":"saved"}))
            .with_subscriber(capture.dispatch())
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("unknown"), "{field}: {error}");
        assert!(capture.text().contains("stage=Reconcile"));
        assert!(capture.text().contains("reason=Identity"));
        assert!(!capture.text().contains("saved"));
        let state = client.state.lock().unwrap();
        assert_eq!(state.commits.len(), 1);
        assert_eq!(state.entries["main.dcdl"].1, "saved");
        assert_eq!(state.applied_commits, 1);
    }
}

#[tokio::test]
async fn workspace_config_production_bounds_and_traversal_reject_before_content_calls() {
    let client = Router::new();
    let (feature, runtime) = runtime(client.clone());
    feature.attach("initial", None).await.unwrap();
    assert!(runtime.tree(CONTENT_ROOT.into(), 9, true).await.is_err());
    for path in [
        "/workspace-config/../secret",
        "/workspace-config//main.dcdl",
        "/workspace-config/./main.dcdl",
    ] {
        assert!(runtime.tree(path.into(), 0, true).await.is_err());
    }
    let path = format!("/workspace-config/{}", "a".repeat(513));
    assert!(runtime.tree(path, 0, true).await.is_err());
    assert!(client.state.lock().unwrap().commits.is_empty());
}

#[tokio::test]
async fn workspace_config_production_reattach_new_lifetime_rejects_old_same_bytes_cache() {
    let client = Router::new();
    let (feature, runtime) = runtime(client.clone());
    let first = feature.attach("first", None).await.unwrap();
    let path = "/workspace-config/main.dcdl";
    observe_interface(&runtime, path, true).await;
    client.state.lock().unwrap().active = None;
    let second = feature.attach("second", None).await.unwrap();
    assert_ne!(first.connection_id, second.connection_id);
    let error = call(&runtime, path, "write", json!({"content":"bad"}))
        .await
        .unwrap_err()
        .to_string();
    assert!(error.contains("ValidatorMismatch"), "{error}");
    assert!(client.state.lock().unwrap().commits.is_empty());
    observe_interface(&runtime, path, true).await;
    call(&runtime, path, "write", json!({"content":"new-lifetime"}))
        .await
        .unwrap();
    assert_eq!(
        client.state.lock().unwrap().entries["main.dcdl"].1,
        "new-lifetime"
    );
}

#[tokio::test]
async fn workspace_config_production_cumulative_node_limit_and_edit_growth_are_bounded() {
    let client = Router::new();
    let (feature, runtime) = runtime(client.clone());
    feature.attach("initial", None).await.unwrap();
    let path = "/workspace-config/main.dcdl";
    observe_interface(&runtime, path, true).await;
    let before = client.state.lock().unwrap().commits.len();
    assert!(
        call(
            &runtime,
            path,
            "edit",
            json!({
                "old_string":"o", "new_string":"x".repeat(256*1024), "replace_all":true
            })
        )
        .await
        .is_err()
    );
    assert_eq!(client.state.lock().unwrap().commits.len(), before);
    {
        let mut state = client.state.lock().unwrap();
        for i in 0..90 {
            state.entries.insert(
                format!("groups/{i}/nested/f.dcdl"),
                (ConfigContentType::Decodal, "x = true".into()),
            );
        }
    }
    // No individual depth-1 response exceeds the cap; the whole Host traversal
    // must nevertheless stop before exceeding 256 Objects.
    let error = runtime
        .tree(CONTENT_ROOT.into(), 4, true)
        .await
        .unwrap_err();
    assert!(error.to_string().contains("ResourceLimitExceeded"));
}

#[tokio::test]
async fn workspace_config_production_backend_failure_is_not_hidden_as_unauthorized_absence() {
    let client = Router::new();
    client.state.lock().unwrap().fail_current = Some(1);
    let (_, runtime) = runtime(client);
    let error = runtime
        .tree(CONTENT_ROOT.into(), 0, true)
        .await
        .unwrap_err();
    let message = error.to_string();
    assert!(message.contains("Internal"), "{message}");
    assert!(!message.contains("/private/host/config"));
}

#[tokio::test]
async fn workspace_config_edit_shared_argument_rejection_never_commits() {
    let client = Router::new();
    let (feature, runtime) = runtime(client.clone());
    feature.attach("initial", None).await.unwrap();
    let path = "/workspace-config/main.dcdl";
    observe_interface(&runtime, path, true).await;
    for (args, expected) in [
        (
            json!({"old_string":"old","new_string":"old"}),
            "old_string and new_string are identical",
        ),
        (
            json!({"old_string":"old","new_string":"new","replace_all":"true"}),
            "expected boolean",
        ),
    ] {
        let error = call(&runtime, path, "edit", args).await.unwrap_err();
        assert!(error.to_string().contains(expected), "{error:?}");
        let state = client.state.lock().unwrap();
        assert!(state.commits.is_empty());
        assert_eq!(state.entries["main.dcdl"].1, "model = old");
        // Argument-only rejection must not even fetch a preimage.
        assert!(
            state
                .requests
                .iter()
                .all(|request| !request.path.ends_with("/read"))
        );
    }
    // Rejection has not made the observation stale or poisoned the commit path.
    call(
        &runtime,
        path,
        "edit",
        json!({"old_string":"old","new_string":"新"}),
    )
    .await
    .unwrap();
    let state = client.state.lock().unwrap();
    assert_eq!(state.commits.len(), 1);
    assert_eq!(state.entries["main.dcdl"].1, "model = 新");
}

#[tokio::test]
async fn workspace_config_production_ungranted_root_does_not_poison_worldspace_discovery() {
    let client = Router::new();
    client.state.lock().unwrap().granted = false;
    let (_, runtime) = runtime(client.clone());
    let discovery = runtime.tree("/".into(), 2, true).await.unwrap();
    let discovery: Json = serde_json::from_str(discovery.content.as_deref().unwrap()).unwrap();
    assert_eq!(discovery["tree"]["children"], json!([]));
    assert_eq!(discovery["tree"]["path"], "/");
    assert!(runtime.tree(CONTENT_ROOT.into(), 0, true).await.is_err());
    assert!(
        client
            .state
            .lock()
            .unwrap()
            .requests
            .iter()
            .all(|r| r.method == WorkspaceRequestMethod::Get)
    );
}

#[tokio::test]
async fn common_read_only_text_windows_search_and_rejections_preserve_backend_authority() {
    let client = Router::new();
    {
        let mut state = client.state.lock().unwrap();
        state.read_only = true;
        state.entries.get_mut("main.dcdl").unwrap().1 = "α\r\nneedle.*\nNeedle.*\nlast\n".into();
    }
    let (feature, runtime) = runtime(client.clone());
    feature.attach("read-only", None).await.unwrap();
    let path = "/workspace-config/main.dcdl";
    observe_interface(&runtime, path, true).await;
    let object = runtime
        .inspect(path.into(), true)
        .await
        .unwrap()
        .content
        .unwrap();
    assert!(object.contains(&crate::file_operation::Contract::ReadLines.reference().name));
    assert!(object.contains(&crate::file_operation::Contract::SearchText.reference().name));
    assert!(!object.contains(&crate::file_operation::Contract::Write.reference().name));
    assert!(!object.contains(&crate::file_operation::Contract::Edit.reference().name));
    let read = call(&runtime, path, "read_lines", json!({"offset":1,"limit":2}))
        .await
        .unwrap();
    let read: Json = serde_json::from_str(read.content.as_deref().unwrap()).unwrap();
    assert!(read["content"].as_str().unwrap().contains("needle.*"));
    assert!(read["content"].as_str().unwrap().contains("Needle.*"));
    assert!(!read["content"].as_str().unwrap().contains('α'));
    assert_eq!(read["next_offset"], 3);
    assert_eq!(read["truncated"], true);
    let search = call(
        &runtime,
        path,
        "search_text",
        json!({"pattern":"needle.*","limit":3}),
    )
    .await
    .unwrap();
    let search: Json = serde_json::from_str(search.content.as_deref().unwrap()).unwrap();
    assert_eq!(search["matches"], json!([{"line":2,"text":"needle.*"}]));
    assert_eq!(search["next_offset"], 3);
    assert_eq!(search["truncated"], true);
    for (op, arguments) in [
        ("read_lines", json!({"limit":0})),
        ("read_lines", json!({"limit":2001})),
        ("search_text", json!({"pattern":""})),
        (
            "search_text",
            json!({"pattern":"x","case_insensitive":true}),
        ),
    ] {
        let before = client
            .state
            .lock()
            .unwrap()
            .requests
            .iter()
            .filter(|r| r.path.ends_with("/read"))
            .count();
        assert!(call(&runtime, path, op, arguments).await.is_err());
        let after = client
            .state
            .lock()
            .unwrap()
            .requests
            .iter()
            .filter(|r| r.path.ends_with("/read"))
            .count();
        assert_eq!(before, after);
    }
    assert!(
        call(&runtime, path, "write", json!({"content":"denied"}))
            .await
            .is_err()
    );
    client.state.lock().unwrap().granted = false;
    assert!(call(&runtime, path, "read_lines", json!({})).await.is_err());
    assert!(client.state.lock().unwrap().commits.is_empty());
}

#[tokio::test]
async fn common_text_read_refuses_oversized_rendered_window() {
    let client = Router::new();
    let (feature, runtime) = runtime(client.clone());
    feature.attach("bounded", None).await.unwrap();
    let path = "/workspace-config/main.dcdl";
    client
        .state
        .lock()
        .unwrap()
        .entries
        .get_mut("main.dcdl")
        .unwrap()
        .1 = "x".repeat(64 * 1024);
    observe_interface(&runtime, path, true).await;
    let error = call(&runtime, path, "read_lines", json!({}))
        .await
        .unwrap_err()
        .to_string();
    assert!(error.contains("ResourceLimitExceeded"), "{error}");
    assert!(client.state.lock().unwrap().commits.is_empty());
}

#[tokio::test]
async fn workspace_config_backend_validators_reject_path_and_connection_transplant_even_for_identical_sources()
 {
    use crate::wip::WipOperationError;
    use wip_protocol::ProtocolErrorCode;
    let client = Router::new();
    let path = "profiles/team/deep/model.dcdl";
    client
        .state
        .lock()
        .unwrap()
        .entries
        .get_mut(path)
        .unwrap()
        .1 = "model = old".into();
    let (feature, runtime) = runtime(client.clone());
    let first = feature.attach("path-binding", None).await.unwrap();
    let backend = backend::WorkspaceConfigBackend::new(client.clone());
    let (main_validator, deep_validator) = {
        let state = client.state.lock().unwrap();
        (state.validator("main.dcdl"), state.validator(path))
    };
    assert_ne!(main_validator, deep_validator);
    let read = |connection_id: String, validator: String| WorkspaceConfigReadRequest {
        connection_id,
        path: path.into(),
        validator,
    };
    let result = backend
        .post::<WorkspaceConfigReadResponse, _>(
            "/read",
            &read(first.connection_id.clone(), main_validator),
            false,
        )
        .await;
    assert!(
        matches!(result.map_err(failure::ConfigFailure::into_source), Err(WipOperationError::Protocol(error)) if error.code == ProtocolErrorCode::ValidatorMismatch)
    );
    let result: WorkspaceConfigReadResponse = backend
        .post(
            "/read",
            &read(first.connection_id.clone(), deep_validator.clone()),
            false,
        )
        .await
        .unwrap_or_else(|_| panic!("correct path validator rejected"));
    assert_eq!(result.content, "model = old");
    assert_eq!(result.validator, deep_validator);
    client.state.lock().unwrap().active = None;
    let second = feature.attach("connection-binding", None).await.unwrap();
    assert_ne!(first.connection_id, second.connection_id);
    for connection in [first.connection_id, second.connection_id.clone()] {
        let result = backend
            .post::<WorkspaceConfigReadResponse, _>(
                "/read",
                &read(connection, deep_validator.clone()),
                false,
            )
            .await;
        assert!(
            matches!(result.map_err(failure::ConfigFailure::into_source), Err(WipOperationError::Protocol(error)) if error.code == ProtocolErrorCode::ValidatorMismatch)
        );
    }
    // Fresh path/connection observation restores native common mutation access,
    // and the returned exact post-operation validator also supports common reads.
    let route = format!("/workspace-config/{path}");
    observe_interface(&runtime, &route, true).await;
    call(
        &runtime,
        &route,
        "write",
        json!({"content":"model = updated"}),
    )
    .await
    .unwrap();
    let result = call(&runtime, &route, "read_lines", json!({}))
        .await
        .unwrap();
    assert!(result.content.unwrap().contains("model = updated"));
    assert_eq!(client.state.lock().unwrap().commits.len(), 1);
}

#[tokio::test]
async fn production_read_validation_retains_reason_without_committing() {
    for (fault, reason) in [("identity", "Identity"), ("size", "ResponseSize")] {
        let client = Router::new();
        let (feature, runtime) = runtime(client.clone());
        feature.attach("initial", None).await.unwrap();
        let path = "/workspace-config/main.dcdl";
        observe_interface(&runtime, path, true).await;
        client.state.lock().unwrap().malformed_read_reply = Some(fault);
        let capture = Capture::default();
        let error = call(&runtime, path, "read", json!({}))
            .with_subscriber(capture.dispatch())
            .await
            .unwrap_err()
            .to_string();
        let text = capture.text();
        assert!(text.contains(&format!("reason={reason}")), "{text}");
        assert!(text.contains("stage=Response"));
        assert!(!error.contains("unknown"));
        assert!(!text.contains("secret-token") && !text.contains("/private/host"));
        assert!(!error.contains("secret-token") && !error.contains("/private/host"));
        let state = client.state.lock().unwrap();
        assert_eq!(state.applied_commits, 0);
        assert_eq!(state.entries["main.dcdl"].1, "model = old");
    }
}

#[tokio::test]
async fn production_observation_validation_retains_reason_without_committing() {
    for (fault, reason) in [
        ("connection", "Identity"),
        ("entrypoints", "InvalidMetadata"),
        ("scope", "InvalidMetadata"),
    ] {
        let client = Router::new();
        let (feature, runtime) = runtime(client.clone());
        feature.attach("initial", None).await.unwrap();
        client.state.lock().unwrap().malformed_observe_reply = Some(fault);
        let capture = Capture::default();
        let error = runtime
            .tree("/workspace-config/main.dcdl".into(), 0, true)
            .with_subscriber(capture.dispatch())
            .await
            .unwrap_err()
            .to_string();
        let text = capture.text();
        assert!(text.contains(&format!("reason={reason}")), "{text}");
        assert!(text.contains("stage=Response"));
        assert!(!text.contains("secret-token") && !text.contains("/private/host"));
        assert!(!error.contains("secret-token") && !error.contains("/private/host"));
        assert_eq!(client.state.lock().unwrap().applied_commits, 0);
    }
}

#[tokio::test]
async fn production_postcommit_transport_loss_retains_cause_and_unknown_without_retry() {
    let client = Router::new();
    let (feature, runtime) = runtime(client.clone());
    feature.attach("initial", None).await.unwrap();
    let path = "/workspace-config/main.dcdl";
    observe_interface(&runtime, path, true).await;
    client.state.lock().unwrap().lose_postcommit_observe_reply = true;
    let capture = Capture::default();
    let error = call(
        &runtime,
        path,
        "write",
        json!({"content":"saved-before-observation-loss"}),
    )
    .with_subscriber(capture.dispatch())
    .await
    .unwrap_err();
    let agen::tool::ToolError::ExecutionFailure(output) = &error else {
        panic!("postcommit observation cause lost")
    };
    let report: Json = serde_json::from_str(output.content.as_deref().unwrap()).unwrap();
    let error_contract::DecodeFailure::Known(cause) =
        error_contract::decode_failure::<failure::ConfigFailureDetails>(
            &serde_json::to_vec(&report["failure"]).unwrap(),
            error_contract::Budget::new(65536, 65536),
        )
    else {
        panic!("postcommit observation cause is not decodable")
    };
    assert_eq!(
        cause.facts().cause().operation,
        failure::ConfigFailureOperation::Observe
    );
    assert_eq!(
        cause.facts().cause().stage,
        failure::ConfigFailureStage::Reconcile
    );
    assert_eq!(
        cause.facts().cause().reason,
        failure::ConfigFailureReason::Communication
    );
    assert_eq!(report["result"]["kind"], "outcome_unknown");
    assert!(output.summary.contains("do not resend"));
    let error = error.to_string();
    assert!(error.contains("unknown"));
    let text = capture.text();
    assert!(
        text.lines().any(
            |event| event.contains("reason=Communication") && event.contains("stage=Reconcile")
        ),
        "{text}"
    );
    assert!(
        !text.contains("reason=UnrecognizedResponse"),
        "must not invent a response-decode cause for transport loss"
    );
    assert!(!text.contains("secret-token") && !text.contains("/private/host"));
    assert!(!text.contains("saved-before-observation-loss"));
    assert!(!error.contains("secret-token") && !error.contains("/private/host"));
    let correlations: BTreeSet<_> = text
        .lines()
        .filter_map(|line| line.split("correlation=").nth(1))
        .filter_map(|tail| tail.split(';').next())
        .collect();
    assert_eq!(
        correlations.len(),
        1,
        "lost postcommit observation must correlate to original commit"
    );
    let state = client.state.lock().unwrap();
    assert_eq!(state.commits.len(), 1);
    assert_eq!(state.applied_commits, 1);
    assert_eq!(
        state.entries["main.dcdl"].1,
        "saved-before-observation-loss"
    );
}

#[tokio::test]
async fn native_config_commit_failure_retains_cause_and_settlement_in_reopened_model_history() {
    use failure::{ConfigFailureDetails, ConfigFailureOperation, ConfigFailureReason};
    for unknown in [false, true] {
        let client = Router::new();
        let (feature, runtime) = runtime(client.clone());
        feature.attach("native-failure", None).await.unwrap();
        let path = "/workspace-config/main.dcdl";
        observe_interface(&runtime, path, true).await;
        {
            let mut state = client.state.lock().unwrap();
            state.lose_commit_reply = unknown;
            state.fail_commit = !unknown;
        }
        let error = call(&runtime, path, "write", json!({"content":"native-saved"}))
            .await
            .unwrap_err();
        let result = agen::tool::ToolResult::from_error("config-native-failure", error);
        assert!(result.is_error);
        let history = crate::test_support::reopen_result(result);
        let agen::Item::ToolResult {
            summary,
            content: Some(content),
            disposition,
            is_error,
            ..
        } = &history
        else {
            panic!("config Invoke lost its structured cause on Session replay")
        };
        assert!(*is_error);
        assert_eq!(*disposition, agen::ToolResultDisposition::Error);
        assert!(!content.contains("secret-token") && !content.contains("/private/host"));
        let report: Json = serde_json::from_str(content).unwrap();
        let error_contract::DecodeFailure::Known(cause) =
            error_contract::decode_failure::<ConfigFailureDetails>(
                &serde_json::to_vec(&report["failure"]).unwrap(),
                error_contract::Budget::new(65536, 65536),
            )
        else {
            panic!("config cause missing")
        };
        assert_eq!(
            cause.facts().cause().operation,
            ConfigFailureOperation::Commit
        );
        assert_eq!(
            cause.facts().cause().reason,
            if unknown {
                ConfigFailureReason::Communication
            } else {
                ConfigFailureReason::BackendRejected
            }
        );
        assert_eq!(
            report["result"]["kind"],
            if unknown {
                "outcome_unknown"
            } else {
                "protocol_failure"
            }
        );
        assert_eq!(
            runtime.audit().last().unwrap().outcome,
            if unknown {
                crate::wip::WipAuditOutcome::OutcomeUnknown
            } else {
                crate::wip::WipAuditOutcome::Rejected
            }
        );
        if unknown {
            assert!(summary.contains("outcome unknown") && summary.contains("do not resend"));
            let mut request_history = vec![history];
            assert_eq!(agen::prune::project(&mut request_history, &[0]), 1);
            assert!(
                matches!(&request_history[0], agen::Item::ToolResult { summary, content: None, .. }
                if summary.contains("outcome unknown") && summary.contains("do not resend"))
            );
            observe_interface(&runtime, path, true).await;
            let read = call(&runtime, path, "read", json!({})).await.unwrap();
            assert!(read.content.unwrap().contains("native-saved"));
        }
        let state = client.state.lock().unwrap();
        assert_eq!(state.commits.len(), 1, "no automatic resend");
        assert_eq!(state.applied_commits, usize::from(unknown));
        assert_eq!(
            state.entries["main.dcdl"].1,
            if unknown {
                "native-saved"
            } else {
                "model = old"
            }
        );
    }
}

#[tokio::test]
async fn typed_lost_commit_reply_keeps_unknown_and_reads_applied_state_without_resending() {
    use failure::{
        ConfigFailureOperation as Op, ConfigFailureReason as Cause, ConfigFailureStage as Stage,
    };
    let client = Router::new();
    let (feature, _) = runtime(client.clone());
    let attachment = feature.attach("typed-loss", None).await.unwrap();
    let backend = backend::WorkspaceConfigBackend::new(client.clone());
    let request = {
        let mut state = client.state.lock().unwrap();
        state.lose_commit_reply = true;
        json!({
            "connection_id": attachment.connection_id,
            "validator": state.validator(""),
            "request": {
                "base_digest": state.tree_digest(), "entrypoints": state.entrypoints,
                "changes": [{"kind":"update", "path":"main.dcdl", "expected_digest":digest(&state.entries["main.dcdl"].1), "content":"saved-after-reply-loss"}]
            }
        })
    };
    let error = backend
        .post::<WorkspaceConfigCommitResponse, _>("/commit", &request, true)
        .await
        .unwrap_err();
    assert_eq!(error.details().operation, Op::Commit);
    assert_eq!(error.details().stage, Stage::Request);
    assert_eq!(error.details().reason, Cause::Communication);
    failure::tests::assert_projection(*error.details());
    assert!(matches!(
        error.source_error(),
        WipOperationError::OutcomeUnknown(_)
    ));
    assert!(matches!(
        error.into_source(),
        WipOperationError::OutcomeUnknown(_)
    ));
    let read_request = {
        let state = client.state.lock().unwrap();
        assert_eq!(state.commits.len(), 1);
        assert_eq!(state.applied_commits, 1);
        json!({"connection_id":attachment.connection_id, "path":"main.dcdl", "validator":state.validator("main.dcdl")})
    };
    let read: WorkspaceConfigReadResponse =
        backend.post("/read", &read_request, false).await.unwrap();
    assert_eq!(read.content, "saved-after-reply-loss");
    {
        let state = client.state.lock().unwrap();
        assert_eq!(state.applied_commits, 1);
        assert_eq!(state.commits.len(), 1);
    }
    // The old successful read/attachment does not grant the next read.
    client.state.lock().unwrap().operation_denied = true;
    let before = client.state.lock().unwrap().requests.len();
    let error = backend
        .post::<WorkspaceConfigReadResponse, _>("/read", &read_request, false)
        .await
        .unwrap_err();
    assert_eq!(error.details().reason, Cause::AuthorizationDenied);
    failure::tests::assert_projection(*error.details());
    assert!(
        matches!(error.into_source(), WipOperationError::Protocol(error) if error.code == ProtocolErrorCode::PermissionDenied)
    );
    let state = client.state.lock().unwrap();
    assert_eq!(state.requests.len(), before);
    assert_eq!(state.applied_commits, 1);
}

#[path = "authorization_tests.rs"]
mod authorization_tests;

#[tokio::test]
async fn denied_config_operations_have_no_provider_access_or_attachment_effects() {
    for operation in ["current", "attach", "observe", "read", "commit"] {
        let client = Router::new();
        client.state.lock().unwrap().operation_denied = true;
        let backend = backend::WorkspaceConfigBackend::new(client.clone());
        let result = match operation {
            "current" => backend.current_async().await.map(|_| ()),
            "attach" => backend.post::<Json, _>("", &json!({"alias":"workspace-config", "access":"read_only"}), true).await.map(|_| ()),
            "observe" => backend.post::<Json, _>("/observe", &json!({"connection_id":"c", "paths":["profiles"], "depth":1}), false).await.map(|_| ()),
            "read" => backend.post::<Json, _>("/read", &json!({"connection_id":"c", "path":"main.dcdl", "validator":"v"}), false).await.map(|_| ()),
            "commit" => backend.post::<Json, _>("/commit", &json!({"connection_id":"c", "validator":"v", "request":{"base_digest":"d", "entrypoints":["main.dcdl"], "changes":[{"kind":"delete", "path":"main.dcdl", "expected_digest":"d"}]}}), true).await.map(|_| ()),
            _ => unreachable!(),
        };
        assert!(
            matches!(
                result.map_err(failure::ConfigFailure::into_source),
                Err(WipOperationError::Protocol(wip_protocol::ProtocolError {
                    code: ProtocolErrorCode::PermissionDenied,
                    ..
                }))
            ),
            "{operation}"
        );
        let state = client.state.lock().unwrap();
        assert!(state.requests.is_empty());
        assert!(state.active.is_none());
        assert_eq!(state.applied_commits, 0);
        assert_eq!(state.authorizations.len(), 1);
        assert_eq!(
            state.authorizations[0].operation,
            format!(
                "workspace_config.{}",
                if operation == "current" {
                    "observe"
                } else {
                    operation
                }
            )
        );
        assert_eq!(
            state.authorizations[0].resource,
            server_api::authorization::PermissionResource::WorkspaceConfig {
                workspace_id: "workspace-1".into(),
                path: match operation {
                    "observe" => "profiles",
                    "read" => "main.dcdl",
                    _ => "",
                }
                .into(),
                recursive: operation == "observe"
            }
        );
    }
}

#[tokio::test]
async fn config_wip_read_and_attach_replay_recheck_current_operation_authority() {
    let client = Router::new();
    let (feature, runtime) = runtime(client.clone());
    feature
        .attach("initial", Some(ConfigAccess::ReadOnly))
        .await
        .unwrap();
    observe_interface(&runtime, "/workspace-config/main.dcdl", true).await;
    call(&runtime, "/workspace-config/main.dcdl", "read", json!({}))
        .await
        .unwrap();
    let requests = {
        let mut state = client.state.lock().unwrap();
        assert!(
            state
                .authorizations
                .iter()
                .any(|a| a.operation == "workspace_config.read")
        );
        state.operation_denied = true;
        state.requests.len()
    };
    assert!(
        call(&runtime, "/workspace-config/main.dcdl", "read", json!({}))
            .await
            .is_err()
    );
    let error = feature
        .attach("initial", Some(ConfigAccess::ReadOnly))
        .await
        .unwrap_err();
    let ConfigAttachError::Backend(source) = error else {
        panic!("denial lost typed cause")
    };
    assert_eq!(
        source.details().reason,
        failure::ConfigFailureReason::AuthorizationDenied
    );
    assert!(
        matches!(source.source_error(), WipOperationError::Protocol(error) if error.code == ProtocolErrorCode::PermissionDenied)
    );
    let state = client.state.lock().unwrap();
    assert_eq!(state.requests.len(), requests);
    assert_eq!(state.applied_commits, 0);
}

#[tokio::test]
async fn config_rename_checks_both_paths_before_commit() {
    let client = Router::new();
    client.state.lock().unwrap().denied_path = Some("destination.dcdl".into());
    let backend = backend::WorkspaceConfigBackend::new(client.clone());
    let result = backend.post::<Json, _>("/commit", &json!({"connection_id":"c", "validator":"v", "request":{"base_digest":"d", "entrypoints":["main.dcdl"], "changes":[{"kind":"rename", "from":"main.dcdl", "to":"destination.dcdl", "expected_digest":"d"}]}}), true).await;
    assert!(matches!(
        result.map_err(failure::ConfigFailure::into_source),
        Err(WipOperationError::Protocol(wip_protocol::ProtocolError {
            code: ProtocolErrorCode::PermissionDenied,
            ..
        }))
    ));
    let state = client.state.lock().unwrap();
    assert!(state.requests.is_empty());
    assert_eq!(state.applied_commits, 0);
    assert_eq!(
        state
            .authorizations
            .iter()
            .map(|a| match &a.resource {
                server_api::authorization::PermissionResource::WorkspaceConfig { path, .. } =>
                    path.as_str(),
                _ => panic!("wrong resource"),
            })
            .collect::<Vec<_>>(),
        ["", "main.dcdl", "destination.dcdl"]
    );
}

#[path = "attach_failure_tests.rs"]
mod attach_failure_tests;

fn entrance(client: Arc<Router>, full: bool) -> WipRuntime {
    let feature = WorkspaceConfigFeature::configured(client, true, true).unwrap();
    let mut mounts = WipMountRegistry::new();
    if full {
        wip::mount_workspace_config_wip(&mut mounts, &feature).unwrap();
    } else {
        wip::mount_workspace_config_attach_wip(&mut mounts, &feature).unwrap();
    }
    WipRuntime::from_mounts(mounts, "worker-1@workspace-1".into()).unwrap()
}

#[tokio::test]
async fn discovery_current_loss_is_not_an_empty_worldspace() {
    for full in [true, false] {
        for nth in 1..=2 {
            let client = Router::new();
            let runtime = entrance(client.clone(), full);
            client.state.lock().unwrap().fail_current = Some(nth);
            let capture = Capture::default();
            let error = runtime
                .tree("/".into(), 1, true)
                .with_subscriber(capture.dispatch())
                .await
                .unwrap_err()
                .to_string();
            assert!(
                error.contains("Internal") && error.contains("discovery"),
                "{error}"
            );
            assert!(!error.contains("workspace-config"));
            assert_diagnostic(&error, &capture, "UnrecognizedResponse");
        }
    }
}

fn assert_diagnostic(summary: &str, capture: &Capture, reason: &str) -> uuid::Uuid {
    let reference = summary
        .split_once("diagnostic=")
        .unwrap()
        .1
        .split_once(']')
        .unwrap()
        .0;
    let id = uuid::Uuid::parse_str(reference).unwrap();
    let events = capture.text();
    assert!(
        events
            .lines()
            .any(|event| event.contains(&format!("correlation={id};"))
                && event.contains(&format!("reason={reason};"))),
        "{events}"
    );
    for secret in [
        "model =",
        "secret-token",
        "/private/host",
        "unsafe provider",
        "workspace-1",
    ] {
        assert!(!events.contains(secret) && !summary.contains(secret));
    }
    id
}

async fn invoke_attach(
    runtime: &WipRuntime,
    attached: bool,
) -> Result<agen::tool::ToolOutput, agen::tool::ToolError> {
    runtime
        .call(
            CONTENT_ROOT.into(),
            interface(CONTENT_ROOT, attached),
            "attach".into(),
            json!({}),
            ToolExecutionContext::direct(),
        )
        .await
}

#[tokio::test]
async fn current_loss_at_projection_or_either_validation_rejects_before_attach_with_distinct_references()
 {
    let mut references = BTreeSet::new();
    for full in [true, false] {
        for nth in 1..=3 {
            let client = Router::new();
            let runtime = entrance(client.clone(), full);
            observe_interface(&runtime, CONTENT_ROOT, false).await;
            {
                let mut state = client.state.lock().unwrap();
                state.requests.clear();
                state.fail_current = Some(nth);
            }
            let capture = Capture::default();
            let error = invoke_attach(&runtime, false)
                .with_subscriber(capture.dispatch())
                .await
                .unwrap_err();
            let public = error.to_string();
            let history = crate::test_support::reopen_result(agen::tool::ToolResult::from_error(
                "config-attach",
                error,
            ));
            let agen::Item::ToolResult {
                summary,
                content,
                is_error: true,
                ..
            } = history
            else {
                panic!("missing call failure")
            };
            assert_eq!(summary, public);
            let id = assert_diagnostic(&summary, &capture, "UnrecognizedResponse");
            assert!(references.insert(id));
            if nth == 1 {
                assert!(
                    summary.contains("Internal") && summary.contains("pre-call projection"),
                    "{summary}"
                );
                assert!(content.is_none() && !summary.contains("workspace-config"));
            } else {
                assert!(
                    summary.contains("validation; attach not dispatched"),
                    "{summary}"
                );
                let report: Json = serde_json::from_str(&content.unwrap()).unwrap();
                assert_eq!(report["result"]["kind"], "protocol_failure");
            }
            assert_eq!(
                runtime.audit().last().unwrap().outcome,
                crate::wip::WipAuditOutcome::Rejected
            );
            let state = client.state.lock().unwrap();
            assert!(state.active.is_none());
            assert_eq!(state.requests.len(), nth);
            assert!(
                state
                    .requests
                    .iter()
                    .all(|r| r.method == WorkspaceRequestMethod::Get)
            );
        }
    }
}

#[tokio::test]
async fn cached_entrance_hides_revocation_and_reports_authority_outage_without_provider_access() {
    for full in [true, false] {
        for status in [403, 503] {
            let client = Router::new();
            let runtime = entrance(client.clone(), full);
            observe_interface(&runtime, CONTENT_ROOT, false).await;
            {
                let mut state = client.state.lock().unwrap();
                state.requests.clear();
                state.authorization_status = Some(status);
            }
            let capture = Capture::default();
            let error = invoke_attach(&runtime, false)
                .with_subscriber(capture.dispatch())
                .await
                .unwrap_err()
                .to_string();
            assert!(!error.contains("workspace-config"));
            if status == 403 {
                assert!(error.contains("NotFound") && !error.contains("diagnostic="));
            } else {
                assert!(error.contains("pre-call projection"));
                assert_diagnostic(&error, &capture, "AuthorizationFailed");
            }
            assert!(client.state.lock().unwrap().requests.is_empty());
        }
    }
}

#[tokio::test]
async fn stale_config_root_rejects_attach_before_another_post() {
    let client = Router::new();
    let runtime = entrance(client.clone(), true);
    observe_interface(&runtime, CONTENT_ROOT, false).await;
    let result = invoke_attach(&runtime, false).await.unwrap();
    let value: Json = serde_json::from_str(&result.content.unwrap()).unwrap();
    let current = backend::WorkspaceConfigBackend::new(client.clone())
        .current_async()
        .await
        .unwrap()
        .unwrap();
    assert_eq!(value["connection_id"], current.connection_id);
    assert_eq!(value["alias"], current.alias);
    observe_interface(&runtime, CONTENT_ROOT, true).await;
    client
        .state
        .lock()
        .unwrap()
        .entries
        .get_mut("main.dcdl")
        .unwrap()
        .1 = "changed".into();
    let error = invoke_attach(&runtime, true).await.unwrap_err().to_string();
    assert!(error.contains("ValidatorMismatch"), "{error}");
    assert_eq!(attach_failure_tests::attach_posts(&client), 1);
}

#[tokio::test]
async fn malformed_current_identity_is_inconclusive_during_discovery_and_cached_call() {
    for full in [true, false] {
        let client = Router::new();
        let runtime = entrance(client.clone(), full);
        observe_interface(&runtime, CONTENT_ROOT, false).await;
        // Inject a malformed HTTP 200 snapshot without attaching or changing grants.
        client.state.lock().unwrap().active = Some(WorkspaceConfigAttachment {
            workspace_id: client.workspace.into(),
            alias: ATTACHMENT_ALIAS.into(),
            content_path: CONTENT_ROOT.into(),
            connection_id: String::new(),
            working_directory_id: "secret-token".into(),
            name: "secret-token".into(),
            purpose: "secret-token".into(),
            access: WorkspaceConfigAccess::ReadOnly,
            already_attached: true,
        });
        let discovery = Capture::default();
        let error = runtime
            .tree("/".into(), 1, true)
            .with_subscriber(discovery.dispatch())
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("discovery") && !error.contains("workspace-config"));
        let first = assert_diagnostic(&error, &discovery, "Identity");

        let call = Capture::default();
        let error = invoke_attach(&runtime, false)
            .with_subscriber(call.dispatch())
            .await
            .unwrap_err();
        let public = error.to_string();
        let history = crate::test_support::reopen_result(agen::tool::ToolResult::from_error(
            "config-attach",
            error,
        ));
        let agen::Item::ToolResult {
            summary,
            content: None,
            is_error: true,
            ..
        } = history
        else {
            panic!("expected opaque projection failure")
        };
        assert_eq!(summary, public);
        assert!(summary.contains("pre-call projection") && !summary.contains("workspace-config"));
        assert_ne!(first, assert_diagnostic(&summary, &call, "Identity"));
        assert_eq!(
            runtime.audit().last().unwrap().outcome,
            crate::wip::WipAuditOutcome::Rejected
        );
        assert!(
            client
                .state
                .lock()
                .unwrap()
                .requests
                .iter()
                .all(|r| r.method == WorkspaceRequestMethod::Get)
        );
    }
}

#[tokio::test]
async fn current_denial_body_in_service_outage_does_not_hide_the_failure() {
    let client = Router::new();
    let runtime = entrance(client.clone(), true);
    observe_interface(&runtime, CONTENT_ROOT, false).await;
    client.state.lock().unwrap().contradictory_current = true;
    let capture = Capture::default();
    let error = invoke_attach(&runtime, false)
        .with_subscriber(capture.dispatch())
        .await
        .unwrap_err()
        .to_string();
    assert!(error.contains("pre-call projection"));
    assert_diagnostic(&error, &capture, "UnrecognizedResponse");
    assert_eq!(attach_failure_tests::attach_posts(&client), 0);
}

#[tokio::test]
async fn connected_projection_requires_explicit_selected_node_not_just_valid_metadata() {
    for fault in ["empty", "invalid-root", "no-parent"] {
        let client = Router::new();
        let runtime = entrance(client.clone(), true);
        observe_interface(&runtime, CONTENT_ROOT, false).await;
        invoke_attach(&runtime, false).await.unwrap();
        // Explicit Missing on a writable connection remains a create target.
        observe_interface(&runtime, "/workspace-config/absent.dcdl", true).await;
        observe_interface(&runtime, CONTENT_ROOT, true).await;
        client.state.lock().unwrap().malformed_observe_reply = Some(fault);
        let capture = Capture::default();
        let path = if fault == "no-parent" {
            CONTENT_ROOT
        } else {
            "/"
        };
        let error = runtime
            .tree(path.into(), 1, true)
            .with_subscriber(capture.dispatch())
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("discovery") && !error.contains("workspace-config"));
        let reference = assert_diagnostic(&error, &capture, "InvalidMetadata");
        if fault != "no-parent" {
            let call = Capture::default();
            let error = invoke_attach(&runtime, true)
                .with_subscriber(call.dispatch())
                .await
                .unwrap_err();
            let public = error.to_string();
            let history = crate::test_support::reopen_result(agen::tool::ToolResult::from_error(
                "config-attach",
                error,
            ));
            let agen::Item::ToolResult {
                summary,
                content: None,
                is_error: true,
                ..
            } = history
            else {
                panic!("expected opaque projection failure")
            };
            assert_eq!(summary, public);
            assert!(
                summary.contains("pre-call projection") && !summary.contains("workspace-config")
            );
            assert_ne!(
                reference,
                assert_diagnostic(&summary, &call, "InvalidMetadata")
            );
            assert_eq!(
                runtime.audit().last().unwrap().outcome,
                crate::wip::WipAuditOutcome::Rejected
            );
        }
        assert_eq!(attach_failure_tests::attach_posts(&client), 1);
    }
}
