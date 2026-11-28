use super::*;
use crate::{LoggedSessionHistoryEntryId, SegmentId, SegmentOrigin, SessionId};

mod v5;

fn seed(
    origin: LoggedSessionHistoryOrigin,
    compacted: bool,
    role: crate::LoggedRole,
    text: &str,
) -> LogEntry {
    LogEntry::AnnotatedSegmentStart {
        ts: 1,
        session_id: SessionId::now_v7(),
        system_prompt: None,
        config: Default::default(),
        forked_from: None,
        compacted_from: compacted.then(|| SegmentOrigin {
            segment_id: SegmentId::now_v7(),
            at_turn_index: 0,
        }),
        history: vec![LoggedHistoryEntry {
            item: LoggedItem::Message {
                role,
                content: vec![crate::LoggedContentPart::Text { text: text.into() }],
            },
            metadata: LoggedSessionHistoryMetadata {
                input_metadata: None,
                entry_id: LoggedSessionHistoryEntryId("summary".into()),
                origin,
                derivation: Some(crate::LoggedHistoryDerivation {
                    sources: vec![LoggedSessionHistoryEntryId("source".into())],
                }),
            },
        }],
    }
}
