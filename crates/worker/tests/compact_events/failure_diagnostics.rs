//! Parent Worker -> internal compactor -> real FsStore wiring. Only the model
//! boundary is substituted; diagnostics must survive internal service cleanup.
use super::*;

const SECRET: &str = "secret-provider-body-https://private.invalid/?token=secret";

#[derive(Clone)]
struct DiagnosticClient {
    calls: Arc<AtomicUsize>,
    stream_failure: bool,
}

#[async_trait]
impl LlmClient for DiagnosticClient {
    fn clone_boxed(&self) -> Box<dyn LlmClient> {
        Box::new(self.clone())
    }

    async fn stream(
        &self,
        _request: Request,
    ) -> Result<agen::llm_client::ResponseStream, ClientError> {
        let call = self.calls.fetch_add(1, Ordering::SeqCst);
        if call == 1 || (self.stream_failure && call > 0) {
            if self.stream_failure {
                return Ok(Box::pin(futures::stream::iter(vec![Err(
                    ClientError::Timeout {
                        phase: "stream_first_event",
                        timeout: std::time::Duration::from_secs(7),
                    },
                )])));
            }
            return Err(ClientError::Api {
                status: Some(403),
                code: Some(SECRET.into()),
                message: SECRET.into(),
                retry_after: None,
            });
        }
        let events = match call {
            0 => text_events_with_usage("seed", 100_000),
            2 => grow_tool_use_events("grow-after-failed-compact", 200_000),
            _ => panic!("no further provider request was authorized"),
        };
        Ok(Box::pin(futures::stream::iter(events.into_iter().map(Ok))))
    }
}

#[tokio::test]
async fn failed_pre_run_compaction_keeps_primary_diagnostic_until_later_request_block() {
    let calls = Arc::new(AtomicUsize::new(0));
    let manifest = MID_TURN_MANIFEST_TOML.replace(
        "compact_request_threshold = 100",
        "compact_threshold = 80000\ncompact_request_threshold = 150000",
    );
    let (mut worker, store) = make_worker_with_manifest_and_store(
        &manifest,
        DiagnosticClient {
            calls: calls.clone(),
            stream_failure: false,
        },
    )
    .await;
    worker.run_text("seed input").await.unwrap();
    let session = worker.session_id();
    let segment = worker.segment_id();
    let error = worker.run_text("continue").await.unwrap_err();
    assert_eq!(
        calls.load(Ordering::SeqCst),
        3,
        "a safe request may continue, but no compact retry or unsafe request"
    );
    assert_eq!(worker.segment_id(), segment);
    assert!(error.to_string().contains("cause=provider_api"), "{error}");
    assert!(error.to_string().contains("http_status=403"));

    // Read after service cleanup and owner drop, not from live Alerts or memory.
    drop(worker);
    let metrics = session_metrics::read_session_metrics(&store, session).unwrap();
    let finish = &metrics
        .iter()
        .find(|record| record.metric.name == "compact.finish")
        .unwrap()
        .metric;
    assert_eq!(finish.dimensions["failure_category"], "internal_worker");
    assert_eq!(finish.dimensions["failure_cause"], "provider_api");
    assert_eq!(finish.dimensions["http_status"], "403");
    assert_eq!(finish.dimensions["cleanup_failed"], "false");
    let entries = store.read_all(session, segment).unwrap();
    let terminal = entries
        .iter()
        .find_map(|entry| match entry {
            LogEntry::RunErrored {
                failure: Some(protocol::RunFailureKind::Compaction),
                message,
                ..
            } => Some(message),
            _ => None,
        })
        .expect("compaction terminal must remain readable in the parent");
    assert!(terminal.contains("cause=provider_api"));
    assert!(terminal.contains("http_status=403"));
    assert!(terminal.contains(finish.correlation_id.as_deref().unwrap()));
    assert!(!serde_json::to_string(&entries).unwrap().contains(SECRET));
    assert!(!error.to_string().contains(SECRET));
}

#[tokio::test]
async fn compactor_stream_timeout_survives_cleanup_in_manual_error_and_parent_metrics() {
    let (mut worker, store) = make_worker_with_manifest_and_store(
        &MANUAL_ONLY_MANIFEST_TOML.replace("[compaction]", "[compaction]\nworker_max_turns = 1"),
        DiagnosticClient {
            calls: Arc::new(AtomicUsize::new(0)),
            stream_failure: true,
        },
    )
    .await;
    worker.run_text("seed input").await.unwrap();
    let session = worker.session_id();
    let error = worker.manual_compact().await.unwrap_err();
    assert!(
        error.to_string().contains("cause=provider_timeout"),
        "{error}"
    );
    assert!(
        error
            .to_string()
            .contains("timeout_phase=stream_first_event")
    );
    assert!(error.to_string().contains("timeout_ms=7000"));
    drop(worker);
    let metrics = session_metrics::read_session_metrics(&store, session).unwrap();
    let finish = &metrics
        .iter()
        .find(|record| record.metric.name == "compact.finish")
        .unwrap()
        .metric;
    assert_eq!(finish.dimensions["failure_cause"], "provider_timeout");
    assert_eq!(finish.dimensions["timeout_ms"], "7000");
    assert_eq!(finish.dimensions["cleanup_failed"], "false");
}
