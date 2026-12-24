use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ConfigResponse {
    Listed {
        settings: Vec<ConfigDescriptor>,
    },
    Value {
        state: ConfigState,
    },
    Rejected {
        code: ConfigErrorCode,
        message: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum ConfigErrorCode {
    UnknownKey,
    ReadOnly,
    InvalidValue,
    Conflict,
    RequestConflict,
    PersistenceFailed,
    Unavailable,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
pub struct ConfigDescriptor {
    pub key: String,
    pub owner: String,
    #[cfg_attr(feature = "typescript", ts(type = "unknown"))]
    pub value_schema: serde_json::Value,
    pub writable: bool,
    pub apply_at: ConfigApplyAt,
    pub choices: Vec<ConfigChoice>,
    /// Owner-defined public metadata about this setting. For `core.model`
    /// this carries per-provider model-list refresh states under
    /// `model_lists`. It is not part of any setting value, and stays absent
    /// for settings that publish no metadata.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional, type = "unknown"))]
    pub metadata: Option<serde_json::Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
pub struct ConfigChoice {
    pub label: String,
    #[cfg_attr(feature = "typescript", ts(type = "unknown"))]
    pub value: serde_json::Value,
    /// Owner-defined public constraints on this choice (not part of its value).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional, type = "unknown"))]
    pub metadata: Option<serde_json::Value>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum ConfigApplyAt {
    Immediate,
    RunBoundary,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
pub struct ConfigState {
    pub key: String,
    // Per-key ordering of accepted selections and successful applications, owned
    // by the Session checkpoint. Not a model-use count or an authority token.
    // Failures retain the selection's sequence; equal sequences can differ in
    // failure detail. Clients reconcile receipts with Get, never as fresh state.
    pub state_sequence: u64,
    #[cfg_attr(feature = "typescript", ts(type = "unknown"))]
    pub effective: serde_json::Value,
    #[cfg_attr(feature = "typescript", ts(type = "unknown | null"))]
    pub pending: Option<serde_json::Value>,
    pub failure: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Event, Method, SessionSnapshotEntryData};
    use serde_json::{Value, json};

    #[test]
    fn settings_methods_use_shared_key_value_wire_and_require_cas() {
        for (method, params) in [
            ("config_list", json!({"request_id":"list"})),
            (
                "config_get",
                json!({"request_id":"read","key":"feature.fixture"}),
            ),
            (
                "config_set",
                json!({"request_id":"write","key":"feature.fixture","value":{"enabled":true,"count":2,"items":[null,"value"]},"expected_state_sequence":7}),
            ),
            ("model_list_refresh", json!({"request_id":"refresh"})),
        ] {
            let wire = json!({"method":method,"params":params});
            let decoded: Method = serde_json::from_value(wire.clone()).unwrap();
            assert_eq!(serde_json::to_value(decoded).unwrap(), wire);
        }
        for params in [
            json!({"request_id":"write","key":"core.model","value":"catalog/model"}),
            json!({"request_id":"write","key":"core.model","value":"catalog/model","expected_state_sequence":-1}),
            json!({"request_id":"write","key":"core.model","value":"catalog/model","expected_state_sequence":0,"source":{"kind":"account","account_id":"forged"}}),
        ] {
            assert!(
                serde_json::from_value::<Method>(json!({"method":"config_set","params":params}))
                    .is_err()
            );
        }
    }

    #[test]
    fn settings_responses_preserve_correlation_metadata_and_public_state() {
        for result in [
            json!({"kind":"listed","settings":[{"key":"feature.fixture","owner":"feature","value_schema":{"type":"object"},"writable":true,"apply_at":"immediate","choices":[{"label":"Example","value":{"count":2}}]}]}),
            json!({"kind":"value","state":{"key":"core.model","state_sequence":3,"effective":"catalog/old","pending":"catalog/new","failure":"preparation failed"}}),
            json!({"kind":"value","state":{"key":"core.model","state_sequence":4,"effective":"catalog/new","pending":null,"failure":null}}),
        ] {
            let wire = json!({"event":"config_result","data":{"request_id":"opaque-request","result":result}});
            let decoded: Event = serde_json::from_value(wire.clone()).unwrap();
            assert_eq!(serde_json::to_value(decoded).unwrap(), wire);
        }
        for code in [
            "unknown_key",
            "read_only",
            "invalid_value",
            "conflict",
            "request_conflict",
            "persistence_failed",
            "unavailable",
        ] {
            let wire = json!({"kind":"rejected","code":code,"message":"Not applied"});
            let decoded: ConfigResponse = serde_json::from_value(wire.clone()).unwrap();
            assert_eq!(serde_json::to_value(decoded).unwrap(), wire);
        }
    }

    #[test]
    fn descriptor_metadata_is_optional_and_round_trips() {
        // Older peers omit `metadata` entirely; it decodes as None and is
        // not re-emitted, preserving the previous wire shape.
        let wire = json!({"key":"feature.fixture","owner":"feature","value_schema":{"type":"object"},"writable":true,"apply_at":"immediate","choices":[]});
        let decoded: ConfigDescriptor = serde_json::from_value(wire.clone()).unwrap();
        assert_eq!(decoded.metadata, None);
        assert_eq!(serde_json::to_value(&decoded).unwrap(), wire);

        let mut with_metadata = decoded;
        with_metadata.metadata = Some(json!({"model_lists":{"fixture":{"state":"ok","count":2}}}));
        let encoded = serde_json::to_value(&with_metadata).unwrap();
        assert_eq!(encoded["metadata"]["model_lists"]["fixture"]["count"], 2);
        let round_tripped: ConfigDescriptor = serde_json::from_value(encoded).unwrap();
        assert_eq!(round_tripped.metadata, with_metadata.metadata);
    }

    #[test]
    fn unsolicited_state_and_notification_resume_round_trip() {
        let wire = json!({"event":"config_result","data":{"request_id":"","result":{
            "kind":"value","state":{"key":"core.model","state_sequence":4,"effective":"catalog/old","pending":"catalog/new","failure":"preparation failed"}
        }}});
        let decoded: Event = serde_json::from_value(wire.clone()).unwrap();
        assert_eq!(serde_json::to_value(decoded).unwrap(), wire);
        let resume =
            json!({"kind":"run_resumed","source":"notification","active_run_turn_count":2});
        let entry: SessionSnapshotEntryData = serde_json::from_value(resume.clone()).unwrap();
        assert_eq!(serde_json::to_value(entry).unwrap(), resume);
    }

    #[test]
    fn applied_history_preserves_generic_values_and_is_not_a_request_receipt() {
        let wire = json!({"kind":"config_applied","key":"feature.fixture","previous":false,"value":{"count":2}});
        let entry: SessionSnapshotEntryData = serde_json::from_value(wire.clone()).unwrap();
        assert_eq!(serde_json::to_value(entry).unwrap(), wire);
        assert!(
            serde_json::from_value::<SessionSnapshotEntryData>(
                json!({"kind":"config_applied","key":"core.model","value":"catalog/new"})
            )
            .is_err()
        );
        assert_eq!(wire.get("request_id"), None::<&Value>);
    }
}
