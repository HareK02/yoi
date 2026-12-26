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
            // Text Content Delta. Empty content is not a delta: reasoning
            // chunks on compatible endpoints carry `content: ""`, and
            // emitting it would close and reopen the thinking block on
            // every streamed fragment.
            if let Some(content) = choice.delta.content.filter(|text| !text.is_empty()) {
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
                        if let Some(completed) = state.completed_tools.get_mut(&choice.index) {
                            completed.remove(&tool_call.index);
                        }
                        let name = tool_call
                            .function
                            .as_ref()
                            .and_then(|f| f.name.clone())
                            .unwrap_or_default();
                        events.push(Event::tool_use_start(tool_call.index, id, name));
                    }

                    // Arguments delta. Fragments for a call that already
                    // completed are dropped: its value is closed, so
                    // trailing fragments cannot extend it. Bracket scans
                    // only track started calls.
                    if let Some(function) = tool_call.function {
                        if let Some(args) = function.arguments {
                            let already_completed = state
                                .completed_tools
                                .get(&choice.index)
                                .is_some_and(|done| done.contains(&tool_call.index));
                            let is_open = state
                                .tools
                                .get(&choice.index)
                                .is_some_and(|open| open.contains(&tool_call.index));
                            if !already_completed && !args.is_empty() {
                                let completes_call = is_open
                                    && state
                                        .tool_argument_scans
                                        .entry((choice.index, tool_call.index))
                                        .or_default()
                                        .feed(&args);
                                events.push(Event::tool_input_delta(tool_call.index, args));
                                if completes_call {
                                    state
                                        .tools
                                        .get_mut(&choice.index)
                                        .expect("completing call is open")
                                        .remove(&tool_call.index);
                                    state
                                        .tool_argument_scans
                                        .remove(&(choice.index, tool_call.index));
                                    state
                                        .completed_tools
                                        .entry(choice.index)
                                        .or_default()
                                        .insert(tool_call.index);
                                    events.push(Event::tool_use_stop(tool_call.index));
                                }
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

                // Some compatible providers end a tool-calling turn with
                // `stop` (or another non-truncating reason) instead of
                // `tool_calls`. The started calls, not the finish string,
                // decide the close; only truncating finishes leave a call
                // unproven and therefore unclosed.
                let truncated = matches!(finish_reason.as_str(), "length" | "content_filter");

                state.finished_choices.insert(choice.index);
                let tools = state.tools.remove(&choice.index).unwrap_or_default();
                state.completed_tools.remove(&choice.index);
                state
                    .tool_argument_scans
                    .retain(|(finished_choice, _), _| *finished_choice != choice.index);
                if !truncated && !tools.is_empty() {
                    // Chat confirms calls together at the choice's finish,
                    // not when an argument happens to parse.
                    // Capability remains ResponseComplete: Engine still runs the
                    // whole-response policy gate before dispatching these calls.
                    events.extend(tools.into_iter().map(Event::tool_use_stop));
                } else {
                    // Text ended (or a truncated call was discarded).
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
    fn empty_content_delta_does_not_close_thinking_block() {
        use crate::llm_client::{event::BlockType, scheme::Scheme};

        let scheme = OpenAIScheme::new().with_reasoning_content(true);
        let mut state = Default::default();
        let mut events = Vec::new();
        for data in [
            r#"{"id":"synthetic","object":"chat.completion.chunk","created":0,"model":"model","choices":[{"index":0,"delta":{"reasoning_content":"plan ","content":""},"finish_reason":null}]}"#,
            r#"{"id":"synthetic","object":"chat.completion.chunk","created":0,"model":"model","choices":[{"index":0,"delta":{"reasoning_content":"first","content":""},"finish_reason":null}]}"#,
            r#"{"id":"synthetic","object":"chat.completion.chunk","created":0,"model":"model","choices":[{"index":0,"delta":{"content":"Checking"},"finish_reason":null}]}"#,
        ] {
            events.extend(scheme.parse_sse("", data, &mut state).unwrap());
        }

        let thinking_stops = events
            .iter()
            .filter(
                |event| matches!(event, Event::BlockStop(s) if s.block_type == BlockType::Thinking),
            )
            .count();
        assert_eq!(thinking_stops, 1);
        assert!(matches!(
            &events[2],
            Event::BlockStop(s) if s.block_type == BlockType::Thinking
        ));
        assert!(matches!(
            &events[3],
            Event::BlockDelta(d) if matches!(&d.delta, DeltaContent::Text(t) if t == "Checking")
        ));
    }

    #[test]
    fn interleaved_tool_fragments_do_not_close_previous_call() {
        use crate::llm_client::{event::BlockType, scheme::Scheme};

        // Providers may interleave fragments by index: the start of index 1
        // does not prove index 0 is complete, because index 0 fragments can
        // still follow. Both calls close only at the choice finish.
        let scheme = OpenAIScheme::new();
        let mut state = Default::default();
        let mut events = Vec::new();
        for data in [
            r#"{"id":"synthetic","object":"chat.completion.chunk","created":0,"model":"model","choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"c0","type":"function","function":{"name":"first","arguments":"{"}},{"index":1,"id":"c1","type":"function","function":{"name":"second","arguments":"{"}}]},"finish_reason":null}]}"#,
            r#"{"id":"synthetic","object":"chat.completion.chunk","created":0,"model":"model","choices":[{"index":0,"delta":{"tool_calls":[{"index":1,"function":{"arguments":"\"b\":2}"}},{"index":0,"function":{"arguments":"\"a\":1}"}}]},"finish_reason":null}]}"#,
            r#"{"id":"synthetic","object":"chat.completion.chunk","created":0,"model":"model","choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]}"#,
        ] {
            events.extend(scheme.parse_sse("", data, &mut state).unwrap());
        }

        let tool_stops: Vec<usize> = events
            .iter()
            .filter_map(|event| match event {
                Event::BlockStop(stop) if stop.block_type == BlockType::ToolUse => Some(stop.index),
                _ => None,
            })
            .collect();
        // Each call stops when its own bracket closes: index 1's closing
        // fragment arrives before index 0's in the second chunk.
        assert_eq!(tool_stops, [1, 0]);
        let stop0_pos = events.iter().position(|event| {
            matches!(event, Event::BlockStop(s) if s.block_type == BlockType::ToolUse && s.index == 0)
        });
        let start1_pos = events
            .iter()
            .position(|event| matches!(event, Event::BlockStart(s) if s.index == 1));
        assert!(start1_pos < stop0_pos);
    }

    #[test]
    fn stop_finish_closes_started_tools_but_length_finish_discards_them() {
        use crate::llm_client::{event::BlockType, scheme::Scheme};

        // Arguments stay open (no closing bracket), so only the finish
        // handling below can complete or discard the call.
        let tool_chunk = r#"{"id":"synthetic","object":"chat.completion.chunk","created":0,"model":"model","choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"c0","type":"function","function":{"name":"lookup","arguments":"{"}}]},"finish_reason":null}]}"#;
        let finish = |reason: &str| {
            format!(
                r#"{{"id":"synthetic","object":"chat.completion.chunk","created":0,"model":"model","choices":[{{"index":0,"delta":{{}},"finish_reason":"{reason}"}}]}}"#
            )
        };
        let tool_stops = |events: &Vec<Event>| {
            events
                .iter()
                .filter(|event| {
                    matches!(event, Event::BlockStop(s) if s.block_type == BlockType::ToolUse)
                })
                .count()
        };

        let scheme = OpenAIScheme::new();
        let mut state = Default::default();
        let mut events = scheme.parse_sse("", tool_chunk, &mut state).unwrap();
        events.extend(scheme.parse_sse("", &finish("stop"), &mut state).unwrap());
        assert_eq!(tool_stops(&events), 1, "stop finish closes started calls");

        let mut state = Default::default();
        let mut events = scheme.parse_sse("", tool_chunk, &mut state).unwrap();
        events.extend(scheme.parse_sse("", &finish("length"), &mut state).unwrap());
        assert_eq!(
            tool_stops(&events),
            0,
            "length finish leaves truncated calls unclosed"
        );
    }

    #[test]
    fn done_marker_without_finish_discards_open_tool_call() {
        use crate::llm_client::{event::BlockType, scheme::Scheme};

        // Arguments never close, so [DONE] alone cannot prove the call
        // complete; the open call is discarded instead of finalized.
        let scheme = OpenAIScheme::new();
        let mut state = Default::default();
        let tool_chunk = r#"{"id":"synthetic","object":"chat.completion.chunk","created":0,"model":"model","choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"c0","type":"function","function":{"name":"lookup","arguments":"{"}}]},"finish_reason":null}]}"#;
        scheme.parse_sse("", tool_chunk, &mut state).unwrap();
        let events = scheme.parse_sse("", "[DONE]", &mut state).unwrap();
        assert!(!events.iter().any(|event| {
            matches!(event, Event::BlockStop(s) if s.block_type == BlockType::ToolUse)
        }));
    }

    #[test]
    fn closing_bracket_completes_tool_call_before_finish() {
        use crate::llm_client::{event::BlockType, scheme::Scheme};

        let scheme = OpenAIScheme::new();
        let mut state = Default::default();
        let chunk = |arguments: &str| {
            serde_json::json!({
                "id": "synthetic",
                "object": "chat.completion.chunk",
                "created": 0,
                "model": "model",
                "choices": [{
                    "index": 0,
                    "delta": {"tool_calls": [{
                        "index": 0,
                        "id": "c0",
                        "type": "function",
                        "function": {"name": "lookup", "arguments": arguments},
                    }]},
                    "finish_reason": null,
                }],
            })
            .to_string()
        };
        let tool_stops = |events: &Vec<Event>| {
            events
                .iter()
                .filter(|event| {
                    matches!(event, Event::BlockStop(s) if s.block_type == BlockType::ToolUse)
                })
                .count()
        };

        // The brace inside the string value does not close the object.
        let mut events = scheme
            .parse_sse("", &chunk("{\"q\":\"}"), &mut state)
            .unwrap();
        assert_eq!(tool_stops(&events), 0);
        // Nested brackets and arrays close only at the final brace.
        events.extend(
            scheme
                .parse_sse("", &chunk("\",\"a\":[1,{\"b\":2}]}"), &mut state)
                .unwrap(),
        );
        assert_eq!(tool_stops(&events), 1);

        let finish = r#"{"id":"synthetic","object":"chat.completion.chunk","created":0,"model":"model","choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]}"#;
        let finish_events = scheme.parse_sse("", finish, &mut state).unwrap();
        assert_eq!(tool_stops(&finish_events), 0, "no duplicate stop at finish");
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
