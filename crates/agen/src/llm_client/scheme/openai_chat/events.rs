//! OpenAI SSE event parsing.

use crate::llm_client::{
    ClientError,
    event::{Event, StopReason, UsageEvent},
};
use serde::Deserialize;

use super::OpenAIScheme;

/// OpenAI Streaming Chat Response Chunk
#[allow(dead_code)]
#[derive(Debug, Deserialize)]
pub(crate) struct ChatCompletionChunk {
    pub id: String,
    pub object: String,
    pub created: u64,
    pub model: String,
    pub choices: Vec<ChunkChoice>,
    pub usage: Option<ChunkUsage>,
}

#[allow(dead_code)]
#[derive(Debug, Deserialize)]
pub(crate) struct ChunkChoice {
    pub index: usize,
    pub delta: ChunkDelta,
    pub finish_reason: Option<String>,
}

#[allow(dead_code)]
#[derive(Debug, Deserialize)]
pub(crate) struct ChunkDelta {
    pub role: Option<String>,
    pub content: Option<String>,
    pub reasoning_content: Option<String>,
    pub tool_calls: Option<Vec<ChunkToolCall>>,
}

#[allow(dead_code)]
#[derive(Debug, Deserialize)]
pub(crate) struct ChunkToolCall {
    pub index: usize,
    pub id: Option<String>,
    #[serde(rename = "type")]
    pub call_type: Option<String>,
    pub function: Option<ChunkFunction>,
}

#[allow(dead_code)]
#[derive(Debug, Deserialize)]
pub(crate) struct ChunkFunction {
    pub name: Option<String>,
    pub arguments: Option<String>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct ChunkUsage {
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    pub total_tokens: u64,
}

impl OpenAIScheme {
    /// Decode an isolated chunk. Streaming callers must use `Scheme::parse_sse`
    /// so response-local call indices survive across chunks.
    pub fn parse_event(&self, data: &str) -> Result<Option<Vec<Event>>, ClientError> {
        self.parse_event_with_state(data, &mut Default::default())
    }

    pub(super) fn parse_event_with_state(
        &self,
        data: &str,
        state: &mut super::scheme_impl::OpenAIStreamState,
    ) -> Result<Option<Vec<Event>>, ClientError> {
        if data == "[DONE]" {
            return Ok(None);
        }

        let chunk: ChatCompletionChunk =
            serde_json::from_str(data).map_err(|e| ClientError::Api {
                status: None,
                code: Some("parse_error".to_string()),
                message: format!("Failed to parse SSE data: {} -> {}", e, data),
                retry_after: None,
            })?;

        let mut events = Vec::new();

        // Usage handling
        if let Some(usage) = chunk.usage {
            events.push(Event::Usage(UsageEvent {
                input_tokens: Some(usage.prompt_tokens),
                output_tokens: Some(usage.completion_tokens),
                total_tokens: Some(usage.total_tokens),
                cache_read_input_tokens: None,
                cache_creation_input_tokens: None,
            }));
        }

        for choice in chunk.choices {
            if state.finished_choices.contains(&choice.index) {
                continue;
            }
            if self.reasoning_content {
                if let Some(text) = choice
                    .delta
                    .reasoning_content
                    .filter(|text| !text.is_empty())
                {
                    events.push(Event::BlockDelta(crate::llm_client::event::BlockDelta {
                        index: choice.index,
                        delta: crate::llm_client::event::DeltaContent::Thinking(text),
                    }));
                }
            }
            // Text Content Delta
            if let Some(content) = choice.delta.content {
                // Emit only deltas because the OpenAI API sends no BlockStart.
                // The Timeline layer handles implicit BlockStart.
                events.push(Event::text_delta(choice.index, content));
            }

            // Tool Call Delta
            if let Some(tool_calls) = choice.delta.tool_calls {
                for tool_call in tool_calls {
                    // Start of tool call (has ID)
                    if let Some(id) = tool_call.id {
                        state
                            .tools
                            .entry(choice.index)
                            .or_default()
                            .insert(tool_call.index);
                        let name = tool_call
                            .function
                            .as_ref()
                            .and_then(|f| f.name.clone())
                            .unwrap_or_default();
                        events.push(Event::tool_use_start(tool_call.index, id, name));
                    }

                    // Arguments delta
                    if let Some(function) = tool_call.function {
                        if let Some(args) = function.arguments {
                            if !args.is_empty() {
                                events.push(Event::tool_input_delta(tool_call.index, args));
                            }
                        }
                    }
                }
            }

            // Finish Reason
            if let Some(finish_reason) = choice.finish_reason {
                let stop_reason = match finish_reason.as_str() {
                    "stop" => Some(StopReason::EndTurn),
                    "length" => Some(StopReason::MaxTokens),
                    "tool_calls" | "function_call" => Some(StopReason::ToolUse),
                    _ => Some(StopReason::EndTurn),
                };

                let is_tool_finish =
                    finish_reason == "tool_calls" || finish_reason == "function_call";

                state.finished_choices.insert(choice.index);
                let tools = state.tools.remove(&choice.index).unwrap_or_default();
                if is_tool_finish {
                    // Chat confirms all calls together at the choice's tool finish,
                    // not when an argument happens to parse or the transport ends.
                    // Capability remains ResponseComplete: Engine still runs the
                    // whole-response policy gate before dispatching these calls.
                    events.extend(tools.into_iter().map(Event::tool_use_stop));
                } else {
                    // Text ended.
                    events.push(Event::text_block_stop(choice.index, stop_reason));
                }
            }
        }

        if events.is_empty() {
            Ok(None)
        } else {
            Ok(Some(events))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm_client::event::DeltaContent;

    #[test]
    fn reasoning_content_is_opt_in_and_closes_before_tools() {
        use crate::llm_client::{event::BlockType, scheme::Scheme};
        let data = r#"{"id":"synthetic","object":"chat.completion.chunk","created":0,"model":"model","choices":[{"index":0,"delta":{"reasoning_content":"plan"},"finish_reason":null}]}"#;
        assert!(OpenAIScheme::new().parse_event(data).unwrap().is_none());
        let scheme = OpenAIScheme::new().with_reasoning_content(true);
        let mut state = Default::default();
        let events = scheme.parse_sse("", data, &mut state).unwrap();
        assert!(
            matches!(&events[0], Event::BlockDelta(d) if matches!(&d.delta, DeltaContent::Thinking(t) if t == "plan"))
        );
        let tool = r#"{"id":"synthetic","object":"chat.completion.chunk","created":0,"model":"model","choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"c1","function":{"name":"lookup","arguments":"{}"}}]},"finish_reason":null}]}"#;
        let events = scheme.parse_sse("", tool, &mut state).unwrap();
        assert!(matches!(&events[0], Event::BlockStop(s) if s.block_type == BlockType::Thinking));
        assert!(matches!(&events[1], Event::BlockStart(s) if s.block_type == BlockType::ToolUse));
        assert!(
            scheme
                .parse_sse("", "[DONE]", &mut state)
                .unwrap()
                .is_empty()
        );
        let mut state = Default::default();
        scheme.parse_sse("", data, &mut state).unwrap();
        assert!(
            matches!(&scheme.parse_sse("", "[DONE]", &mut state).unwrap()[0], Event::BlockStop(s) if s.block_type == BlockType::Thinking)
        );
    }

    #[test]
    fn test_parse_text_delta() {
        let scheme = OpenAIScheme::new();
        let data = r#"{"id":"chatcmpl-123","object":"chat.completion.chunk","created":1694268190,"model":"gpt-4o","choices":[{"index":0,"delta":{"content":"Hello"},"finish_reason":null}]}"#;

        let events = scheme.parse_event(data).unwrap().unwrap();
        // Deltas only, since OpenAI does not emit BlockStart.
        assert_eq!(events.len(), 1);

        if let Event::BlockDelta(delta) = &events[0] {
            assert_eq!(delta.index, 0);
            if let DeltaContent::Text(text) = &delta.delta {
                assert_eq!(text, "Hello");
            } else {
                panic!("Expected text delta");
            }
        } else {
            panic!("Expected BlockDelta");
        }
    }

    #[test]
    fn test_parse_tool_call() {
        let scheme = OpenAIScheme::new();
        // Start of tool call
        let data_start = r#"{"id":"chatcmpl-123","object":"chat.completion.chunk","created":1694268190,"model":"gpt-4o","choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"call_abc","type":"function","function":{"name":"get_weather","arguments":""}}]},"finish_reason":null}]}"#;

        let events = scheme.parse_event(data_start).unwrap().unwrap();
        assert_eq!(events.len(), 1);
        if let Event::BlockStart(start) = &events[0] {
            assert_eq!(start.index, 0);
            if let crate::llm_client::event::BlockMetadata::ToolUse { id, name } = &start.metadata {
                assert_eq!(id, "call_abc");
                assert_eq!(name, "get_weather");
            } else {
                panic!("Expected ToolUse metadata");
            }
        }

        // Tool arguments delta
        let data_arg = r#"{"id":"chatcmpl-123","object":"chat.completion.chunk","created":1694268190,"model":"gpt-4o","choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"function":{"arguments":"{}}"}}]},"finish_reason":null}]}"#;
        let events = scheme.parse_event(data_arg).unwrap().unwrap();
        assert_eq!(events.len(), 1);
        if let Event::BlockDelta(delta) = &events[0] {
            if let DeltaContent::InputJson(json) = &delta.delta {
                assert_eq!(json, "{}}");
            } else {
                panic!("Expected input json delta");
            }
        }
    }
}
