//! `impl Scheme for OpenAIScheme`

use serde_json::Value;

use crate::llm_client::{
    ClientError,
    auth::AuthRequirement,
    capability::ModelCapability,
    client::ConfigWarning,
    event::{BlockStop, BlockType, DeltaContent, Event},
    scheme::Scheme,
    types::{Request, RequestConfig},
};

use super::OpenAIScheme;

/// Request-local completion and reasoning scopes.
#[derive(Default)]
pub struct OpenAIStreamState {
    thinking: std::collections::BTreeSet<usize>,
    pub(super) tools: std::collections::BTreeMap<usize, std::collections::BTreeSet<usize>>,
    pub(super) finished_choices: std::collections::BTreeSet<usize>,
    done: bool,
}

fn thinking_stop(index: usize) -> Event {
    Event::BlockStop(BlockStop {
        index,
        block_type: BlockType::Thinking,
        stop_reason: None,
        reasoning: Some(Default::default()),
    })
}

impl Scheme for OpenAIScheme {
    type State = OpenAIStreamState;

    fn default_base_url(&self) -> &'static str {
        "https://api.openai.com"
    }

    fn path(&self, _model_id: &str) -> String {
        "/v1/chat/completions".to_string()
    }

    fn required_auth(&self) -> AuthRequirement {
        AuthRequirement::Bearer
    }

    fn build_request_body(
        &self,
        model_id: &str,
        request: &Request,
        capability: &ModelCapability,
    ) -> Value {
        let req = self.build_request(model_id, request, capability);
        serde_json::to_value(&req).expect("OpenAIRequest is always serialisable")
    }

    fn parse_sse(
        &self,
        _event_type: &str,
        data: &str,
        state: &mut Self::State,
    ) -> Result<Vec<Event>, ClientError> {
        if state.done {
            return Ok(Vec::new());
        }
        // DONE ends the transport, but cannot prove that unfinished calls completed.
        if data.trim() == "[DONE]" {
            state.done = true;
            state.tools.clear();
            return Ok(std::mem::take(&mut state.thinking)
                .into_iter()
                .map(thinking_stop)
                .collect());
        }
        let events = self
            .parse_event_with_state(data, state)?
            .unwrap_or_default();
        if !self.reasoning_content {
            return Ok(events);
        }
        let mut output = Vec::new();
        for event in events {
            if let Event::BlockDelta(delta) = &event {
                if matches!(delta.delta, DeltaContent::Thinking(_)) {
                    state.thinking.insert(delta.index);
                } else {
                    output.extend(
                        std::mem::take(&mut state.thinking)
                            .into_iter()
                            .map(thinking_stop),
                    );
                }
            } else if matches!(event, Event::BlockStart(_) | Event::BlockStop(_)) {
                output.extend(
                    std::mem::take(&mut state.thinking)
                        .into_iter()
                        .map(thinking_stop),
                );
            }
            output.push(event);
        }
        Ok(output)
    }

    fn preserves_unsigned_reasoning(
        &self,
        has_summary: bool,
        _capability: &ModelCapability,
    ) -> bool {
        !has_summary
    }

    fn default_capability(&self) -> ModelCapability {
        super::capability::default_capability()
    }

    fn validate_config(&self, config: &RequestConfig) -> Vec<ConfigWarning> {
        let mut warnings = Vec::new();
        // The OpenAI Chat Completions API does not accept top_k.
        if config.top_k.is_some() {
            warnings.push(ConfigWarning::unsupported("top_k", "OpenAI Chat"));
        }
        warnings
    }
}
