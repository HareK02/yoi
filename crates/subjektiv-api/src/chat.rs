//! Public text-only conversations. Stored messages are not Runtime delivery receipts.
use schemars::JsonSchema;
use serde::{Deserialize, Deserializer, Serialize};

pub const CHAT_MAX_TEXT_BYTES: usize = 16 * 1024;

/// Parses a presentation reference. Only the authorized storage boundary can
/// resolve it to the opaque Conversation ID.
pub fn chat_conversation_reference_number(value: &str) -> Option<i64> {
    let number: i64 = value.strip_prefix("C-")?.parse().ok()?;
    (number > 0 && format!("C-{number}") == value).then_some(number)
}
pub const CHAT_MAX_PAGE_LIMIT: u32 = 100;
pub const CHAT_DEFAULT_PAGE_LIMIT: u32 = 50;
/// Largest counter representable without loss by the JSON/browser contract.
pub const CHAT_MAX_COUNTER: u64 = 9_007_199_254_740_991;

pub(crate) fn bounded_counter<'de, D: Deserializer<'de>>(deserializer: D) -> Result<u64, D::Error> {
    let value = u64::deserialize(deserializer)?;
    if value > CHAT_MAX_COUNTER {
        return Err(serde::de::Error::custom(
            "chat counter exceeds the JSON safe-integer range",
        ));
    }
    Ok(value)
}

fn optional_bounded_counter<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<u64>, D::Error> {
    let value = Option::<u64>::deserialize(deserializer)?;
    if value.is_some_and(|value| value > CHAT_MAX_COUNTER) {
        return Err(serde::de::Error::custom(
            "chat counter exceeds the JSON safe-integer range",
        ));
    }
    Ok(value)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct ChatConversation {
    pub id: String,
    pub subject_id: String,
    pub participant_account_id: String,
    /// Latest user input in this conversation; empty conversations use null.
    #[serde(deserialize_with = "required_nullable_string")]
    #[schemars(required, schema_with = "nullable_string_schema")]
    pub last_user_message_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum ChatMessageSender {
    User { account_id: String },
    Subject { subject_id: String },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct ChatMessage {
    pub id: String,
    /// RFC3339 UTC milliseconds projected from the saved UUIDv7 identity's issuance time,
    /// not delivery or commit completion. Null when that identity has no representable time.
    #[serde(deserialize_with = "required_nullable_string")]
    #[schemars(required, schema_with = "nullable_string_schema")]
    pub created_at: Option<String>,
    pub conversation_id: String,
    #[serde(deserialize_with = "bounded_counter")]
    #[schemars(range(min = 0, max = 9_007_199_254_740_991_u64))]
    #[cfg_attr(feature = "typescript", ts(type = "number"))]
    pub sequence: u64,
    pub sender: ChatMessageSender,
    pub text: String,
    #[serde(deserialize_with = "required_nullable_string")]
    #[schemars(required, schema_with = "nullable_string_schema")]
    pub reply_to: Option<String>,
    /// Opaque related-work reference, not a grant or an attachment path.
    #[serde(deserialize_with = "required_nullable_string")]
    #[schemars(required, schema_with = "nullable_string_schema")]
    pub work_ref: Option<String>,
    pub operation_id: String,
    /// User messages refer to themselves; Subject messages pin the latest observed user input.
    #[serde(deserialize_with = "required_nullable_string")]
    #[schemars(required, schema_with = "nullable_string_schema")]
    pub last_user_message_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct ChatCreateConversationRequest {
    pub operation_id: String,
    pub subject_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct ChatUserMessageRequest {
    pub operation_id: String,
    pub text: String,
    pub reply_to: Option<String>,
    pub work_ref: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct ChatSendMessageRequest {
    pub conversation_id: String,
    pub operation_id: String,
    pub text: String,
    pub reply_to: Option<String>,
    pub work_ref: Option<String>,
    /// Observed user input, independent of the optional reply target. Empty conversations use null.
    #[serde(deserialize_with = "required_nullable_string")]
    #[schemars(required, schema_with = "nullable_string_schema")]
    pub expected_last_user_message_id: Option<String>,
}

// Nullable response fields remain required on the wire; omission is not an explicit null.
// For observed user identity, null specifically observes an empty conversation.
fn nullable_string_schema(generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
    generator.subschema_for::<Option<String>>()
}

fn required_nullable_string<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<String>, D::Error> {
    Option::<String>::deserialize(deserializer)
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct ChatMessagePageQuery {
    /// Exclusive newer cursor. With neither cursor, reads forward from the beginning.
    #[serde(default, deserialize_with = "optional_bounded_counter")]
    #[schemars(range(min = 0, max = 9_007_199_254_740_991_u64))]
    #[cfg_attr(feature = "typescript", ts(type = "number | null"))]
    pub after_sequence: Option<u64>,
    /// Exclusive older cursor, mutually exclusive with `after_sequence`.
    /// Reads the nearest older messages, still returned in ascending sequence order.
    #[serde(default, deserialize_with = "optional_bounded_counter")]
    #[schemars(range(min = 0, max = 9_007_199_254_740_991_u64))]
    #[cfg_attr(feature = "typescript", ts(type = "number | null"))]
    pub before_sequence: Option<u64>,
    pub limit: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct ChatMessagePage {
    pub conversation: ChatConversation,
    pub messages: Vec<ChatMessage>,
    /// More messages exist in the requested cursor direction.
    pub has_more: bool,
}

#[cfg(feature = "typescript")]
pub fn chat_api_typescript() -> String {
    use crate::{ChatDelivery, ChatReceiveResponse};
    use ts_rs::TS;

    let config = ts_rs::Config::default();
    let declarations = [
        ChatConversation::decl(&config),
        ChatSendMessageRequest::decl(&config),
        crate::ChatWorkerRequest::decl(&config),
        crate::ChatWorkerOperation::decl(&config),
        crate::ChatWorkerResponse::decl(&config),
        crate::MessagingSelector::decl(&config),
        crate::MessagingCommand::decl(&config),
        crate::MessagingRequest::decl(&config),
        crate::MessagingResult::decl(&config),
        crate::MessagingResponse::decl(&config),
        crate::MessagingEvent::decl(&config),
        crate::MessagingTermination::decl(&config),
        ChatMessageSender::decl(&config),
        ChatMessage::decl(&config),
        ChatCreateConversationRequest::decl(&config),
        ChatUserMessageRequest::decl(&config),
        ChatMessagePageQuery::decl(&config),
        ChatMessagePage::decl(&config),
        ChatDelivery::decl(&config),
        ChatReceiveResponse::decl(&config),
    ]
    .into_iter()
    .map(|declaration| format!("export {declaration}"))
    .collect::<Vec<_>>()
    .join("\n\n");
    format!(
        "// Generated from subjektiv-api. Do not edit by hand.\n// Regenerate: cargo run -q -p subjektiv-api --features typescript --example generate_chat_api_types > web/workspace/src/lib/generated/chat-api.ts\n\nexport const CHAT_LIMITS = {{ maxTextBytes: {CHAT_MAX_TEXT_BYTES}, maxPageLimit: {CHAT_MAX_PAGE_LIMIT}, maxCounter: {CHAT_MAX_COUNTER} }} as const;\n\n{declarations}\n{}\n",
        include_str!("messaging_validator_template.ts")
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[cfg(feature = "typescript")]
    #[test]
    fn generated_chat_browser_contract_is_current() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../web/workspace/src/lib/generated/chat-api.ts");
        let actual = std::fs::read_to_string(&path)
            .unwrap_or_else(|error| panic!("failed to read {}: {error}", path.display()));
        let normalize = |value: &str| {
            value
                .chars()
                .filter_map(|c| match c {
                    c if c.is_whitespace() => None,
                    ',' => Some(';'),
                    c => Some(c),
                })
                .collect::<String>()
                .replace(";}", "}")
        };
        assert_eq!(normalize(&actual), normalize(&chat_api_typescript()));
    }

    #[test]
    fn text_only_requests_reject_attachments_and_claimed_sender() {
        for field in ["attachments", "sender", "subject_id", "account_id"] {
            let mut input = json!({"operation_id":"op", "text":"hello"});
            input[field] = json!([]);
            assert!(serde_json::from_value::<ChatUserMessageRequest>(input).is_err());
        }
        for field in ["attachments", "sender", "subject_id", "account_id"] {
            let mut send = json!({"conversation_id":"c", "operation_id":"op", "text":"hello", "expected_last_user_message_id":null});
            send[field] = json!([]);
            assert!(serde_json::from_value::<ChatSendMessageRequest>(send).is_err());
        }
        assert!(
            serde_json::from_value::<ChatCreateConversationRequest>(
                json!({"operation_id":"op", "subject_id":"s", "participant_account_id":"forged"})
            )
            .is_err()
        );
    }

    #[test]
    fn callers_cannot_claim_saved_message_identity_or_creation_time() {
        for (field, value) in [
            ("id", "01890f3e-8a7b-7abc-8def-0123456789ab"),
            ("created_at", "2023-07-01T02:18:24.251Z"),
        ] {
            let mut input = json!({"operation_id":"op", "text":"hello"});
            input[field] = json!(value);
            assert!(serde_json::from_value::<ChatUserMessageRequest>(input).is_err());
            let mut send = json!({"conversation_id":"c", "operation_id":"op", "text":"hello", "expected_last_user_message_id":null});
            send[field] = json!(value);
            assert!(serde_json::from_value::<ChatSendMessageRequest>(send).is_err());
        }
    }

    #[test]
    fn browser_counters_reject_lossy_json_and_schema_keeps_numeric_bounds() {
        for field in ["after_sequence", "before_sequence"] {
            for invalid in [json!(-1), json!(1.5), json!(CHAT_MAX_COUNTER + 1)] {
                assert!(
                    serde_json::from_value::<ChatMessagePageQuery>(json!({field:invalid})).is_err()
                );
            }
            let query: ChatMessagePageQuery =
                serde_json::from_value(json!({field:CHAT_MAX_COUNTER})).unwrap();
            assert!(crate::valid_chat_query(&query));
        }
        let query_schema =
            serde_json::to_value(schemars::schema_for!(ChatMessagePageQuery)).unwrap();
        assert_eq!(
            query_schema["properties"]["before_sequence"]["maximum"],
            json!(CHAT_MAX_COUNTER)
        );
        let schema = serde_json::to_value(schemars::schema_for!(ChatMessage)).unwrap();
        assert_eq!(
            schema["properties"]["sequence"]["maximum"],
            json!(CHAT_MAX_COUNTER)
        );
        assert_eq!(schema["additionalProperties"], json!(false));
    }

    #[test]
    fn observed_user_identity_is_nullable_text_not_a_number() {
        assert!(
            serde_json::from_value::<ChatSendMessageRequest>(
                json!({"conversation_id":"c", "operation_id":"op", "text":"answer"})
            )
            .is_err()
        );
        for baseline in [serde_json::Value::Null, json!("user-message-id")] {
            let value = json!({"conversation_id":"c", "operation_id":"op", "text":"answer", "expected_last_user_message_id":baseline});
            let request: ChatSendMessageRequest = serde_json::from_value(value.clone()).unwrap();
            assert_eq!(
                serde_json::to_value(request).unwrap()["expected_last_user_message_id"],
                baseline
            );
        }
        assert!(serde_json::from_value::<ChatSendMessageRequest>(json!({"conversation_id":"c", "operation_id":"op", "text":"answer", "expected_last_user_message_id":1})).is_err());
        let mut message = json!({"id":"m", "created_at":null, "conversation_id":"c", "sequence":CHAT_MAX_COUNTER, "sender":{"kind":"subject","subject_id":"s"}, "text":"answer", "reply_to":null,"work_ref":null,"operation_id":"op", "last_user_message_id":null});
        assert!(serde_json::from_value::<ChatMessage>(message.clone()).is_ok());
        message["sequence"] = json!(CHAT_MAX_COUNTER + 1);
        assert!(serde_json::from_value::<ChatMessage>(message).is_err());
        for baseline in [serde_json::Value::Null, json!("user-message-id")] {
            let conversation: ChatConversation = serde_json::from_value(json!({"id":"c", "subject_id":"s", "participant_account_id":"a", "last_user_message_id":baseline})).unwrap();
            assert_eq!(
                serde_json::to_value(conversation).unwrap()["last_user_message_id"],
                baseline
            );
        }
    }

    #[test]
    fn sender_boundary_rejects_extra_fields_and_unknown_kinds() {
        assert!(
            serde_json::from_value::<ChatMessageSender>(
                json!({"kind":"user","account_id":"a","subject_id":"s"})
            )
            .is_err()
        );
        assert!(
            serde_json::from_value::<ChatMessageSender>(json!({"kind":"worker","account_id":"a"}))
                .is_err()
        );
        let sender = ChatMessageSender::Subject {
            subject_id: "s".into(),
        };
        assert_eq!(
            serde_json::to_value(sender).unwrap(),
            json!({"kind":"subject","subject_id":"s"})
        );
    }
}
