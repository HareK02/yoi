//! Frozen v1 Session checkpoint codec. The public protocol is not a storage schema.
//! Keep the original counter keys here so existing pending changes and exact
//! receipts survive reopen; never accept these spellings at the live API boundary.

use protocol::{ConfigDescriptor, ConfigErrorCode, ConfigResponse, ConfigState};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::collections::BTreeMap;

#[derive(Serialize, Deserialize)]
#[serde(remote = "ConfigState")]
struct StateV1 {
    key: String,
    #[serde(rename = "revision")]
    state_sequence: u64,
    effective: serde_json::Value,
    pending: Option<serde_json::Value>,
    failure: Option<String>,
}

#[derive(Serialize, Deserialize)]
struct StoredState(#[serde(with = "StateV1")] ConfigState);

pub(super) mod states {
    use super::*;

    pub fn serialize<S: Serializer>(
        states: &BTreeMap<String, ConfigState>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        states
            .iter()
            .map(|(key, state)| (key, StoredState(state.clone())))
            .collect::<BTreeMap<_, _>>()
            .serialize(serializer)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<BTreeMap<String, ConfigState>, D::Error> {
        Ok(BTreeMap::<String, StoredState>::deserialize(deserializer)?
            .into_iter()
            .map(|(key, state)| (key, state.0))
            .collect())
    }
}

#[derive(Serialize, Deserialize)]
#[serde(remote = "ConfigResponse", tag = "kind", rename_all = "snake_case")]
pub(super) enum ResponseV1 {
    Listed {
        settings: Vec<ConfigDescriptor>,
    },
    Value {
        #[serde(with = "StateV1")]
        state: ConfigState,
    },
    Rejected {
        code: ConfigErrorCode,
        message: String,
    },
}

#[cfg(test)]
mod tests {
    use crate::configuration::{DOMAIN, Journal, SharedConfiguration};
    use serde_json::json;
    use session_store::LogEntry;

    // Independently frozen pre-cutover checkpoint, including an original receipt
    // older than the current effective/pending/failure state.
    const CHECKPOINT: &str = r#"{"states":{"core.model":{"key":"core.model","revision":9,"effective":"catalog/old","pending":"catalog/new","failure":"preparation failed"}},"recovery":{"core.model":{"model":"fixed"}},"receipts":{"write":{"key":"core.model","value":"catalog/new","expected_revision":7,"response":{"kind":"value","state":{"key":"core.model","revision":8,"effective":"catalog/old","pending":"catalog/new","failure":null}}}}}"#;

    #[test]
    fn v1_checkpoint_preserves_state_recovery_and_original_receipt_without_live_aliases() {
        let payload = serde_json::from_str(CHECKPOINT).unwrap();
        let restored = SharedConfiguration::restore(&[LogEntry::Extension {
            ts: 1,
            domain: DOMAIN.into(),
            payload,
        }])
        .unwrap();
        let journal = restored.journal.lock().unwrap();
        let state = &journal.states["core.model"];
        assert_eq!(state.state_sequence, 9);
        assert_eq!(state.pending, Some(json!("catalog/new")));
        assert_eq!(state.failure.as_deref(), Some("preparation failed"));
        assert_eq!(journal.recovery["core.model"], json!({"model":"fixed"}));
        let receipt = &journal.receipts["write"];
        assert_eq!(receipt.expected_state_sequence, 7);
        assert!(
            matches!(&receipt.response, protocol::ConfigResponse::Value {state} if state.state_sequence == 8 && state.failure.is_none())
        );
        let wire = serde_json::to_value(state).unwrap();
        assert_eq!(wire["state_sequence"], 9);
        let saved = serde_json::to_value(&*journal).unwrap();
        let mut old_request = saved["receipts"]["write"].as_object().unwrap().clone();
        old_request.remove("response");
        old_request.insert("request_id".into(), json!("write"));
        assert!(
            serde_json::from_value::<protocol::Method>(
                json!({"method":"config_set","params":old_request})
            )
            .is_err()
        );
        assert_eq!(
            saved,
            serde_json::from_str::<serde_json::Value>(CHECKPOINT).unwrap()
        );
        assert!(
            serde_json::from_value::<protocol::ConfigState>(saved["states"]["core.model"].clone())
                .is_err()
        );
        assert!(
            serde_json::from_value::<Journal>(
                json!({"states":{"core.model":wire},"recovery":{},"receipts":{}})
            )
            .is_err()
        );
        let original_response = receipt.response.clone();
        drop(journal);

        // Drive the production admission path from this independently frozen
        // checkpoint, not a new-format round trip. Replay must precede current
        // CAS/owner lookup, return the original response and never append.
        use crate::configuration::ConfigHandle;
        use crate::segment_log_sink::SegmentLogSink;
        use crate::worker::{LogWriterHandle, SegmentState};
        use protocol::{ConfigErrorCode, ConfigResponse, Event, Method};
        use session_store::{SegmentId, SessionId, Store};
        let root = tempfile::tempdir().unwrap();
        let store = session_store::FsStore::new(root.path()).unwrap();
        let handle = ConfigHandle {
            shared: restored.clone(),
            writer: LogWriterHandle {
                store: store.clone(),
                state: SegmentState::new(SessionId::now_v7(), SegmentId::now_v7(), 0),
                sink: SegmentLogSink::new(),
                in_flight: None,
            },
        };
        let request = Method::ConfigSet {
            request_id: "write".into(),
            key: "core.model".into(),
            value: json!("catalog/new"),
            expected_state_sequence: 7,
        };
        assert!(
            matches!(handle.handle(&request), Some(Event::ConfigResult {request_id, result}) if request_id == "write" && result == original_response)
        );
        for (key, value, expected_state_sequence) in [
            ("core.model", json!("catalog/new"), 9),
            ("core.model", json!("catalog/other"), 7),
            ("feature.other.value", json!("catalog/new"), 7),
        ] {
            assert!(matches!(
                handle.handle(&Method::ConfigSet {
                    request_id: "write".into(),
                    key: key.into(),
                    value,
                    expected_state_sequence,
                }),
                Some(Event::ConfigResult {
                    result: ConfigResponse::Rejected {
                        code: ConfigErrorCode::RequestConflict,
                        ..
                    },
                    ..
                })
            ));
        }
        assert_eq!(
            serde_json::to_value(&*restored.journal.lock().unwrap()).unwrap(),
            saved
        );
        assert!(store.list_sessions().unwrap().is_empty());
    }
}
