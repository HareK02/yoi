//! Connects production spawn/reconstruction, Worker Tool registration, WebTools and the
//! Host authorizer. Only the LLM is scripted. Authorization success stops at the existing
//! missing-provider-key/private-address guards; no provider credentials or traffic are used.
use super::*;

#[derive(Clone, Default)]
struct WebModel {
    calls: Arc<AtomicUsize>,
    requests: Arc<Mutex<Vec<Request>>>,
}

#[async_trait]
impl LlmClient for WebModel {
    fn clone_boxed(&self) -> Box<dyn LlmClient> {
        Box::new(self.clone())
    }

    async fn stream(
        &self,
        request: Request,
    ) -> Result<Pin<Box<dyn Stream<Item = Result<LlmEvent, ClientError>> + Send>>, ClientError>
    {
        self.requests.lock().unwrap().push(request);
        let call = self.calls.fetch_add(1, Ordering::SeqCst);
        let mut events = Vec::new();
        if call % 2 == 0 {
            for (index, name, input) in [
                (
                    0,
                    "WebSearch",
                    r#"{"query":"network authorization regression"}"#,
                ),
                (1, "WebFetch", r#"{"url":"http://127.0.0.1:9/page"}"#),
            ] {
                events.extend([
                    LlmEvent::tool_use_start(index, format!("web-{call}-{index}"), name),
                    LlmEvent::tool_input_delta(index, input),
                    LlmEvent::tool_use_stop(index),
                ]);
            }
        } else {
            events.extend([
                LlmEvent::text_block_start(0),
                LlmEvent::text_delta(0, "web checks complete"),
                LlmEvent::text_block_stop(0, None),
            ]);
        }
        events.push(LlmEvent::Status(StatusEvent {
            status: ResponseStatus::Completed,
        }));
        Ok(Box::pin(futures::stream::iter(events.into_iter().map(Ok))))
    }
}

fn assert_web_results(model: &WebModel, call: usize, expected: &[String]) {
    let requests = model.requests.lock().unwrap();
    let items = serde_json::to_value(&requests[call].items).unwrap();
    let results: Vec<_> = items
        .as_array()
        .unwrap()
        .iter()
        .filter(|item| {
            item["type"] == "tool_result"
                && item["call_id"]
                    .as_str()
                    .unwrap()
                    .starts_with(&format!("web-{}-", call - 1))
        })
        .map(|item| item["summary"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(results, expected);
}

#[tokio::test]
async fn standalone_web_authority_survives_spawn_and_retained_child_reconstruction() {
    tokio::time::timeout(TEST_TIMEOUT, async {
        let mut fixture = PersistenceFixture::new();
        fixture.manifest.feature.web.enabled = true;
        fixture.manifest.feature.drive.enabled = true;
        fixture.manifest.web = Some(manifest::WebConfig {
            enabled: Some(true),
            search: Some(manifest::WebSearchConfig {
                provider: Some(manifest::WebSearchProvider::Brave),
                base_url: Some("http://127.0.0.1:9/search".into()),
                timeout_secs: Some(1),
                ..Default::default()
            }),
            fetch: Some(manifest::WebFetchConfig {
                timeout_secs: Some(1),
                ..Default::default()
            }),
            ..Default::default()
        });
        let context = crate::worker::WorkerWorkspaceContext::local_filesystem(None);
        let web = tools::WebTools::new(fixture.manifest.web.clone()).with_authorizer(Arc::new(
            crate::feature::builtin::web::WorkspaceWebAuthorizer(context.client_handle()),
        ));
        let mut expected = Vec::new();
        for (definition, input) in [
            (
                tools::web_search_tool(web.clone()),
                r#"{"query":"network authorization regression"}"#,
            ),
            (
                tools::web_fetch_tool(web),
                r#"{"url":"http://127.0.0.1:9/page"}"#,
            ),
        ] {
            let (_, tool) = definition();
            expected.push(
                tool.execute(input, Default::default())
                    .await
                    .unwrap_err()
                    .to_string(),
            );
        }
        assert!(expected[0].contains("web.search.api_key_secret"));
        assert!(expected[1].contains("blocked forbidden address"));
        let model = WebModel::default();
        let parent = fixture.open();
        let mut parent = ParentGeneration {
            tool: parent.tool.with_internal_client(Box::new(model.clone())),
            registry: parent.registry,
            persistence: parent.persistence,
        };
        // Use the explicit Standalone Host context, not a fabricated Workspace identity.
        parent.tool.workspace_context = context;
        parent.spawn("standalone-web", false).await.unwrap();
        idle(&parent).await;
        let before = committed(&parent);
        parent.shutdown().await;

        let parent = fixture.open();
        let parent = ParentGeneration {
            tool: parent.tool.with_internal_client(Box::new(model.clone())),
            registry: parent.registry,
            persistence: parent.persistence,
        };
        parent.tool.restore_children().await.unwrap();
        idle(&parent).await;
        assert_eq!(committed(&parent), before);
        let record = parent.registry.get_internal("child").unwrap();
        assert!(
            !record
                .installed_tools
                .iter()
                .any(|name| name.starts_with("Drive"))
        );
        record.session.send(CONTINUATION).await.unwrap();
        drop(record);
        idle(&parent).await;
        assert_web_results(&model, 1, &expected);
        assert_web_results(&model, 3, &expected);
        let after = committed(&parent);
        assert_eq!(after.child_id, before.child_id);
        assert_eq!(after.session_id, before.session_id);
        parent.shutdown().await;
    })
    .await
    .expect("Standalone spawn/restore Web checks must finish");
}
