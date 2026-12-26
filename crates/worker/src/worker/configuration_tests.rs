use super::*;
use crate::worker::*;
use protocol::{ConfigApplyAt, ConfigDescriptor, ConfigErrorCode, ConfigResponse, Event, Method};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};

#[derive(Clone)]
struct EmptyClient;
#[async_trait::async_trait]
impl LlmClient for EmptyClient {
    fn clone_boxed(&self) -> Box<dyn LlmClient> {
        Box::new(self.clone())
    }
    fn validate_request_for_client_change(
        &self,
        _: &agen::llm_client::Request,
    ) -> Result<(), String> {
        Ok(())
    }
    async fn stream(
        &self,
        _: agen::llm_client::Request,
    ) -> Result<agen::llm_client::client::ResponseStream, agen::llm_client::ClientError> {
        Ok(Box::pin(futures::stream::empty()))
    }
}
#[derive(Clone)]
struct GateClient {
    calls: Arc<AtomicU64>,
    gate: Arc<tokio::sync::Notify>,
}
#[async_trait::async_trait]
impl LlmClient for GateClient {
    fn clone_boxed(&self) -> Box<dyn LlmClient> {
        Box::new(self.clone())
    }
    async fn stream(
        &self,
        _: agen::llm_client::Request,
    ) -> Result<agen::llm_client::client::ResponseStream, agen::llm_client::ClientError> {
        use agen::llm_client::{Event, ResponseStatus, StatusEvent};
        self.calls.fetch_add(1, AtomicOrdering::SeqCst);
        self.gate.notified().await;
        Ok(Box::pin(futures::stream::iter([
            Ok(Event::text_block_start(0)),
            Ok(Event::text_delta(0, "done")),
            Ok(Event::text_block_stop(0, None)),
            Ok(Event::Status(StatusEvent {
                status: ResponseStatus::Completed,
            })),
        ])))
    }
}
fn manifest() -> WorkerManifest {
    WorkerManifest::from_toml("[worker]\nname='config-fixture'\n[model]\nscheme='openai_chat'\nmodel_id='initial'\nauth={kind='none'}\ncontext_window=20000\n[engine]\ninstruction=''\n[scope]\n").unwrap()
}
async fn make_worker<St: Store + Clone + 'static>(store: St) -> Worker<Box<dyn LlmClient>, St> {
    let engine = Engine::<Box<dyn LlmClient>, Mutable, SessionHistoryMetadata>::new_annotated(
        Box::new(EmptyClient),
    );
    let mut worker = Worker::new(
        manifest(),
        engine,
        store,
        WorkerWorkspaceContext::no_workspace(),
        WorkerFilesystemAuthority::None,
        Scope::empty(),
    )
    .await
    .unwrap();
    worker.engine_mut().set_system_prompt("fixture instruction");
    worker.engine_mut().set_system_prompt("fixture instruction");
    worker.materialize_durable_session_head().await.unwrap();
    worker
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Threshold {
    count: u64,
    enabled: bool,
}
struct FeatureOwner {
    actual: Arc<AtomicU64>,
    boundary: ConfigApplyAt,
    writable: bool,
}
impl<St: Store + Clone + 'static> TypedConfigOwner<Box<dyn LlmClient>, St> for FeatureOwner {
    type Value = Threshold;
    fn descriptor(&self) -> ConfigDescriptor {
        ConfigDescriptor {
            key: "feature.fixture.threshold".into(),
            owner: "fixture".into(),
            value_schema: json!({"type":"object","required":["count","enabled"]}),
            writable: self.writable,
            apply_at: self.boundary,
            choices: vec![],
            metadata: None,
        }
    }
    fn initial_value(&self) -> Threshold {
        Threshold {
            count: self.actual.load(AtomicOrdering::SeqCst),
            enabled: true,
        }
    }
    fn validate(&self, value: &Threshold) -> Result<(), String> {
        if value.count <= 10 {
            Ok(())
        } else {
            Err("count exceeds limit".into())
        }
    }
    fn prepare(
        &self,
        _: &Worker<Box<dyn LlmClient>, St>,
        value: Threshold,
    ) -> Result<PreparedConfig<Box<dyn LlmClient>, St>, String> {
        if value.count == 9 {
            return Err("fixture preparation rejected".into());
        }
        let actual = self.actual.clone();
        Ok(PreparedConfig {
            recovery: json!(value),
            apply: Box::new(move |_| {
                actual.store(value.count, AtomicOrdering::SeqCst);
            }),
        })
    }
    fn prepare_immediate(&self, value: Threshold) -> Result<PreparedImmediateConfig, String> {
        let actual = self.actual.clone();
        Ok(PreparedImmediateConfig {
            recovery: json!(value),
            apply: Box::new(move || {
                actual.store(value.count, AtomicOrdering::SeqCst);
            }),
        })
    }
}
fn set(id: &str, state_sequence: u64, value: serde_json::Value) -> Method {
    Method::ConfigSet {
        request_id: id.into(),
        key: "feature.fixture.threshold".into(),
        value,
        expected_state_sequence: state_sequence,
    }
}
fn response<St: Store + Clone + 'static>(
    worker: &Worker<Box<dyn LlmClient>, St>,
    method: Method,
) -> ConfigResponse {
    match worker.config_handle().handle(&method).unwrap() {
        Event::ConfigResult { result, .. } => result,
        _ => unreachable!(),
    }
}
fn state<St: Store + Clone + 'static>(
    worker: &Worker<Box<dyn LlmClient>, St>,
) -> protocol::ConfigState {
    match response(
        worker,
        Method::ConfigGet {
            request_id: "read".into(),
            key: "feature.fixture.threshold".into(),
        },
    ) {
        ConfigResponse::Value { state } => state,
        other => panic!("{other:?}"),
    }
}

// The fixture is a real typed Feature owner, not a model-key branch. Disk
// checkpoint/reopen and the owner's actual runtime value are both observed.
#[tokio::test]
async fn feature_owner_common_admission_conflicts_prepare_and_reopen() {
    let root = tempfile::tempdir().unwrap();
    let store = session_store::FsStore::new(root.path()).unwrap();
    let mut worker = make_worker(store.clone()).await;
    let actual = Arc::new(AtomicU64::new(1));
    worker
        .register_config_owner(FeatureOwner {
            actual: actual.clone(),
            boundary: ConfigApplyAt::RunBoundary,
            writable: true,
        })
        .unwrap();
    assert!(
        matches!(response(&worker,Method::ConfigList {request_id:"list".into()}),ConfigResponse::Listed {settings} if settings[0].owner=="fixture")
    );
    assert!(matches!(
        response(
            &worker,
            set("bad-type", 0, json!({"count":"two","enabled":true}))
        ),
        ConfigResponse::Rejected {
            code: ConfigErrorCode::InvalidValue,
            ..
        }
    ));
    assert!(matches!(
        response(
            &worker,
            set("bad-range", 0, json!({"count":11,"enabled":true}))
        ),
        ConfigResponse::Rejected {
            code: ConfigErrorCode::InvalidValue,
            ..
        }
    ));
    let accepted = response(&worker, set("select", 0, json!({"count":2,"enabled":true})));
    assert!(
        matches!(&accepted,ConfigResponse::Value {state} if state.effective["count"]==1 && state.pending.as_ref().unwrap()["count"]==2)
    );
    assert_eq!(actual.load(AtomicOrdering::SeqCst), 1);
    assert_eq!(
        response(&worker, set("select", 0, json!({"count":2,"enabled":true}))),
        accepted
    );
    assert!(matches!(
        response(&worker, set("select", 0, json!({"count":3,"enabled":true}))),
        ConfigResponse::Rejected {
            code: ConfigErrorCode::RequestConflict,
            ..
        }
    ));
    assert!(matches!(
        response(&worker, set("stale", 0, json!({"count":3,"enabled":true}))),
        ConfigResponse::Rejected {
            code: ConfigErrorCode::Conflict,
            ..
        }
    ));
    worker.apply_pending_configuration().unwrap();
    assert_eq!(actual.load(AtomicOrdering::SeqCst), 2);
    assert_eq!(state(&worker).state_sequence, 2);
    let entries = store
        .read_all(worker.session_id(), worker.segment_id())
        .unwrap();
    let applied=entries.iter().find(|entry| matches!(entry,LogEntry::Extension {domain,..} if domain==crate::configuration::APPLIED_DOMAIN)).unwrap().clone();
    let snapshot = session_store::public_snapshot::project_current_session_snapshot(&entries);
    let live = session_store::public_snapshot::project_current_session_snapshot(&[applied]);
    assert_eq!(snapshot.entries.last(), live.entries.last());
    let restored = crate::configuration::SharedConfiguration::restore(&entries).unwrap();
    assert_eq!(
        restored.journal.lock().unwrap().states["feature.fixture.threshold"],
        state(&worker)
    );
    let mut reopened =
        make_worker(session_store::FsStore::new(root.path().join("reopen")).unwrap()).await;
    reopened.configuration = restored;
    let reopened_actual = Arc::new(AtomicU64::new(0));
    reopened
        .register_config_owner(FeatureOwner {
            actual: reopened_actual.clone(),
            boundary: ConfigApplyAt::RunBoundary,
            writable: true,
        })
        .unwrap();
    assert_eq!(reopened_actual.load(AtomicOrdering::SeqCst), 2);
    assert_eq!(
        response(
            &reopened,
            set("select", 0, json!({"count":2,"enabled":true}))
        ),
        accepted
    );
    assert!(matches!(
        response(
            &reopened,
            set("select", 2, json!({"count":2,"enabled":true}))
        ),
        ConfigResponse::Rejected {
            code: ConfigErrorCode::RequestConflict,
            ..
        }
    ));
    assert_eq!(
        state(&reopened).effective,
        json!({"count":2,"enabled":true})
    );
}

#[tokio::test]
async fn owner_immediate_readonly_unknown_cancel_and_preparation_failure() {
    let root = tempfile::tempdir().unwrap();
    let store = session_store::FsStore::new(root.path()).unwrap();
    let mut worker = make_worker(store.clone()).await;
    let actual = Arc::new(AtomicU64::new(1));
    worker
        .register_config_owner(FeatureOwner {
            actual: actual.clone(),
            boundary: ConfigApplyAt::Immediate,
            writable: true,
        })
        .unwrap();
    assert!(
        matches!(response(&worker,set("immediate",0,json!({"count":2,"enabled":false}))),ConfigResponse::Value {state} if state.pending.is_none() && state.effective["count"]==2)
    );
    assert_eq!(actual.load(AtomicOrdering::SeqCst), 2);
    assert!(
        worker
            .register_config_owner(FeatureOwner {
                actual: actual.clone(),
                boundary: ConfigApplyAt::RunBoundary,
                writable: true
            })
            .is_err()
    );
    assert!(matches!(
        response(
            &worker,
            Method::ConfigGet {
                request_id: "unknown".into(),
                key: "core.permissions".into()
            }
        ),
        ConfigResponse::Rejected {
            code: ConfigErrorCode::UnknownKey,
            ..
        }
    ));
    let mut second =
        make_worker(session_store::FsStore::new(root.path().join("other")).unwrap()).await;
    second
        .register_config_owner(FeatureOwner {
            actual: actual.clone(),
            boundary: ConfigApplyAt::RunBoundary,
            writable: false,
        })
        .unwrap();
    assert!(matches!(
        response(
            &second,
            set("readonly", 0, json!({"count":4,"enabled":true}))
        ),
        ConfigResponse::Rejected {
            code: ConfigErrorCode::ReadOnly,
            ..
        }
    ));
    {
        let mut definitions = second.configuration.definitions.lock().unwrap();
        let definition = definitions.get_mut("feature.fixture.threshold").unwrap();
        let factory = definition.descriptor.clone();
        definition.descriptor = Arc::new(move || {
            let mut descriptor = factory();
            descriptor.writable = true;
            descriptor
        });
    }
    response(
        &second,
        set("prepare-fail", 0, json!({"count":9,"enabled":true})),
    );
    assert!(second.apply_pending_configuration().is_err());
    assert!(state(&second).failure.is_some());
    assert_eq!(state(&second).effective["count"], 2);
    response(&second, set("cancel", 1, json!({"count":2,"enabled":true})));
    assert!(state(&second).pending.is_none());
    assert!(state(&second).failure.is_none());
}

#[tokio::test]
async fn model_list_refresh_replies_listed_and_protects_current_selection() {
    let root = tempfile::tempdir().unwrap();
    let store = session_store::FsStore::new(root.path()).unwrap();
    let mut worker = make_worker(store.clone()).await;
    worker
        .register_config_owner(MainModelOwner::new(
            "initial".into(),
            worker.manifest.model.clone(),
            BTreeMap::new(),
        ))
        .unwrap();

    // Replace the refresh trigger with a recorder: the handler wiring is
    // observed without any network activity or catalog-file access.
    let protected_seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    {
        let seen = protected_seen.clone();
        let mut definitions = worker.configuration.definitions.lock().unwrap();
        definitions.get_mut("core.model").unwrap().refresh =
            Some(Arc::new(move |protected: Vec<String>| {
                seen.lock().unwrap().extend(protected);
            }));
    }

    let result = response(
        &worker,
        Method::ModelListRefresh {
            request_id: "refresh-1".into(),
        },
    );
    match &result {
        ConfigResponse::Listed { settings } => {
            let descriptor = settings.iter().find(|s| s.key == "core.model").unwrap();
            assert!(
                descriptor
                    .choices
                    .iter()
                    .any(|choice| choice.value == json!("initial"))
            );
        }
        other => panic!("expected Listed snapshot, got {other:?}"),
    }
    // The effective (initial) selection is protected from removal, and the
    // refresh did not change the persisted selection state.
    assert_eq!(*protected_seen.lock().unwrap(), vec!["initial".to_string()]);
    let state = match response(
        &worker,
        Method::ConfigGet {
            request_id: "read".into(),
            key: "core.model".into(),
        },
    ) {
        ConfigResponse::Value { state } => state,
        other => panic!("expected core.model state, got {other:?}"),
    };
    assert_eq!(state.effective, json!({"ref":"initial","reasoning":null}));
    assert!(state.pending.is_none());
}

#[derive(Clone)]
struct OnRequestClient {
    calls: Arc<AtomicU64>,
    hook: Arc<std::sync::OnceLock<Box<dyn Fn() + Send + Sync>>>,
}
#[async_trait::async_trait]
impl LlmClient for OnRequestClient {
    fn clone_boxed(&self) -> Box<dyn LlmClient> {
        Box::new(self.clone())
    }
    async fn stream(
        &self,
        _: agen::llm_client::Request,
    ) -> Result<agen::llm_client::client::ResponseStream, agen::llm_client::ClientError> {
        self.calls.fetch_add(1, AtomicOrdering::SeqCst);
        (self.hook.get().unwrap())();
        Ok(Box::pin(futures::stream::empty()))
    }
}

// Common ConfigSet admission during the old client's actual request, automatic
// Notify execution, explicit new Run, HTTP wire generation, and full Worker
// restore all share the production owner/commit path. Only endpoints are fake.
#[tokio::test]
async fn main_model_switch_waits_for_explicit_run_and_commits_before_http_and_restore() {
    use axum::{Json, Router, extract::State, routing::post};
    let root = tempfile::tempdir().unwrap();
    let store = session_store::CombinedStore::new(
        session_store::FsStore::new(root.path().join("sessions")).unwrap(),
        session_store::FsWorkerStore::new(root.path().join("workers")).unwrap(),
    );
    let calls = Arc::new(AtomicU64::new(0));
    let hook = Arc::new(std::sync::OnceLock::new());
    let engine = Engine::<Box<dyn LlmClient>, Mutable, SessionHistoryMetadata>::new_annotated(
        Box::new(OnRequestClient {
            calls: calls.clone(),
            hook: hook.clone(),
        }),
    );
    let mut worker = Worker::new(
        manifest(),
        engine,
        store.clone(),
        WorkerWorkspaceContext::no_workspace(),
        WorkerFilesystemAuthority::None,
        Scope::empty(),
    )
    .await
    .unwrap();
    worker.engine_mut().set_system_prompt("fixture instruction");
    worker.materialize_durable_session_head().await.unwrap();
    let session = worker.session_id();
    let segment = worker.segment_id();
    let requests = Arc::new(AtomicU64::new(0));
    let server_state = (store.clone(), session, segment, requests.clone());
    let app=Router::new().route("/v1/chat/completions",post(|State((store,session,segment,calls)):State<(session_store::CombinedStore<session_store::FsStore,session_store::FsWorkerStore>,SessionId,SegmentId,Arc<AtomicU64>)>,Json(body):Json<serde_json::Value>|async move {
        let entries=store.read_all(session,segment).unwrap();
        assert!(entries.iter().any(|entry|matches!(entry,LogEntry::Extension {domain,payload,..} if domain==crate::configuration::APPLIED_DOMAIN && payload["key"]=="core.model" && payload["value"]==json!({"ref":"fixture/new","reasoning":"high"}))));
        assert_eq!(body["model"],"fixture-new");
        assert_eq!(body["reasoning_effort"],"high");
        calls.fetch_add(1,AtomicOrdering::SeqCst);
        ([ ("content-type","text/event-stream") ],concat!(
            "data: {\"id\":\"response-1\",\"object\":\"chat.completion.chunk\",\"created\":0,\"model\":\"fixture-new\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"done\"}}]}\n\n",
            "data: {\"id\":\"response-1\",\"object\":\"chat.completion.chunk\",\"created\":0,\"model\":\"fixture-new\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
            "data: [DONE]\n\n"))
    })).with_state(server_state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let new_model = manifest::ModelManifest {
        scheme: Some(manifest::SchemeKind::OpenaiChat),
        model_id: Some("fixture-new".into()),
        capability: Some(manifest::ModelCapability {
            reasoning: Some(agen::llm_client::capability::ReasoningSupport::Effort),
            ..manifest::ModelCapability::minimal()
        }),
        base_url: Some(format!("http://{address}")),
        auth: Some(manifest::AuthRef::None),
        context_window: Some(20000),
        ..Default::default()
    };
    worker
        .register_config_owner(MainModelOwner::new(
            "initial".into(),
            worker.manifest.model.clone(),
            BTreeMap::from([("fixture/new".into(), new_model)]),
        ))
        .unwrap();
    let config = worker.config_handle();
    hook.set(Box::new(move ||{
        let event=config.handle(&Method::ConfigSet {request_id:"while-running".into(),key:"core.model".into(),expected_state_sequence:0,value:json!({"ref":"fixture/new","reasoning":"high"})}).unwrap();
        assert!(matches!(event,Event::ConfigResult {result:ConfigResponse::Value {state},..} if state.effective==json!({"ref":"initial","reasoning":null}) && state.pending==Some(json!({"ref":"fixture/new","reasoning":"high"}))));
    }) as Box<dyn Fn()+Send+Sync>).ok().unwrap();
    worker.run_text("first old-client run").await.unwrap();
    assert_eq!(requests.load(AtomicOrdering::SeqCst), 0);
    worker
        .run_for_notification(protocol::InvokeKind::Notify)
        .await
        .unwrap();
    assert_eq!(calls.load(AtomicOrdering::SeqCst), 2);
    assert_eq!(requests.load(AtomicOrdering::SeqCst), 0);
    assert_eq!(worker.manifest.model.model_id.as_deref(), Some("initial"));
    worker.run_text("explicit new run").await.unwrap();
    assert_eq!(requests.load(AtomicOrdering::SeqCst), 1);
    assert_eq!(calls.load(AtomicOrdering::SeqCst), 2);
    assert_eq!(
        worker.manifest.model.model_id.as_deref(),
        Some("fixture-new")
    );
    assert_eq!(worker.manifest.model.context_window, Some(20000));
    let original = manifest();
    drop(worker);
    let mut restored = Worker::<Box<dyn LlmClient>, _>::restore_from_manifest_with_context(
        session,
        segment,
        original,
        store.clone(),
        crate::PromptCatalogSource::builtins_only(),
        WorkerWorkspaceContext::no_workspace(),
        WorkerFilesystemAuthority::None,
    )
    .await
    .unwrap();
    assert_eq!(
        restored.manifest.model.model_id.as_deref(),
        Some("fixture-new")
    );
    assert_eq!(
        restored.configuration.journal.lock().unwrap().states["core.model"].effective,
        json!({"ref":"fixture/new","reasoning":"high"})
    );
    assert_eq!(
        crate::controller::build_greeting(&restored).reasoning,
        Some(protocol::ReasoningConfig::Effort {
            effort: "high".into()
        })
    );
    restored.run_text("restored pinned client").await.unwrap();
    assert_eq!(requests.load(AtomicOrdering::SeqCst), 2);
    let entries = store.read_all(session, segment).unwrap();
    assert_eq!(entries.iter().filter(|entry|matches!(entry,LogEntry::Extension {domain,..} if domain==crate::configuration::APPLIED_DOMAIN)).count(),1);
    server.abort();
}

#[derive(Clone)]
struct FaultStore {
    inner: session_store::FsStore,
    fail: Arc<AtomicU64>,
}
impl Store for FaultStore {
    fn append(
        &self,
        s: SessionId,
        g: SegmentId,
        e: &LogEntry,
    ) -> Result<(), session_store::StoreError> {
        let mode = if matches!(e,LogEntry::Extension {domain,..} if domain==crate::configuration::DOMAIN || domain==crate::configuration::APPLIED_DOMAIN)
        {
            self.fail.swap(0, AtomicOrdering::SeqCst)
        } else {
            0
        };
        if mode == 1 {
            return Err(std::io::Error::other("fixture before commit").into());
        }
        self.inner.append(s, g, e)?;
        if mode == 2 {
            return Err(std::io::Error::other("fixture after commit").into());
        }
        Ok(())
    }
    fn read_all(
        &self,
        s: SessionId,
        g: SegmentId,
    ) -> Result<Vec<LogEntry>, session_store::StoreError> {
        self.inner.read_all(s, g)
    }
    fn list_sessions(&self) -> Result<Vec<SessionId>, session_store::StoreError> {
        self.inner.list_sessions()
    }
    fn list_segments(&self, s: SessionId) -> Result<Vec<SegmentId>, session_store::StoreError> {
        self.inner.list_segments(s)
    }
    fn lookup_session_of(
        &self,
        g: SegmentId,
    ) -> Result<Option<SessionId>, session_store::StoreError> {
        self.inner.lookup_session_of(g)
    }
    fn create_segment(
        &self,
        s: SessionId,
        g: SegmentId,
        e: &[LogEntry],
    ) -> Result<(), session_store::StoreError> {
        self.inner.create_segment(s, g, e)
    }
    fn exists(&self, s: SessionId, g: SegmentId) -> Result<bool, session_store::StoreError> {
        self.inner.exists(s, g)
    }
    fn read_entry_count(
        &self,
        s: SessionId,
        g: SegmentId,
    ) -> Result<usize, session_store::StoreError> {
        self.inner.read_entry_count(s, g)
    }
    fn append_trace(
        &self,
        s: SessionId,
        g: SegmentId,
        e: &session_store::TraceEntry,
    ) -> Result<(), session_store::StoreError> {
        self.inner.append_trace(s, g, e)
    }
}

#[tokio::test]
async fn before_and_after_commit_errors_fence_effects_until_reopen() {
    for during_apply in [false, true] {
        for mode in [1, 2] {
            let root = tempfile::tempdir().unwrap();
            let store = FaultStore {
                inner: session_store::FsStore::new(root.path()).unwrap(),
                fail: Arc::new(AtomicU64::new(0)),
            };
            let mut worker = make_worker(store.clone()).await;
            let actual = Arc::new(AtomicU64::new(1));
            worker
                .register_config_owner(FeatureOwner {
                    actual: actual.clone(),
                    boundary: ConfigApplyAt::RunBoundary,
                    writable: true,
                })
                .unwrap();
            if during_apply {
                response(
                    &worker,
                    set("selection", 0, json!({"count":2,"enabled":true})),
                );
                store.fail.store(mode, AtomicOrdering::SeqCst);
                assert!(worker.apply_pending_configuration().is_err());
            } else {
                store.fail.store(mode, AtomicOrdering::SeqCst);
                assert!(matches!(
                    response(
                        &worker,
                        set("selection", 0, json!({"count":2,"enabled":true}))
                    ),
                    ConfigResponse::Rejected {
                        code: ConfigErrorCode::PersistenceFailed,
                        ..
                    }
                ));
            }
            assert_eq!(actual.load(AtomicOrdering::SeqCst), 1);
            assert!(worker.segment_state.ensure_append_allowed().is_err());
            assert!(matches!(
                response(
                    &worker,
                    set("different-request", 0, json!({"count":3,"enabled":true}))
                ),
                ConfigResponse::Rejected {
                    code: ConfigErrorCode::Unavailable,
                    ..
                }
            ));
            assert!(
                worker
                    .run_text("must not call a changed client")
                    .await
                    .is_err()
            );
            let entries = store
                .read_all(worker.session_id(), worker.segment_id())
                .unwrap();
            let restored = crate::configuration::SharedConfiguration::restore(&entries).unwrap();
            if during_apply || mode == 2 {
                let saved =
                    restored.journal.lock().unwrap().states["feature.fixture.threshold"].clone();
                assert_eq!(
                    saved.effective["count"],
                    if during_apply && mode == 2 { 2 } else { 1 }
                );
            }
            let mut reopened =
                make_worker(session_store::FsStore::new(root.path().join("reopen")).unwrap()).await;
            reopened.configuration = restored;
            let live = Arc::new(AtomicU64::new(1));
            reopened
                .register_config_owner(FeatureOwner {
                    actual: live.clone(),
                    boundary: ConfigApplyAt::RunBoundary,
                    writable: true,
                })
                .unwrap();
            if during_apply && mode == 2 {
                assert_eq!(live.load(AtomicOrdering::SeqCst), 2);
            }
            if during_apply || mode == 2 {
                reopened.apply_pending_configuration().unwrap();
                assert_eq!(live.load(AtomicOrdering::SeqCst), 2);
            }
        }
    }
}

#[tokio::test]
async fn config_set_requests_apply_until_application() {
    let root = tempfile::tempdir().unwrap();
    let mut worker = make_worker(session_store::FsStore::new(root.path()).unwrap()).await;
    let actual = Arc::new(AtomicU64::new(1));
    worker
        .register_config_owner(FeatureOwner {
            actual: actual.clone(),
            boundary: ConfigApplyAt::RunBoundary,
            writable: true,
        })
        .unwrap();
    assert!(!worker.take_configuration_apply_request());
    response(&worker, set("flag-1", 0, json!({"count":2,"enabled":true})));
    assert!(worker.take_configuration_apply_request());
    assert!(!worker.take_configuration_apply_request());
    worker.apply_pending_configuration().unwrap();
    assert_eq!(actual.load(AtomicOrdering::SeqCst), 2);
    assert!(!worker.take_configuration_apply_request());
    let sequence = state(&worker).state_sequence;
    response(
        &worker,
        set("flag-2", sequence, json!({"count":3,"enabled":true})),
    );
    assert!(worker.take_configuration_apply_request());
    worker.run_text("explicit run").await.unwrap();
    assert_eq!(actual.load(AtomicOrdering::SeqCst), 3);
    assert!(!worker.take_configuration_apply_request());
}

async fn wait_for_threshold(
    handle: &crate::WorkerHandle,
    events: &mut tokio::sync::broadcast::Receiver<Event>,
    request_prefix: &str,
    predicate: impl Fn(&protocol::ConfigState) -> bool,
) -> protocol::ConfigState {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    let mut attempt = 0_u64;
    loop {
        let request_id = format!("{request_prefix}-{attempt}");
        attempt += 1;
        handle
            .send(Method::ConfigGet {
                request_id: request_id.clone(),
                key: "feature.fixture.threshold".into(),
            })
            .await
            .unwrap();
        let current = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                match events.recv().await {
                    Ok(Event::ConfigResult {
                        request_id: id,
                        result,
                    }) if id == request_id => {
                        return match result {
                            ConfigResponse::Value { state } => state,
                            other => panic!("unexpected config response: {other:?}"),
                        };
                    }
                    Ok(_) => continue,
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(error) => panic!("event stream closed: {error}"),
                }
            }
        })
        .await
        .expect("config get response timed out");
        if predicate(&current) {
            return current;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for threshold state {current:?}"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

async fn wait_for_worker_state(
    events: &mut tokio::sync::broadcast::Receiver<Event>,
    expected: protocol::WorkerState,
) {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            match events.recv().await {
                Ok(Event::WorkerState { snapshot }) if snapshot.state == expected => break,
                Ok(_) => continue,
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                Err(error) => panic!("event stream closed: {error}"),
            }
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn controller_idle_config_applies_without_submit() {
    let root = tempfile::tempdir().unwrap();
    let store = session_store::CombinedStore::new(
        session_store::FsStore::new(root.path().join("sessions")).unwrap(),
        session_store::FsWorkerStore::new(root.path().join("workers")).unwrap(),
    );
    let mut worker = make_worker(store).await;
    let actual = Arc::new(AtomicU64::new(1));
    worker
        .register_config_owner(FeatureOwner {
            actual: actual.clone(),
            boundary: ConfigApplyAt::RunBoundary,
            writable: true,
        })
        .unwrap();
    let (handle, shutdown, task) = crate::WorkerController::spawn_owned(worker, root.path())
        .await
        .unwrap();
    let mut streams = crate::ipc::protocol_session::subscribe_worker_protocol_session(&handle);
    handle
        .send(set(
            "through-protocol",
            0,
            json!({"count":2,"enabled":true}),
        ))
        .await
        .unwrap();
    // The set acknowledgement still reports the pre-apply state, but the
    // idle loop applies the pending selection on its own.
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Event::ConfigResult { request_id, result } = streams.events.recv().await.unwrap() {
                if request_id == "through-protocol" {
                    assert!(matches!(result, ConfigResponse::Value { state } if state.pending.is_some() && state.effective["count"] == 1));
                    break;
                }
            }
        }
    })
    .await
    .unwrap();
    let applied = wait_for_threshold(&handle, &mut streams.events, "idle-read", |state| {
        state.pending.is_none() && state.effective["count"] == 2
    })
    .await;
    assert_eq!(applied.effective["count"], 2);
    assert_eq!(actual.load(AtomicOrdering::SeqCst), 2);
    assert_eq!(
        handle
            .committed_entries()
            .iter()
            .filter(|entry| matches!(entry, LogEntry::Extension { domain, .. } if domain == crate::configuration::APPLIED_DOMAIN))
            .count(),
        1
    );
    // A later submit still runs normally and does not re-apply.
    handle
        .send(Method::Submit {
            submission_request_id: "after-setting".into(),
            input: vec![protocol::Segment::text("execute")],
        })
        .await
        .unwrap();
    wait_for_worker_state(&mut streams.events, protocol::WorkerState::Idle).await;
    assert_eq!(
        handle
            .committed_entries()
            .iter()
            .filter(|entry| matches!(entry, LogEntry::Extension { domain, .. } if domain == crate::configuration::APPLIED_DOMAIN))
            .count(),
        1
    );
    handle
        .send(Method::Shutdown {
            command: protocol::WorkerCommandEnvelope::new(1),
        })
        .await
        .unwrap();
    let _ = tokio::time::timeout(Duration::from_secs(5), shutdown)
        .await
        .unwrap();
    task.await.unwrap();
}

#[tokio::test]
async fn controller_running_config_applies_after_run_without_new_input() {
    let root = tempfile::tempdir().unwrap();
    let store = session_store::CombinedStore::new(
        session_store::FsStore::new(root.path().join("sessions")).unwrap(),
        session_store::FsWorkerStore::new(root.path().join("workers")).unwrap(),
    );
    let calls = Arc::new(AtomicU64::new(0));
    let gate = Arc::new(tokio::sync::Notify::new());
    let engine = Engine::<Box<dyn LlmClient>, Mutable, SessionHistoryMetadata>::new_annotated(
        Box::new(GateClient {
            calls: calls.clone(),
            gate: gate.clone(),
        }),
    );
    let mut worker = Worker::new(
        manifest(),
        engine,
        store,
        WorkerWorkspaceContext::no_workspace(),
        WorkerFilesystemAuthority::None,
        Scope::empty(),
    )
    .await
    .unwrap();
    worker.engine_mut().set_system_prompt("fixture instruction");
    worker.materialize_durable_session_head().await.unwrap();
    let actual = Arc::new(AtomicU64::new(1));
    worker
        .register_config_owner(FeatureOwner {
            actual: actual.clone(),
            boundary: ConfigApplyAt::RunBoundary,
            writable: true,
        })
        .unwrap();
    let (handle, shutdown, task) = crate::WorkerController::spawn_owned(worker, root.path())
        .await
        .unwrap();
    let mut streams = crate::ipc::protocol_session::subscribe_worker_protocol_session(&handle);
    handle
        .send(Method::Submit {
            submission_request_id: "run-1".into(),
            input: vec![protocol::Segment::text("hold")],
        })
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        while calls.load(AtomicOrdering::SeqCst) == 0 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    handle
        .send(set("during-run", 0, json!({"count":2,"enabled":true})))
        .await
        .unwrap();
    // While the run is in flight the change stays pending and the old
    // effective value remains authoritative.
    let pending = wait_for_threshold(&handle, &mut streams.events, "running-read", |state| {
        state.pending.is_some()
    })
    .await;
    assert_eq!(pending.effective["count"], 1);
    assert_eq!(actual.load(AtomicOrdering::SeqCst), 1);
    gate.notify_one();
    // Once the run ends, the idle loop applies it without further input.
    let applied = wait_for_threshold(&handle, &mut streams.events, "applied-read", |state| {
        state.pending.is_none() && state.effective["count"] == 2
    })
    .await;
    assert_eq!(applied.effective["count"], 2);
    assert_eq!(actual.load(AtomicOrdering::SeqCst), 2);
    assert_eq!(
        handle
            .committed_entries()
            .iter()
            .filter(|entry| matches!(entry, LogEntry::Extension { domain, .. } if domain == crate::configuration::APPLIED_DOMAIN))
            .count(),
        1
    );
    handle
        .send(Method::Shutdown {
            command: protocol::WorkerCommandEnvelope::new(1),
        })
        .await
        .unwrap();
    let _ = tokio::time::timeout(Duration::from_secs(5), shutdown)
        .await
        .unwrap();
    task.await.unwrap();
}

#[tokio::test]
async fn controller_paused_config_applies_without_continue() {
    let root = tempfile::tempdir().unwrap();
    let store = session_store::CombinedStore::new(
        session_store::FsStore::new(root.path().join("sessions")).unwrap(),
        session_store::FsWorkerStore::new(root.path().join("workers")).unwrap(),
    );
    let tool_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let mut engine = Engine::<Box<dyn LlmClient>, Mutable, SessionHistoryMetadata>::new_annotated(
        Box::new(crate::worker::build_summary_prompt_tests::PauseResumeClient::new()),
    );
    engine.register_tool(
        crate::worker::build_summary_prompt_tests::counting_pending_tool(tool_calls.clone()),
    );
    let mut worker = Worker::new(
        manifest(),
        engine,
        store,
        WorkerWorkspaceContext::no_workspace(),
        WorkerFilesystemAuthority::None,
        Scope::empty(),
    )
    .await
    .unwrap();
    worker.engine_mut().set_system_prompt("fixture instruction");
    worker.materialize_durable_session_head().await.unwrap();
    worker.add_pre_tool_call_hook(crate::worker::build_summary_prompt_tests::PauseOnceHook {
        should_pause: Arc::new(std::sync::atomic::AtomicBool::new(true)),
    });
    let actual = Arc::new(AtomicU64::new(1));
    worker
        .register_config_owner(FeatureOwner {
            actual: actual.clone(),
            boundary: ConfigApplyAt::RunBoundary,
            writable: true,
        })
        .unwrap();
    let (handle, shutdown, task) = crate::WorkerController::spawn_owned(worker, root.path())
        .await
        .unwrap();
    let mut streams = crate::ipc::protocol_session::subscribe_worker_protocol_session(&handle);
    handle
        .send(Method::Submit {
            submission_request_id: "pause-run".into(),
            input: vec![protocol::Segment::text("pause fixture")],
        })
        .await
        .unwrap();
    wait_for_worker_state(
        &mut streams.events,
        protocol::WorkerState::Busy(protocol::WorkerBusyState::Run(
            protocol::WorkerRunState::Paused,
        )),
    )
    .await;
    assert_eq!(tool_calls.load(AtomicOrdering::SeqCst), 0);
    handle
        .send(set("while-paused", 0, json!({"count":2,"enabled":true})))
        .await
        .unwrap();
    // Paused applies immediately: no Continue is sent before this point.
    let applied = wait_for_threshold(&handle, &mut streams.events, "paused-read", |state| {
        state.pending.is_none() && state.effective["count"] == 2
    })
    .await;
    assert_eq!(applied.effective["count"], 2);
    assert_eq!(actual.load(AtomicOrdering::SeqCst), 2);
    assert!(
        !handle
            .committed_entries()
            .iter()
            .any(|entry| matches!(entry, LogEntry::RunResumed { .. })),
        "paused position must be retained until Continue"
    );
    assert_eq!(tool_calls.load(AtomicOrdering::SeqCst), 0);
    handle
        .send(Method::Resume {
            command: protocol::WorkerCommandEnvelope::new(1),
        })
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        while tool_calls.load(AtomicOrdering::SeqCst) == 0 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    wait_for_worker_state(&mut streams.events, protocol::WorkerState::Idle).await;
    assert_eq!(tool_calls.load(AtomicOrdering::SeqCst), 1);
    assert_eq!(
        handle
            .committed_entries()
            .iter()
            .filter(|entry| matches!(entry, LogEntry::Extension { domain, .. } if domain == crate::configuration::APPLIED_DOMAIN))
            .count(),
        1
    );
    handle
        .send(Method::Shutdown {
            command: protocol::WorkerCommandEnvelope::new(2),
        })
        .await
        .unwrap();
    let _ = tokio::time::timeout(Duration::from_secs(5), shutdown)
        .await
        .unwrap();
    task.await.unwrap();
}

#[tokio::test]
async fn controller_idle_config_failure_keeps_effective_and_reports_failure() {
    let root = tempfile::tempdir().unwrap();
    let store = session_store::CombinedStore::new(
        session_store::FsStore::new(root.path().join("sessions")).unwrap(),
        session_store::FsWorkerStore::new(root.path().join("workers")).unwrap(),
    );
    let mut worker = make_worker(store).await;
    let actual = Arc::new(AtomicU64::new(1));
    worker
        .register_config_owner(FeatureOwner {
            actual: actual.clone(),
            boundary: ConfigApplyAt::RunBoundary,
            writable: true,
        })
        .unwrap();
    let (handle, shutdown, task) = crate::WorkerController::spawn_owned(worker, root.path())
        .await
        .unwrap();
    let mut streams = crate::ipc::protocol_session::subscribe_worker_protocol_session(&handle);
    handle
        .send(set("failing-change", 0, json!({"count":9,"enabled":true})))
        .await
        .unwrap();
    // Preparation fails at the idle boundary: the old effective value is
    // kept, the change is not shown as applied, and the failure is
    // recorded for the client instead.
    let failed = wait_for_threshold(&handle, &mut streams.events, "failure-read", |state| {
        state.failure.is_some()
    })
    .await;
    assert_eq!(failed.effective["count"], 1);
    assert!(failed.pending.is_some());
    assert!(
        failed
            .failure
            .as_deref()
            .unwrap()
            .contains("fixture preparation rejected")
    );
    assert_eq!(actual.load(AtomicOrdering::SeqCst), 1);
    // The failed idle attempt does not spin: the state sequence settles.
    tokio::time::sleep(Duration::from_millis(300)).await;
    let settled = wait_for_threshold(&handle, &mut streams.events, "settled-read", |state| {
        state.failure.is_some()
    })
    .await;
    assert_eq!(settled.state_sequence, failed.state_sequence);
    assert_eq!(actual.load(AtomicOrdering::SeqCst), 1);
    handle
        .send(Method::Shutdown {
            command: protocol::WorkerCommandEnvelope::new(1),
        })
        .await
        .unwrap();
    let _ = tokio::time::timeout(Duration::from_secs(5), shutdown)
        .await
        .unwrap();
    task.await.unwrap();
}

#[tokio::test]
async fn pause_continue_applies_but_notification_continuation_does_not() {
    for explicit in [false, true] {
        let root = tempfile::tempdir().unwrap();
        let store = session_store::FsStore::new(root.path()).unwrap();
        let mut engine =
            Engine::<Box<dyn LlmClient>, Mutable, SessionHistoryMetadata>::new_annotated(Box::new(
                crate::worker::build_summary_prompt_tests::PauseResumeClient::new(),
            ));
        let tool_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        engine.register_tool(
            crate::worker::build_summary_prompt_tests::counting_pending_tool(tool_calls.clone()),
        );
        let mut worker = Worker::new(
            manifest(),
            engine,
            store.clone(),
            WorkerWorkspaceContext::no_workspace(),
            WorkerFilesystemAuthority::None,
            Scope::empty(),
        )
        .await
        .unwrap();
        let actual = Arc::new(AtomicU64::new(1));
        worker
            .register_config_owner(FeatureOwner {
                actual: actual.clone(),
                boundary: ConfigApplyAt::RunBoundary,
                writable: true,
            })
            .unwrap();
        worker.add_pre_tool_call_hook(crate::worker::build_summary_prompt_tests::PauseOnceHook {
            should_pause: Arc::new(std::sync::atomic::AtomicBool::new(true)),
        });
        let result = tokio::time::timeout(Duration::from_secs(5), worker.run_text("pause fixture"))
            .await
            .unwrap();
        assert!(matches!(result.unwrap(), WorkerRunResult::Paused));
        response(&worker, set("paused", 0, json!({"count":2,"enabled":true})));
        if explicit {
            worker.resume().await.unwrap();
        } else {
            worker.resume_for_notification().await.unwrap();
        }
        assert_eq!(
            actual.load(AtomicOrdering::SeqCst),
            if explicit { 2 } else { 1 }
        );
        assert_eq!(tool_calls.load(AtomicOrdering::SeqCst), 1);
        let entries = store
            .read_all(worker.session_id(), worker.segment_id())
            .unwrap();
        assert!(entries.iter().any(|entry|matches!(entry,LogEntry::RunResumed {source,..} if *source==if explicit {protocol::RunResumeSource::Pause}else{protocol::RunResumeSource::Notification})));
    }
}

struct NamedOwner {
    owner: String,
    key: String,
}
impl<St: Store + Clone + 'static> TypedConfigOwner<Box<dyn LlmClient>, St> for NamedOwner {
    type Value = u64;
    fn descriptor(&self) -> ConfigDescriptor {
        ConfigDescriptor {
            key: self.key.clone(),
            owner: self.owner.clone(),
            value_schema: json!({"type":"integer"}),
            writable: true,
            apply_at: ConfigApplyAt::RunBoundary,
            choices: vec![],
            metadata: None,
        }
    }
    fn initial_value(&self) -> u64 {
        0
    }
    fn validate(&self, _: &u64) -> Result<(), String> {
        Ok(())
    }
    fn prepare(
        &self,
        _: &Worker<Box<dyn LlmClient>, St>,
        value: u64,
    ) -> Result<PreparedConfig<Box<dyn LlmClient>, St>, String> {
        Ok(PreparedConfig {
            recovery: json!(value),
            apply: Box::new(|_| {}),
        })
    }
}
#[tokio::test]
async fn owner_registration_rejects_noncanonical_or_ambiguous_names() {
    let root = tempfile::tempdir().unwrap();
    let mut worker = make_worker(session_store::FsStore::new(root.path()).unwrap()).await;
    for (owner, key) in [
        ("fixture.part", "feature.fixture.part.value"),
        ("Fixture", "feature.Fixture.value"),
        ("fixture", "feature.fixture.Value"),
        ("fixture", "feature.fixture."),
        ("fixture", "feature.fixture..value"),
        ("fixture", "feature.fixture.value "),
        ("fixture", "core.value"),
    ] {
        assert!(
            worker
                .register_config_owner(NamedOwner {
                    owner: owner.into(),
                    key: key.into()
                })
                .is_err(),
            "{owner}: {key}"
        );
    }
    let owner = || NamedOwner {
        owner: "fixture".into(),
        key: "feature.fixture.nested.value".into(),
    };
    worker.register_config_owner(owner()).unwrap();
    assert!(worker.register_config_owner(owner()).is_err());
}

#[tokio::test]
async fn controller_preparation_failure_publishes_durable_authoritative_state_without_applied_history()
 {
    let root = tempfile::tempdir().unwrap();
    let store = session_store::CombinedStore::new(
        session_store::FsStore::new(root.path().join("sessions")).unwrap(),
        session_store::FsWorkerStore::new(root.path().join("workers")).unwrap(),
    );
    let mut worker = make_worker(store.clone()).await;
    let actual = Arc::new(AtomicU64::new(1));
    worker
        .register_config_owner(FeatureOwner {
            actual: actual.clone(),
            boundary: ConfigApplyAt::RunBoundary,
            writable: true,
        })
        .unwrap();
    let session = worker.session_id();
    let segment = worker.segment_id();
    let (handle, shutdown, task) = crate::WorkerController::spawn_owned(worker, root.path())
        .await
        .unwrap();
    let mut streams = crate::ipc::protocol_session::subscribe_worker_protocol_session(&handle);
    handle
        .send(set("prepare-failure", 0, json!({"count":9,"enabled":true})))
        .await
        .unwrap();
    handle
        .send(Method::Submit {
            submission_request_id: "fail-boundary".into(),
            input: vec![protocol::Segment::text("execute")],
        })
        .await
        .unwrap();
    let published = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Event::ConfigResult {
                request_id,
                result: ConfigResponse::Value { state },
            } = streams.events.recv().await.unwrap()
            {
                if request_id.is_empty() && state.failure.is_some() {
                    break state;
                }
            }
        }
    })
    .await
    .unwrap();
    assert_eq!(actual.load(AtomicOrdering::SeqCst), 1);
    assert_eq!(published.effective["count"], 1);
    assert_eq!(published.pending.as_ref().unwrap()["count"], 9);
    let entries = store.read_all(session, segment).unwrap();
    assert!(!entries.iter().any(|entry| matches!(entry, LogEntry::Extension {domain,..} if domain==crate::configuration::APPLIED_DOMAIN)));
    let restored = crate::configuration::SharedConfiguration::restore(&entries).unwrap();
    assert_eq!(
        restored.journal.lock().unwrap().states["feature.fixture.threshold"],
        published
    );
    handle
        .send(Method::ConfigGet {
            request_id: "reread-failure".into(),
            key: "feature.fixture.threshold".into(),
        })
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Event::ConfigResult {
                request_id,
                result: ConfigResponse::Value { state },
            } = streams.events.recv().await.unwrap()
            {
                if request_id == "reread-failure" {
                    assert_eq!(state, published);
                    break;
                }
            }
        }
    })
    .await
    .unwrap();
    handle
        .send(Method::Shutdown {
            command: protocol::WorkerCommandEnvelope::new(1),
        })
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), shutdown)
        .await
        .unwrap()
        .unwrap();
    task.await.unwrap();
}

fn select_model(id: &str, sequence: u64, value: Value) -> Method {
    Method::ConfigSet {
        request_id: id.into(),
        key: "core.model".into(),
        expected_state_sequence: sequence,
        value,
    }
}
fn model_state<St: Store + Clone + 'static>(
    worker: &Worker<Box<dyn LlmClient>, St>,
) -> protocol::ConfigState {
    let ConfigResponse::Value { state } = response(
        worker,
        Method::ConfigGet {
            request_id: "read".into(),
            key: "core.model".into(),
        },
    ) else {
        panic!("missing core.model")
    };
    state
}

// Production owner, Session checkpoint and credential preparation. No provider
// request is needed to observe the commit and retry boundaries.
#[tokio::test]
async fn effort_change_validates_both_fields_and_retries_failed_application_as_one_pair() {
    let root = tempfile::tempdir().unwrap();
    let store = session_store::FsStore::new(root.path()).unwrap();
    let mut worker = make_worker(store.clone()).await;
    let key = root.path().join("not-yet-present");
    let mut model = worker.manifest.model.clone();
    model.capability = Some(manifest::ModelCapability {
        reasoning: Some(agen::llm_client::capability::ReasoningSupport::Effort),
        ..manifest::ModelCapability::minimal()
    });
    model.auth = Some(manifest::AuthRef::ApiKey {
        file: Some(key.clone()),
    });
    worker
        .register_config_owner(MainModelOwner::new(
            "initial".into(),
            model,
            BTreeMap::new(),
        ))
        .unwrap();
    let initial = model_state(&worker);
    for invalid in [
        json!(["initial", "high"]),
        json!({"ref":"initial"}),
        json!({"ref":"initial","reasoning":-1}),
        json!({"ref":"initial","reasoning":"xhigh"}),
        json!({"ref":"other","reasoning":null}),
        json!({"ref":"initial","reasoning":null,"auth":{}}),
    ] {
        assert!(matches!(
            response(&worker, select_model("invalid", 0, invalid)),
            ConfigResponse::Rejected {
                code: ConfigErrorCode::InvalidValue,
                ..
            }
        ));
    }
    assert_eq!(initial, model_state(&worker));
    let selected = json!({"ref":"initial","reasoning":"high"});
    let accepted = response(&worker, select_model("select", 0, selected.clone()));
    assert!(matches!(
        response(&worker, select_model("stale", 0, json!("initial"))),
        ConfigResponse::Rejected {
            code: ConfigErrorCode::Conflict,
            ..
        }
    ));
    assert!(worker.apply_pending_configuration().is_err());
    let failed = model_state(&worker);
    assert!(failed.failure.is_some());
    assert_eq!(failed.state_sequence, 1);
    assert_eq!(failed.effective, initial.effective);
    assert_eq!(failed.pending, Some(selected.clone()));
    assert_eq!(worker.engine().request_config().reasoning, None);
    assert_eq!(crate::controller::build_greeting(&worker).reasoning, None);
    assert_eq!(
        response(&worker, select_model("select", 0, selected.clone())),
        accepted
    );
    std::fs::write(key, "fixture-key").unwrap();
    worker.apply_pending_configuration().unwrap();
    let applied = model_state(&worker);
    assert_eq!(applied.state_sequence, 2);
    assert_eq!(applied.effective, selected);
    assert_eq!(applied.pending, None);
    assert_eq!(applied.failure, None);
    assert_eq!(json!(worker.engine().request_config().reasoning), "high");
    assert_eq!(
        crate::controller::build_greeting(&worker).reasoning,
        Some(protocol::ReasoningConfig::Effort {
            effort: "high".into()
        })
    );
    let entries = store
        .read_all(worker.session_id(), worker.segment_id())
        .unwrap();
    let config = crate::configuration::SharedConfiguration::restore(&entries).unwrap();
    assert_eq!(config.journal.lock().unwrap().states["core.model"], applied);
}

#[tokio::test]
async fn legacy_checkpoint_reopens_with_engine_effort_and_migrates_pending_before_cas() {
    let root = tempfile::tempdir().unwrap();
    let store = session_store::CombinedStore::new(
        session_store::FsStore::new(root.path().join("sessions")).unwrap(),
        session_store::FsWorkerStore::new(root.path().join("workers")).unwrap(),
    );
    let worker = make_worker(store.clone()).await;
    let (session, segment) = (worker.session_id(), worker.segment_id());
    drop(worker);
    let mut original = manifest();
    original.worker.name = format!("legacy-{}", session);
    let mut pinned = original.model.clone();
    pinned.capability = Some(manifest::ModelCapability {
        reasoning: Some(agen::llm_client::capability::ReasoningSupport::Effort),
        ..manifest::ModelCapability::minimal()
    });
    original.model.reasoning = Some(manifest::ReasoningControl::Effort(
        manifest::ReasoningEffort::High,
    ));
    let mut legacy = crate::configuration::Journal::default();
    legacy.states.insert(
        "core.model".into(),
        protocol::ConfigState {
            key: "core.model".into(),
            state_sequence: 9,
            effective: json!("fixture/old"),
            pending: Some(json!("codex-oauth/gpt-6-astra")),
            failure: None,
        },
    );
    legacy.recovery.insert("core.model".into(), json!(pinned));
    store
        .append(
            session,
            segment,
            &LogEntry::Extension {
                ts: 0,
                domain: crate::configuration::DOMAIN.into(),
                payload: json!(legacy),
            },
        )
        .unwrap();
    let mut restored = Worker::<Box<dyn LlmClient>, _>::restore_from_manifest_with_context(
        session,
        segment,
        original,
        store.clone(),
        crate::PromptCatalogSource::builtins_only(),
        WorkerWorkspaceContext::no_workspace(),
        WorkerFilesystemAuthority::None,
    )
    .await
    .unwrap();
    let current = model_state(&restored);
    assert_eq!(
        current.effective,
        json!({"ref":"fixture/old","reasoning":"high"})
    );
    assert_eq!(
        current.pending,
        Some(json!({"ref":"codex-oauth/gpt-6-astra","reasoning":"high"}))
    );
    assert_eq!(json!(restored.engine().request_config().reasoning), "high");
    let ConfigResponse::Listed { settings } = response(
        &restored,
        Method::ConfigList {
            request_id: "choices".into(),
        },
    ) else {
        panic!()
    };
    let choices = &settings
        .iter()
        .find(|s| s.key == "core.model")
        .unwrap()
        .choices;
    let metadata = |id: &str| {
        choices
            .iter()
            .find(|c| c.value == id)
            .unwrap()
            .metadata
            .clone()
            .unwrap()
    };
    assert_eq!(
        metadata("codex-oauth/gpt-6-astra")["efforts"],
        json!(["low", "medium", "high", "xhigh", "max"])
    );
    assert_eq!(
        metadata("anthropic/claude-sonnet-4-6"),
        json!({"efforts":[],"budget_tokens":true})
    );
    response(
        &restored,
        select_model("incompatible", 9, json!("anthropic/claude-sonnet-4-6")),
    );
    assert_eq!(
        model_state(&restored).pending,
        Some(json!({"ref":"anthropic/claude-sonnet-4-6","reasoning":null}))
    );
    let budget = json!({"ref":"anthropic/claude-sonnet-4-6","reasoning":4096});
    response(&restored, select_model("budget", 10, budget.clone()));
    assert_eq!(model_state(&restored).pending, Some(budget));
    let cleared = json!({"ref":"fixture/old","reasoning":null});
    response(&restored, select_model("clear", 11, cleared.clone()));
    restored.apply_pending_configuration().unwrap();
    drop(restored);
    let mut stale = manifest();
    stale.worker.name = format!("legacy-{}", session);
    stale.model.reasoning = Some(manifest::ReasoningControl::BudgetTokens(42));
    let reopened = Worker::<Box<dyn LlmClient>, _>::restore_from_manifest_with_context(
        session,
        segment,
        stale,
        store,
        crate::PromptCatalogSource::builtins_only(),
        WorkerWorkspaceContext::no_workspace(),
        WorkerFilesystemAuthority::None,
    )
    .await
    .unwrap();
    assert_eq!(model_state(&reopened).effective, cleared);
    assert_eq!(reopened.engine().request_config().reasoning, None);
    assert_eq!(crate::controller::build_greeting(&reopened).reasoning, None);
}

// Reopen a real Session with provider-bound history. A same-endpoint edit
// keeps that client and its reasoning; a client transfer excludes the old
// client's opaque items instead of rejecting the switch.
#[tokio::test]
async fn opaque_history_allows_effort_edit_reopen_and_client_transfer_with_exclusion() {
    let root = tempfile::tempdir().unwrap();
    let store = session_store::CombinedStore::new(
        session_store::FsStore::new(root.path().join("sessions")).unwrap(),
        session_store::FsWorkerStore::new(root.path().join("workers")).unwrap(),
    );
    let worker = make_worker(store.clone()).await;
    let (session, segment) = (worker.session_id(), worker.segment_id());
    drop(worker);
    let opaque = Item::reasoning("").with_encrypted_content("opaque");
    store
        .append(
            session,
            segment,
            &LogEntry::AnnotatedAssistantItem {
                ts: 1,
                entry: to_logged_history_entry(&HistoryEntry::new(
                    opaque.clone(),
                    SessionHistoryMetadata::legacy_unknown(),
                )),
            },
        )
        .unwrap();
    let mut original = manifest();
    original.worker.name = format!("opaque-{session}");
    original.model.scheme = Some(manifest::SchemeKind::OpenaiResponses);
    original.model.capability = Some(manifest::ModelCapability {
        reasoning: Some(agen::llm_client::capability::ReasoningSupport::Effort),
        ..manifest::ModelCapability::minimal()
    });
    original.model.reasoning = Some(manifest::ReasoningControl::Effort(
        manifest::ReasoningEffort::High,
    ));
    let reopen = || {
        Worker::<Box<dyn LlmClient>, _>::restore_from_manifest_with_context(
            session,
            segment,
            original.clone(),
            store.clone(),
            crate::PromptCatalogSource::builtins_only(),
            WorkerWorkspaceContext::no_workspace(),
            WorkerFilesystemAuthority::None,
        )
    };
    let mut worker = reopen().await.unwrap();
    let edit = json!({"ref":"initial","reasoning":"medium"});
    response(&worker, select_model("edit", 0, edit.clone()));
    worker.apply_pending_configuration().unwrap();
    assert_eq!(model_state(&worker).effective, edit);
    assert_eq!(json!(worker.engine().request_config().reasoning), "medium");
    drop(worker);
    let mut worker = reopen().await.unwrap();
    assert_eq!(model_state(&worker).effective, edit);
    assert_eq!(json!(worker.engine().request_config().reasoning), "medium");
    assert_eq!(
        crate::controller::build_greeting(&worker).reasoning,
        Some(protocol::ReasoningConfig::Effort {
            effort: "medium".into()
        })
    );
    assert!(worker.history().contains(&opaque));
    response(
        &worker,
        select_model("transfer", 2, json!("ollama-local/llama3.3")),
    );
    // Client transfer succeeds: the old client's provider-bound reasoning
    // is excluded from candidate validation and dropped from the
    // in-memory history when the switch applies; the switch failure
    // state is not recorded.
    worker.apply_pending_configuration().unwrap();
    let switched = model_state(&worker);
    assert_eq!(switched.effective["ref"], "ollama-local/llama3.3");
    assert!(switched.failure.is_none());
    assert!(!worker.history().contains(&opaque));
    drop(worker);
    // The append-only log still holds the original item; restore
    // re-derives the exclusion from the boundary recorded at switch
    // time. Reasoning from the new client (appended after the switch
    // boundary) is retained.
    let new_opaque = Item::reasoning("").with_encrypted_content("new-opaque");
    store
        .append(
            session,
            segment,
            &LogEntry::AnnotatedAssistantItem {
                ts: 2,
                entry: to_logged_history_entry(&HistoryEntry::new(
                    new_opaque.clone(),
                    SessionHistoryMetadata::legacy_unknown(),
                )),
            },
        )
        .unwrap();
    let worker = reopen().await.unwrap();
    assert_eq!(
        model_state(&worker).effective["ref"],
        "ollama-local/llama3.3"
    );
    assert!(!worker.history().contains(&opaque));
    assert!(worker.history().contains(&new_opaque));
}

// Drive actual metadata activation twice without any intervening config_set.
// Old checkpoints could contain a bare reference with no recovery snapshot.
#[tokio::test]
async fn catalog_overrides_and_public_reference_survive_repeated_metadata_restore() {
    use session_store::WorkerMetadataStore;
    for legacy in [false, true] {
        let root = tempfile::tempdir().unwrap();
        let store = session_store::CombinedStore::new(
            session_store::FsStore::new(root.path().join("sessions")).unwrap(),
            session_store::FsWorkerStore::new(root.path().join("workers")).unwrap(),
        );
        let mut original = manifest();
        original.profile = Some(manifest::ProfileManifestSnapshot {
            source: manifest::ProfileSource::Path {
                path: root.path().join("profile.toml"),
            },
            profile: None,
        });
        original.engine.instruction = manifest::defaults::DEFAULT_INSTRUCTION.into();
        original.worker.name = format!("reopen-{}", session_store::new_session_id());
        let reference = "ollama-local/llama3.3";
        original.model = manifest::ModelManifest {
            ref_: Some(reference.into()),
            scheme: Some(manifest::SchemeKind::OpenaiChat),
            capability: Some(manifest::ModelCapability {
                reasoning: Some(agen::llm_client::capability::ReasoningSupport::Effort),
                ..manifest::ModelCapability::minimal()
            }),
            reasoning: Some(manifest::ReasoningControl::Effort(
                manifest::ReasoningEffort::High,
            )),
            ..Default::default()
        };
        let mut worker = Worker::<Box<dyn LlmClient>, _>::from_manifest_with_context(
            original.clone(),
            store.clone(),
            crate::PromptCatalogSource::builtins_only(),
            WorkerWorkspaceContext::no_workspace(),
            WorkerFilesystemAuthority::None,
        )
        .await
        .unwrap();
        worker.materialize_durable_session_head().await.unwrap();
        let (session, segment) = (worker.session_id(), worker.segment_id());
        let mut expected = model_state(&worker);
        assert_eq!(
            expected.effective,
            json!({"ref":reference,"reasoning":"high"})
        );
        drop(worker);
        if legacy {
            let mut journal = crate::configuration::Journal::default();
            expected.state_sequence = 7;
            expected.pending = Some(json!({"ref":"codex-oauth/gpt-6-astra","reasoning":"high"}));
            journal.states.insert(
                "core.model".into(),
                protocol::ConfigState {
                    effective: json!(reference),
                    pending: Some(json!("codex-oauth/gpt-6-astra")),
                    ..expected.clone()
                },
            );
            let mut entries = store.read_all(session, segment).unwrap();
            entries.retain(|entry| !matches!(entry,LogEntry::Extension{domain,..} if domain==crate::configuration::DOMAIN));
            entries.push(LogEntry::Extension {
                ts: 1,
                domain: crate::configuration::DOMAIN.into(),
                payload: json!(journal),
            });
            store.create_segment(session, segment, &entries).unwrap();
            store
                .update_by_name(&original.worker.name, |metadata| {
                    metadata.resolved_manifest_snapshot =
                        Some(manifest::write_persisted_worker_manifest_snapshot(&original).unwrap())
                })
                .unwrap();
        }
        for attempt in 1..=2 {
            let mut worker =
                Worker::<Box<dyn LlmClient>, _>::restore_from_worker_metadata_with_context(
                    &original.worker.name,
                    manifest(),
                    store.clone(),
                    crate::PromptCatalogSource::builtins_only(),
                    WorkerWorkspaceContext::no_workspace(),
                    WorkerFilesystemAuthority::None,
                )
                .await
                .unwrap();
            assert_eq!(model_state(&worker), expected);
            let ConfigResponse::Listed { settings } = response(
                &worker,
                Method::ConfigList {
                    request_id: "list".into(),
                },
            ) else {
                panic!()
            };
            let choice = settings
                .iter()
                .find(|s| s.key == "core.model")
                .unwrap()
                .choices
                .iter()
                .find(|c| c.value == reference)
                .unwrap();
            assert_eq!(
                choice.metadata.as_ref().unwrap()["efforts"],
                json!(["low", "medium", "high"])
            );
            let entries = store.read_all(session, segment).unwrap();
            assert_eq!(entries.iter().filter(|entry|matches!(entry,LogEntry::Extension{domain,..} if domain==crate::configuration::DOMAIN)).count(),if legacy {2} else {1});
            if attempt == 2 {
                let edit = json!({"ref":reference,"reasoning":"medium"});
                response(
                    &worker,
                    select_model("edit", expected.state_sequence, edit.clone()),
                );
                worker.apply_pending_configuration().unwrap();
                assert_eq!(model_state(&worker).effective, edit);
                assert_eq!(json!(worker.engine().request_config().reasoning), "medium");
            }
        }
    }
}

// Only the HTTP provider is replaced. Capture the parent-visible service snapshot
// while the real compactor is waiting for its first response, before teardown.
#[tokio::test]
async fn compaction_model_and_effort_match_internal_greeting_and_http_request() {
    use axum::{Json, Router, http::StatusCode, response::IntoResponse, routing::post};
    use manifest::ReasoningEffort::{High, Medium};

    for (explicit, expected_model, expected_effort) in
        [(false, "main", "high"), (true, "summary", "medium")]
    {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let model = |id: &str, effort| manifest::ModelManifest {
            model_id: Some(id.into()),
            base_url: Some(format!("http://{address}")),
            capability: Some(manifest::ModelCapability {
                reasoning: Some(agen::llm_client::capability::ReasoningSupport::Effort),
                ..manifest::ModelCapability::minimal()
            }),
            reasoning: Some(manifest::ReasoningControl::Effort(effort)),
            ..manifest().model
        };
        let mut config = manifest();
        config.engine.instruction = manifest::defaults::DEFAULT_INSTRUCTION.into();
        config.model = model("main", High);
        config.compaction = Some(manifest::CompactionConfig {
            model: explicit.then(|| model("summary", Medium)),
            ..Default::default()
        });
        let root = tempfile::tempdir().unwrap();
        let mut worker = Worker::<Box<dyn LlmClient>, _>::from_manifest_with_context(
            config,
            session_store::CombinedStore::new(
                session_store::FsStore::new(root.path().join("sessions")).unwrap(),
                session_store::FsWorkerStore::new(root.path().join("workers")).unwrap(),
            ),
            crate::PromptCatalogSource::builtins_only(),
            WorkerWorkspaceContext::no_workspace(),
            WorkerFilesystemAuthority::None,
        )
        .await
        .unwrap();
        worker.install_compaction_feature().unwrap();
        worker.attach_working_event_tx(tokio::sync::broadcast::channel(32).0);
        worker.materialize_durable_session_head().await.unwrap();
        let registry = worker.internal_worker_registry.clone().unwrap();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let app = Router::new().route("/v1/chat/completions", post(move |Json(body): Json<serde_json::Value>| {
            let snapshots = registry.internal_worker_snapshots();
            let compacting = !snapshots.is_empty();
            tx.send((body, snapshots)).unwrap();
            async move {
                if compacting {
                    return StatusCode::BAD_REQUEST.into_response();
                }
                ([ ("content-type", "text/event-stream") ], concat!(
                    "data: {\"id\":\"r\",\"object\":\"chat.completion.chunk\",\"created\":0,\"model\":\"main\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\n",
                    "data: [DONE]\n\n")).into_response()
            }
        }));
        tokio::select! {
            result = axum::serve(listener, app) => panic!("provider stopped: {result:?}"),
            _ = tokio::time::sleep(std::time::Duration::from_secs(15)) => panic!("compaction timed out"),
            _ = async {
                worker.run_text("summarize this").await.unwrap();
                let (parent, _) = rx.try_recv().unwrap();
                assert_eq!(parent["model"], "main");
                assert_eq!(parent["reasoning_effort"], "high");
                worker.compact(0).await.unwrap_err();
            } => {}
        }
        let (request, snapshots) = rx.try_recv().unwrap();
        let [snapshot] = snapshots.as_slice() else {
            panic!("expected one compaction service")
        };
        let greeting = snapshot.greeting.as_ref().unwrap();
        assert_eq!(greeting.model, expected_model);
        assert_eq!(
            greeting.reasoning,
            Some(protocol::ReasoningConfig::Effort {
                effort: expected_effort.into()
            })
        );
        assert_eq!(request["model"], expected_model);
        assert_eq!(request["reasoning_effort"], expected_effort);
    }
}

// Switching away replaces the effective pin. A pending return must still use
// the Profile endpoint and constraints, even across metadata-based restart.
#[tokio::test]
async fn pending_return_to_profile_preserves_overrides_across_restart() {
    use axum::{Json, Router, routing::post};
    for restart in [false, true] {
        let root = tempfile::tempdir().unwrap();
        let store = session_store::CombinedStore::new(
            session_store::FsStore::new(root.path().join("sessions")).unwrap(),
            session_store::FsWorkerStore::new(root.path().join("workers")).unwrap(),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let reference = "ollama-local/llama3.3";
        let mut profile = manifest();
        profile.profile = Some(manifest::ProfileManifestSnapshot {
            source: manifest::ProfileSource::Path {
                path: root.path().join("profile.toml"),
            },
            profile: None,
        });
        profile.worker.name = format!("return-{}", session_store::new_session_id());
        profile.engine.instruction = manifest::defaults::DEFAULT_INSTRUCTION.into();
        profile.model = manifest::ModelManifest {
            ref_: Some(reference.into()),
            model_id: Some("special-a".into()),
            base_url: Some(url.clone()),
            capability: Some(manifest::ModelCapability {
                reasoning: Some(agen::llm_client::capability::ReasoningSupport::Effort),
                ..manifest::ModelCapability::minimal()
            }),
            reasoning: Some(manifest::ReasoningControl::Effort(
                manifest::ReasoningEffort::High,
            )),
            ..manifest().model
        };
        let name = profile.worker.name.clone();
        let mut worker = Worker::<Box<dyn LlmClient>, _>::from_manifest_with_context(
            profile,
            store.clone(),
            crate::PromptCatalogSource::builtins_only(),
            WorkerWorkspaceContext::no_workspace(),
            WorkerFilesystemAuthority::None,
        )
        .await
        .unwrap();
        worker.materialize_durable_session_head().await.unwrap();
        let away = json!({"ref":"ollama-local/qwen3-coder","reasoning":null});
        let back = json!({"ref":reference,"reasoning":"high"});
        response(&worker, select_model("away", 0, away.clone()));
        worker.apply_pending_configuration().unwrap();
        response(&worker, select_model("back", 2, back.clone()));
        if restart {
            drop(worker);
            worker = Worker::<Box<dyn LlmClient>, _>::restore_from_worker_metadata_with_context(
                &name,
                manifest(),
                store.clone(),
                crate::PromptCatalogSource::builtins_only(),
                WorkerWorkspaceContext::no_workspace(),
                WorkerFilesystemAuthority::None,
            )
            .await
            .unwrap();
        }
        let state = model_state(&worker);
        assert_eq!(state.state_sequence, 3);
        assert_eq!(state.effective, away);
        assert_eq!(state.pending, Some(back.clone()));
        let ConfigResponse::Listed { settings } = response(
            &worker,
            Method::ConfigList {
                request_id: "choices".into(),
            },
        ) else {
            panic!()
        };
        let choice = settings
            .iter()
            .find(|s| s.key == "core.model")
            .unwrap()
            .choices
            .iter()
            .find(|c| c.value == reference)
            .unwrap();
        assert_eq!(
            choice.metadata.as_ref().unwrap()["efforts"],
            json!(["low", "medium", "high"])
        );
        worker.apply_pending_configuration().unwrap();
        assert_eq!(model_state(&worker).state_sequence, 4);
        assert_eq!(model_state(&worker).effective, back);
        assert_eq!(
            worker.manifest.model.base_url.as_deref(),
            Some(url.as_str())
        );
        let greeting = crate::controller::build_greeting(&worker);
        assert_eq!(greeting.model, "special-a");
        assert_eq!(
            greeting.reasoning,
            Some(protocol::ReasoningConfig::Effort {
                effort: "high".into()
            })
        );
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let app = Router::new().route("/v1/chat/completions",post(move |Json(body): Json<Value>| {
            tx.send(body).unwrap();
            async { ([ ("content-type","text/event-stream") ], "data: {\"id\":\"r\",\"object\":\"chat.completion.chunk\",\"created\":0,\"model\":\"special-a\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n") }
        }));
        tokio::select! {
            result = axum::serve(listener, app) => panic!("provider stopped: {result:?}"),
            _ = tokio::time::sleep(std::time::Duration::from_secs(15)) => panic!("request timed out"),
            result = worker.run_text("after return") => { result.unwrap(); }
        }
        let body = rx.try_recv().unwrap();
        assert_eq!(body["model"], "special-a");
        assert_eq!(body["reasoning_effort"], "high");
    }
}

fn select_compaction(id: &str, sequence: u64, value: Value) -> Method {
    Method::ConfigSet {
        request_id: id.into(),
        key: "core.compaction".into(),
        expected_state_sequence: sequence,
        value,
    }
}

fn compaction_state<St: Store + Clone + 'static>(
    worker: &Worker<Box<dyn LlmClient>, St>,
) -> protocol::ConfigState {
    let ConfigResponse::Value { state } = response(
        worker,
        Method::ConfigGet {
            request_id: "read-compaction".into(),
            key: "core.compaction".into(),
        },
    ) else {
        panic!("missing core.compaction")
    };
    state
}

fn compaction_test_models() -> BTreeMap<String, manifest::ModelManifest> {
    let mut initial = manifest().model;
    initial.model_id = Some("initial-compaction".into());
    let mut llama = initial.clone();
    llama.model_id = Some("llama3.3".into());
    BTreeMap::from([
        ("ollama-local/llama3.3".to_string(), llama),
        (
            "catalog/disabled".to_string(),
            manifest::ModelManifest {
                auth: Some(manifest::AuthRef::ApiKey { file: None }),
                model_id: Some("disabled".into()),
                ..manifest().model
            },
        ),
    ])
}

async fn compaction_worker(
    store: session_store::FsStore,
) -> Worker<Box<dyn LlmClient>, session_store::FsStore> {
    let mut worker = make_worker(store).await;
    let mut initial_model = manifest().model;
    initial_model.model_id = Some("initial-compaction".into());
    worker.manifest.compaction = Some(manifest::CompactionConfig {
        threshold: Some(100),
        request_threshold: Some(200),
        retained_tokens: 50,
        model: Some(initial_model),
        ..Default::default()
    });
    worker.install_compaction_feature().unwrap();
    worker
        .register_config_owner(CompactionOwner::new(
            worker.manifest.compaction.as_ref(),
            compaction_test_models(),
        ))
        .unwrap();
    worker.materialize_durable_session_head().await.unwrap();
    worker
}

// Production compaction owner: string/object patches, boundary apply,
// disable, and rejection all flow through the shared ConfigSet journal.
#[tokio::test]
async fn compaction_config_patch_applies_at_run_boundary() {
    let root = tempfile::tempdir().unwrap();
    let store = session_store::FsStore::new(root.path()).unwrap();
    let mut worker = compaction_worker(store).await;

    let initial = compaction_state(&worker);
    assert_eq!(initial.effective["enabled"], json!(true));
    assert_eq!(
        initial.effective["model"]["ref"],
        json!("initial-compaction")
    );
    assert_eq!(initial.effective["threshold"], json!(100));

    for invalid in [
        json!("catalog/missing"),
        json!({"model": {"ref": "catalog/missing", "reasoning": null}}),
        json!({"model": {"ref": "ollama-local/llama3.3", "reasoning": "high"}}),
        json!({"unknown_field": 1}),
    ] {
        assert!(matches!(
            response(&worker, select_compaction("invalid", 0, invalid)),
            ConfigResponse::Rejected {
                code: ConfigErrorCode::InvalidValue,
                ..
            }
        ));
    }
    assert_eq!(initial, compaction_state(&worker));

    // String shorthand: model only, thresholds retained.
    let accepted = response(
        &worker,
        select_compaction("model", 0, json!("ollama-local/llama3.3")),
    );
    assert!(matches!(accepted, ConfigResponse::Value { .. }));
    worker.apply_pending_configuration().unwrap();
    let applied = compaction_state(&worker);
    assert_eq!(
        applied.effective["model"]["ref"],
        json!("ollama-local/llama3.3")
    );
    assert_eq!(applied.effective["threshold"], json!(100));
    let feature = worker.compaction_feature.clone().unwrap();
    let snapshot = feature.config_snapshot().unwrap();
    assert_eq!(
        snapshot.model.as_ref().unwrap().model_id.as_deref(),
        Some("llama3.3")
    );
    assert_eq!(snapshot.threshold, Some(100));
    assert_eq!(feature.state().thresholds(), (Some(100), Some(200), 50));

    // Object patch: thresholds and model cleared (main-client fallback).
    let sequence = compaction_state(&worker).state_sequence;
    response(
        &worker,
        select_compaction(
            "patch",
            sequence,
            json!({"threshold": 300, "retained_tokens": 60, "model": null}),
        ),
    );
    worker.apply_pending_configuration().unwrap();
    let snapshot = feature.config_snapshot().unwrap();
    assert_eq!(snapshot.threshold, Some(300));
    assert_eq!(snapshot.retained_tokens, 60);
    assert!(snapshot.model.is_none());
    assert_eq!(feature.state().thresholds(), (Some(300), Some(200), 60));
    assert!(matches!(
        feature.state().evaluate_pre_run(250),
        crate::compact::state::AutomaticCompactDecision::Continue
    ));

    // Null disables compaction entirely.
    let sequence = compaction_state(&worker).state_sequence;
    response(&worker, select_compaction("disable", sequence, Value::Null));
    worker.apply_pending_configuration().unwrap();
    assert!(feature.config_snapshot().is_none());
    assert!(worker.manifest.compaction.is_none());
    assert_eq!(compaction_state(&worker).effective["enabled"], json!(false));
}

// A checkpointed compaction configuration restores its pinned config
// even when the fresh owner only knows the profile manifest.
#[tokio::test]
async fn compaction_config_restore_reapplies_pinned_checkpoint() {
    let root = tempfile::tempdir().unwrap();
    let store = session_store::FsStore::new(root.path()).unwrap();
    let mut worker = compaction_worker(store.clone()).await;
    let profile_config = worker.manifest.compaction.clone();
    response(
        &worker,
        select_compaction("model", 0, json!("ollama-local/llama3.3")),
    );
    worker.apply_pending_configuration().unwrap();

    let entries = store
        .read_all(worker.session_id(), worker.segment_id())
        .unwrap();
    let config = crate::configuration::SharedConfiguration::restore(&entries).unwrap();
    let (state, recovery) = {
        let journal = config.journal.lock().unwrap();
        (
            journal.states["core.compaction"].clone(),
            journal.recovery["core.compaction"].clone(),
        )
    };

    // Fresh owner from the profile manifest alone, then restore.
    let feature = worker.compaction_feature.clone().unwrap();
    feature.set_config(Some(manifest::CompactionConfig {
        retained_tokens: 50,
        ..Default::default()
    }));
    let owner = CompactionOwner::new(profile_config.as_ref(), compaction_test_models());
    let value = serde_json::from_value(state.effective.clone()).unwrap();
    let prepared = owner.restore(&worker, value, &recovery).unwrap();
    (prepared.apply)(&mut worker);
    let restored = feature.config_snapshot().unwrap();
    assert_eq!(
        restored.model.as_ref().unwrap().model_id.as_deref(),
        Some("llama3.3")
    );
}
