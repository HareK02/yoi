//! Exploration domain for immutable Session captures, with no Workspace/Memory mutation capability.
//!
//! A capture is an ordered projection of committed entries; exploration excludes reasoning and
//! system prompts, including Host compaction summaries and other derived context. Full inherited
//! summary input belongs to compaction, not public observation or Memory evidence. Overview,
//! search, bounded reads, and evidence conversion share `SessionEntryRef`.
//! `SessionEntryRef` is a contextual UI reference. `ScopedSessionEntryRef` additionally binds
//! the Session and exact immutable capture, and is required for portable checked operations.
//! Appends preserve existing entry identities. Sparse real user/assistant anchors and intervening
//! entry counts index long histories. Search with an empty filter also provides bounded range lists.
//!
//! Host-fixed snapshot exploration, Memory candidate evidence validation, and current Worker
//! observation share only this domain; they do not enable or modify each other's Features.
//! The provider owns authorization to recapture a current Worker. A capture itself proves neither
//! completion nor approval and grants no business-mutation authority.
//!
//! Recording Hosts use the common committed replay through the guarded APIs below.
//! [`recording_catalog_worker_guarded`] and [`recording_catalog_fs_guarded`] expose
//! descriptors only to an admission callback under the caller's existing publication/
//! erasure guard and persisted active selector, without allocating a full body DTO.
//! [`capture_recording_slice_worker_guarded`] and [`capture_recording_slice_fs_guarded`]
//! separately construct bounded body-bearing inputs. Admission descriptors are not
//! sufficient Job inputs; saved recording DTOs are read/sliced without live storage.

use std::borrow::Cow;
use std::sync::{Arc, OnceLock};

use crate::{
    LoggedSessionHistoryMetadata as SessionHistoryMetadata,
    LoggedSessionHistoryOrigin as HistoryOrigin,
};
mod body;
mod identity;
mod recording;
mod shared;
use agen::{HistoryEntry, Item, Role};
pub use body::*;
pub use identity::CaptureReadLimits;
use protocol::{
    SessionContentPart, SessionEntryProvenance, SessionMessageRole, SessionSnapshot,
    SessionSnapshotEntryData,
};
pub use recording::*;
use serde::{Deserialize, Serialize};
use shared::{BoundedText, RenderedText};

const DEFAULT_SEARCH_LIMIT: usize = 20;
const MAX_SEARCH_LIMIT: usize = 50;
const DEFAULT_READ_MAX_ITEMS: usize = 40;
const MAX_READ_MAX_ITEMS: usize = 80;
const DEFAULT_READ_MAX_BYTES: usize = 32 * 1024;
const OVERVIEW_ANCHOR_STRIDE: usize = 8;

/// Append-stable contextual UI reference derived from a logical entry identity.
/// Portable consumers must bind it with `SessionCapture::scoped_ref` before use.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct SessionEntryRef(String);

impl SessionEntryRef {
    pub fn from_history_entry_id(entry_id: &crate::LoggedSessionHistoryEntryId) -> Self {
        Self(format!("E{}", entry_id.0))
    }

    pub fn parse(value: &str) -> Option<Self> {
        let suffix = value.strip_prefix('E')?;
        if suffix.is_empty()
            // Legacy Host boundary identities contain both Session and Segment UUIDs.
            || suffix.len() > 256
            || !suffix
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
        {
            return None;
        }
        Some(Self(value.to_string()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for SessionEntryRef {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReferenceKind {
    User,
    Assistant,
    System,
    Tool,
    RunError,
    RunCompleted,
}

impl ReferenceKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Assistant => "assistant",
            Self::System => "system",
            Self::Tool => "tool",
            Self::RunError => "run_error",
            Self::RunCompleted => "run_completed",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "user" => Some(Self::User),
            "assistant" | "agent" => Some(Self::Assistant),
            "system" => Some(Self::System),
            "tool" => Some(Self::Tool),
            "run_error" => Some(Self::RunError),
            "run_completed" => Some(Self::RunCompleted),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolPart {
    Input,
    Output,
    Both,
}

impl ToolPart {
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "input" => Some(Self::Input),
            "output" => Some(Self::Output),
            "both" => Some(Self::Both),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Input => "input",
            Self::Output => "output",
            Self::Both => "both",
        }
    }

    pub fn matches(self, actual: ToolPart) -> bool {
        matches!(self, ToolPart::Both) || self == actual
    }
}

#[derive(Debug, Clone)]
pub struct OverviewItem {
    pub id: SessionEntryRef,
    pub origin: SessionEntryProvenance,
    pub entry_range: [u64; 2],
    pub kind: ReferenceKind,
    pub label: String,
    pub text: String,
    pub intervening_entries: usize,
}

#[derive(Debug, Clone)]
pub struct ReferenceEntry {
    pub attachment_count: usize,
    use_policy: Option<protocol::SessionEntryUsePolicy>,
    pub id: SessionEntryRef,
    pub origin: SessionEntryProvenance,
    pub entry_range: [u64; 2],
    pub kind: ReferenceKind,
    pub tool_part: Option<ToolPart>,
    pub tool_name: Option<String>,
    pub label: String,
    pub summary: String,
}

#[derive(Debug, Clone, Default)]
pub struct SearchOptions {
    pub query: String,
    pub kind: Option<ReferenceKind>,
    pub tool_part: Option<ToolPart>,
    pub tool_name: Option<String>,
    pub limit: Option<usize>,
    pub min_entry_index: Option<u64>,
    pub from: Option<SessionEntryRef>,
    pub through: Option<SessionEntryRef>,
    pub offset: usize,
}

#[derive(Debug, Clone)]
pub struct SearchHit {
    pub id: SessionEntryRef,
    pub origin: SessionEntryProvenance,
    pub kind: ReferenceKind,
    pub tool_part: Option<ToolPart>,
    pub tool_name: Option<String>,
    pub entry_range: [u64; 2],
    pub label: String,
    pub summary: String,
}

#[derive(Debug, Clone, Copy)]
pub enum ReadSelector<'a> {
    Id(&'a str),
    EntryRange([u64; 2]),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReadDetail {
    Compact,
    Full,
}

#[derive(Debug, Clone)]
pub struct ReadOptions {
    pub include_tools: bool,
    pub tool_part: ToolPart,
    pub detail: ReadDetail,
    pub max_items: usize,
    pub max_bytes: usize,
}

impl Default for ReadOptions {
    fn default() -> Self {
        Self {
            include_tools: true,
            tool_part: ToolPart::Both,
            detail: ReadDetail::Compact,
            max_items: DEFAULT_READ_MAX_ITEMS,
            max_bytes: DEFAULT_READ_MAX_BYTES,
        }
    }
}

/// Whether Tool arguments/content are selected before applying the text budget.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolBodyProjection {
    Selected,
    OmittedByMode,
    NotInProjection,
}

#[derive(Debug, Clone)]
pub struct ReadEntry {
    pub id: SessionEntryRef,
    pub origin: SessionEntryProvenance,
    pub kind: ReferenceKind,
    pub tool_part: Option<ToolPart>,
    pub tool_name: Option<String>,
    pub entry_range: [u64; 2],
    pub label: String,
    pub text: String,
    /// Bytes from the selected projection, excluding the inserted truncation marker.
    pub projection_prefix_bytes: usize,
    pub tool_body: Option<ToolBodyProjection>,
}

#[derive(Debug, Clone)]
pub struct ReadResult {
    pub entries: Vec<ReadEntry>,
    pub truncated: bool,
}

#[derive(Debug, Clone)]
pub struct SessionEntryEvidence {
    pub segment_id: String,
    pub entry_ref: SessionEntryRef,
    pub origin: SessionEntryProvenance,
    /// Inclusive original-source positions in `segment_id`, not view/UI order.
    pub entry_range: [u64; 2],
    pub kind: ReferenceKind,
    pub tool_part: Option<ToolPart>,
    pub label: String,
    pub summary: String,
    pub excerpt: String,
}

#[derive(Clone)]
struct CapturedHistoryEntry {
    use_policy: Option<protocol::SessionEntryUsePolicy>,
    item: Option<Item>,
    history: Option<(Arc<agen::History<SessionHistoryMetadata>>, usize)>,
    order: u64,
    segment: String,
    entry_id: crate::LoggedSessionHistoryEntryId,
    origin: SessionEntryProvenance,
    dto: OnceLock<CaptureEntryDto>,
    original: Option<Arc<CapturedHistoryEntry>>,
    source: Option<CaptureSource>,
    policy_override: Option<CaptureUsePolicy>,
    attachment_count_override: Option<usize>,
}

#[derive(Clone)]
pub struct SessionCapture {
    session_id: String,
    segment_id: String,
    capture_id: String,
    // Serde export retains explicit portable admission limits, never a wire field.
    export_limits: CaptureLimits,
    read_limits: CaptureReadLimits,
    view_entry_count: u64,
    entries: Arc<Vec<CapturedHistoryEntry>>,
    overview: Vec<OverviewItem>,
    index: Vec<ReferenceEntry>,
}

impl SessionCapture {
    pub fn from_session_snapshot(
        session_id: impl Into<String>,
        segment_id: impl Into<String>,
        snapshot: SessionSnapshot,
    ) -> Result<Self, CaptureError> {
        let session_id = session_id.into();
        let segment_id = segment_id.into();
        let view_entry_count = snapshot.entries.len() as u64;
        check_entry_budget(snapshot.entries.len(), CaptureReadLimits::default())?;
        let entries = snapshot
            .entries
            .into_iter()
            .enumerate()
            .filter_map(|(index, entry)| {
                let mut policy = CaptureUsePolicy {
                    recording_material: false,
                    memory_evidence: entry.use_policy.is_none_or(|p| p.memory_evidence),
                    observation_readable: entry.use_policy.is_none_or(|p| p.observation_readable),
                };
                let explicit = entry.use_policy.is_some();
                let attachment_count = match &entry.data {
                    SessionSnapshotEntryData::ToolResult { attachments, .. } => {
                        Some(attachments.len())
                    }
                    _ => None,
                };
                let body = match entry.data {
                    SessionSnapshotEntryData::RunCompleted { result } => {
                        policy.memory_evidence = false;
                        CaptureBody::RunCompleted { result }
                    }
                    SessionSnapshotEntryData::RunError { message, failure } => {
                        policy.memory_evidence = false;
                        CaptureBody::RunError { message, failure }
                    }
                    data => {
                        let item = match data {
                            SessionSnapshotEntryData::UserInput { segments } => {
                                Item::user_message(protocol::Segment::flatten_to_text(&segments))
                            }
                            SessionSnapshotEntryData::Message { role, content } => Item::Message {
                                id: None,
                                status: None,
                                role: match role {
                                    SessionMessageRole::User => Role::User,
                                    SessionMessageRole::Assistant => Role::Assistant,
                                },
                                content: content
                                    .into_iter()
                                    .map(|part| match part {
                                        SessionContentPart::Text { text } => {
                                            agen::ContentPart::Text { text }
                                        }
                                        SessionContentPart::Refusal { refusal } => {
                                            agen::ContentPart::Refusal { refusal }
                                        }
                                    })
                                    .collect(),
                            },
                            SessionSnapshotEntryData::ToolCall {
                                call_id,
                                name,
                                arguments,
                            } => Item::tool_call(call_id, name, arguments),
                            SessionSnapshotEntryData::ToolResult {
                                call_id,
                                summary,
                                content,
                                is_error,
                                ..
                            } => Item::tool_result_item(call_id, summary, content, is_error),
                            SessionSnapshotEntryData::SystemItem { content, .. } if explicit => {
                                Item::system_message(content)
                            }
                            _ => return None,
                        };
                        if !policy.any() {
                            return None;
                        }
                        if let Item::Message { role, .. } = &item {
                            message_reference_kind(
                                &entry.provenance,
                                role,
                                explicit.then_some(protocol::SessionEntryUsePolicy {
                                    observation_readable: policy.observation_readable,
                                    memory_evidence: policy.memory_evidence,
                                }),
                            )?;
                        }
                        return Some(CapturedHistoryEntry {
                            use_policy: Some(protocol::SessionEntryUsePolicy {
                                observation_readable: policy.observation_readable,
                                memory_evidence: policy.memory_evidence,
                            }),
                            item: Some(item),
                            history: None,
                            order: index as u64,
                            segment: segment_id.clone(),
                            entry_id: crate::LoggedSessionHistoryEntryId(entry.entry_id),
                            origin: entry.provenance.clone(),
                            dto: OnceLock::new(),
                            original: None,
                            source: Some(CaptureSource {
                                segment_id: segment_id.clone(),
                                entry_index: index as u64,
                                provenance: entry.provenance,
                                history_origin: None,
                                derived_from: entry.derived_from,
                            }),
                            policy_override: Some(policy),
                            attachment_count_override: attachment_count,
                        });
                    }
                };
                if !policy.any() {
                    return None;
                }
                Some(CapturedHistoryEntry::portable(CaptureEntryDto {
                    entry_id: entry.entry_id,
                    order: index as u64,
                    source: CaptureSource {
                        segment_id: segment_id.clone(),
                        entry_index: index as u64,
                        provenance: entry.provenance,
                        history_origin: None,
                        derived_from: entry.derived_from,
                    },
                    policy,
                    body,
                }))
            })
            .collect();
        Self::build(session_id, segment_id, view_entry_count, entries)
    }

    pub fn new(
        session_id: impl Into<String>,
        segment_id: impl Into<String>,
        items: Vec<Item>,
    ) -> Result<Self, CaptureError> {
        let segment_id = segment_id.into();
        let session_id = session_id.into();
        let count = items.len() as u64;
        check_entry_budget(items.len(), CaptureReadLimits::default())?;
        let entries = items
            .into_iter()
            .enumerate()
            .filter_map(|(position, item)| {
                let origin = SessionEntryProvenance::LegacyUnknown;
                if matches!(
                    item,
                    Item::Reasoning { .. }
                        | Item::AssistantResponseBoundary { .. }
                        | Item::Message {
                            role: Role::System,
                            ..
                        }
                ) {
                    return None;
                }
                Some(CapturedHistoryEntry {
                    use_policy: Some(protocol::SessionEntryUsePolicy {
                        observation_readable: true,
                        memory_evidence: true,
                    }),
                    item: Some(item),
                    history: None,
                    order: position as u64,
                    segment: segment_id.clone(),
                    entry_id: crate::LoggedSessionHistoryEntryId(format!("{position:08}")),
                    origin: origin.clone(),
                    dto: OnceLock::new(),
                    original: None,
                    source: Some(CaptureSource {
                        segment_id: segment_id.clone(),
                        entry_index: position as u64,
                        provenance: origin,
                        history_origin: None,
                        derived_from: Vec::new(),
                    }),
                    policy_override: Some(CaptureUsePolicy::PUBLIC),
                    attachment_count_override: None,
                })
            })
            .collect();
        Self::build(session_id, segment_id, count, entries)
    }

    /// Project a complete Host-fixed history whose source positions start at zero.
    /// Select a suffix with `select_order_range` on the resulting value instead
    /// of passing a rebased history vector: annotations do not carry source positions.
    pub fn from_complete_history(
        session_id: impl Into<String>,
        segment_id: impl Into<String>,
        entries: Vec<HistoryEntry<SessionHistoryMetadata>>,
    ) -> Result<Self, CaptureError> {
        Self::from_history_view(
            session_id,
            segment_id,
            Arc::new(agen::History::from_entries(entries)),
        )
    }

    /// Retain the common Session history's immutable read view, without copying bodies.
    /// The Host fixes committed history before supplying this handle; no writer guard is retained.
    pub fn from_history_view(
        session_id: impl Into<String>,
        segment_id: impl Into<String>,
        history: Arc<agen::History<SessionHistoryMetadata>>,
    ) -> Result<Self, CaptureError> {
        Self::from_history_view_with_limits(
            session_id,
            segment_id,
            history,
            CaptureReadLimits::default(),
        )
    }

    pub fn from_history_view_with_limits(
        session_id: impl Into<String>,
        segment_id: impl Into<String>,
        history: Arc<agen::History<SessionHistoryMetadata>>,
        limits: CaptureReadLimits,
    ) -> Result<Self, CaptureError> {
        if history.len() > limits.max_entries {
            return Err(CaptureError::ResourceLimit {
                phase: "capture",
                dimension: "entries",
                limit: limits.max_entries,
                used: history.len(),
                lower_bound: false,
            });
        }
        let session_id = session_id.into();
        let segment_id = segment_id.into();
        let mut entries = Vec::new();
        let mut seen = std::collections::HashMap::<&str, usize>::new();
        for (position, entry) in history.entries().iter().enumerate() {
            if let Some(&previous) = seen.get(entry.annotation.entry_id.0.as_str()) {
                if history.entries()[previous] != *entry {
                    return Err(CaptureError::Invalid("conflicting entry identity"));
                }
                continue;
            }
            seen.insert(&entry.annotation.entry_id.0, position);
            let origin = public_provenance(&entry.annotation.origin);
            let input = entry.annotation.input_metadata.as_ref();
            let policy = input
                .map(|i| CaptureUsePolicy::from(i.usage()))
                .unwrap_or(CaptureUsePolicy::PUBLIC);
            if !policy.any()
                || (input.is_none()
                    && matches!(entry.annotation.origin, HistoryOrigin::Provided { .. }))
            {
                continue;
            }
            let visible = match &entry.item {
                Item::Message {
                    role: Role::System, ..
                } => input.and_then(|i| i.public_item()).is_some(),
                Item::Message { role, .. } => {
                    if input
                        .is_some_and(|i| i.feature_payload().is_some() || i.public_item().is_some())
                    {
                        false
                    } else {
                        message_reference_kind(
                            &origin,
                            role,
                            input.map(|_| protocol::SessionEntryUsePolicy {
                                observation_readable: policy.observation_readable,
                                memory_evidence: policy.memory_evidence,
                            }),
                        )
                        .is_some()
                    }
                }
                Item::ToolCall { .. } | Item::ToolResult { .. } => true,
                _ => false,
            };
            if !visible {
                continue;
            }
            entries.push(CapturedHistoryEntry {
                use_policy: Some(protocol::SessionEntryUsePolicy {
                    observation_readable: policy.observation_readable,
                    memory_evidence: policy.memory_evidence,
                }),
                item: None,
                history: Some((history.clone(), position)),
                order: position as u64,
                segment: segment_id.clone(),
                entry_id: entry.annotation.entry_id.clone(),
                origin,
                dto: OnceLock::new(),
                original: None,
                source: None,
                policy_override: None,
                attachment_count_override: None,
            });
        }
        Self::build_with_limits(
            session_id,
            segment_id,
            history.len() as u64,
            entries,
            limits,
        )
    }

    fn from_projected(
        session_id: String,
        segment_id: String,
        view_entry_count: u64,
        dtos: Vec<CaptureEntryDto>,
    ) -> Result<Self, CaptureError> {
        let entries = dtos
            .into_iter()
            .map(CapturedHistoryEntry::portable)
            .collect();
        Self::build(session_id, segment_id, view_entry_count, entries)
    }

    fn build(
        session_id: String,
        segment_id: String,
        view_entry_count: u64,
        entries: Vec<CapturedHistoryEntry>,
    ) -> Result<Self, CaptureError> {
        Self::build_with_limits(
            session_id,
            segment_id,
            view_entry_count,
            entries,
            CaptureReadLimits::default(),
        )
    }

    fn build_with_limits(
        session_id: String,
        segment_id: String,
        view_entry_count: u64,
        entries: Vec<CapturedHistoryEntry>,
        limits: CaptureReadLimits,
    ) -> Result<Self, CaptureError> {
        let capture_id =
            identity::fingerprint(&session_id, &segment_id, view_entry_count, &entries, limits)?;
        let mut overview = Vec::new();
        let mut index = Vec::new();

        for entry in &entries {
            let outcome = match entry.dto.get().map(|dto| &dto.body) {
                Some(CaptureBody::RunError { message, .. }) => {
                    Some((ReferenceKind::RunError, "run error", message.clone()))
                }
                Some(CaptureBody::RunCompleted { result }) => Some((
                    ReferenceKind::RunCompleted,
                    "run completed",
                    format!("{result:?}"),
                )),
                _ => None,
            };
            if let Some((kind, label, text)) = outcome {
                let id = SessionEntryRef::from_history_entry_id(&entry.entry_id);
                let summary = truncate_chars(&text, 240);
                let label = label.to_string();
                index.push(ReferenceEntry {
                    use_policy: entry.use_policy,
                    attachment_count: 0,
                    id: id.clone(),
                    origin: entry.origin.clone(),
                    entry_range: [entry.order; 2],
                    kind,
                    tool_part: None,
                    tool_name: None,
                    label: label.clone(),
                    summary: summary.clone(),
                });
                if entry.use_policy.is_none_or(|p| p.observation_readable) {
                    overview.push(OverviewItem {
                        id,
                        origin: entry.origin.clone(),
                        entry_range: [entry.order; 2],
                        kind,
                        label,
                        text: summary,
                        intervening_entries: 0,
                    });
                }
                continue;
            }
            if let Some(text) = entry.public_system_text() {
                index.push(ReferenceEntry {
                    attachment_count: 0,
                    use_policy: entry.use_policy,
                    id: SessionEntryRef::from_history_entry_id(&entry.entry_id),
                    origin: entry.origin.clone(),
                    entry_range: [entry.order; 2],
                    kind: ReferenceKind::System,
                    tool_part: None,
                    tool_name: None,
                    label: "system message".into(),
                    summary: truncate_chars(text, 240),
                });
                continue;
            }
            let Some(item) = entry.item() else { continue };
            let entry_range = [entry.order; 2];
            let attachment_count = entry.attachment_count();
            match item.as_ref() {
                Item::Message { role, content, .. } => {
                    let Some(kind) = message_reference_kind(&entry.origin, role, entry.use_policy)
                    else {
                        continue;
                    };
                    let text = content
                        .iter()
                        .flat_map(|p| p.as_text().chars())
                        .take(240)
                        .collect::<String>();
                    let label = format!("{} message", kind.as_str());
                    let summary = truncate_chars(&text, 240);
                    let id = SessionEntryRef::from_history_entry_id(&entry.entry_id);
                    index.push(ReferenceEntry {
                        use_policy: entry.use_policy,
                        attachment_count,
                        id: id.clone(),
                        origin: entry.origin.clone(),
                        entry_range,
                        kind,
                        tool_part: None,
                        tool_name: None,
                        label: label.clone(),
                        summary: summary.clone(),
                    });
                    if entry.use_policy.is_none_or(|p| p.observation_readable)
                        && matches!(kind, ReferenceKind::User | ReferenceKind::Assistant)
                    {
                        overview.push(OverviewItem {
                            id: id.clone(),
                            origin: entry.origin.clone(),
                            entry_range,
                            kind,
                            label,
                            text,
                            intervening_entries: 0,
                        });
                    }
                }
                Item::ToolCall {
                    name, arguments, ..
                } => {
                    let _ = arguments;
                    index.push(ReferenceEntry {
                        use_policy: entry.use_policy,
                        attachment_count,
                        id: SessionEntryRef::from_history_entry_id(&entry.entry_id),
                        origin: entry.origin.clone(),
                        entry_range,
                        kind: ReferenceKind::Tool,
                        tool_part: Some(ToolPart::Input),
                        tool_name: Some(name.clone()),
                        label: format!("tool input: {name}"),
                        summary: format!("Tool call {name}"),
                    });
                }
                Item::ToolResult {
                    summary,
                    content,
                    attachments: _,
                    ..
                } => {
                    let _ = content;
                    index.push(ReferenceEntry {
                        use_policy: entry.use_policy,
                        attachment_count,
                        id: SessionEntryRef::from_history_entry_id(&entry.entry_id),
                        origin: entry.origin.clone(),
                        entry_range,
                        kind: ReferenceKind::Tool,
                        tool_part: Some(ToolPart::Output),
                        tool_name: None,
                        label: "tool output".to_string(),
                        summary: truncate_chars(summary, 240),
                    });
                }
                Item::AssistantResponseBoundary { .. } | Item::Reasoning { .. } => {}
            }
        }

        if overview.len() > 2 {
            let last = overview.len() - 1;
            overview = overview
                .into_iter()
                .enumerate()
                .filter_map(|(index, entry)| {
                    (matches!(
                        entry.kind,
                        ReferenceKind::RunError | ReferenceKind::RunCompleted
                    ) || index == 0
                        || index == last
                        || index % OVERVIEW_ANCHOR_STRIDE == 0)
                        .then_some(entry)
                })
                .collect();
        }

        for overview_index in 0..overview.len().saturating_sub(1) {
            let current_entry = overview[overview_index].entry_range[0];
            let next_entry = overview[overview_index + 1].entry_range[0];
            overview[overview_index].intervening_entries = index
                .partition_point(|entry| entry.entry_range[0] < next_entry)
                .saturating_sub(
                    index.partition_point(|entry| entry.entry_range[0] <= current_entry),
                );
        }

        Ok(Self {
            session_id,
            segment_id,
            capture_id,
            export_limits: CaptureLimits::default(),
            read_limits: limits,
            view_entry_count,
            entries: Arc::new(entries),
            overview,
            index,
        })
    }

    fn at_order(&self, order: u64) -> Option<&CapturedHistoryEntry> {
        self.entries
            .binary_search_by_key(&order, |entry| entry.order)
            .ok()
            .map(|index| &self.entries[index])
    }

    /// Explicit portable-entry access materializes one public body at a time.
    /// Ordinary read/search/page operations borrow the retained history instead.
    pub fn entries(&self) -> impl ExactSizeIterator<Item = &CaptureEntryDto> {
        self.entries.iter().map(|entry| entry.dto())
    }

    pub fn overview(&self) -> &[OverviewItem] {
        &self.overview
    }

    /// Capture-local UI position, not the original source position used by evidence.
    pub fn view_order_for_ref(&self, reference: &SessionEntryRef) -> Option<u64> {
        self.index
            .iter()
            .find(|entry| entry.id == *reference)
            .map(|entry| entry.entry_range[0])
    }

    pub fn search(&self, options: &SearchOptions) -> Vec<SearchHit> {
        if self.validate_search(options).is_err() {
            return Vec::new();
        }
        let query = shared::FoldedQuery::new(&options.query.trim().to_lowercase());
        let limit = options
            .limit
            .unwrap_or(DEFAULT_SEARCH_LIMIT)
            .clamp(1, MAX_SEARCH_LIMIT);
        let tool_name = options.tool_name.as_deref();
        let min_entry_index = options
            .from
            .as_ref()
            .and_then(|reference| self.view_order_for_ref(reference))
            .unwrap_or_else(|| options.min_entry_index.unwrap_or(0));
        let max_entry_index = options
            .through
            .as_ref()
            .and_then(|reference| self.view_order_for_ref(reference))
            .unwrap_or(u64::MAX);
        let mut skipped = 0usize;
        let mut hits = Vec::new();

        for entry in &self.index {
            if entry.use_policy.is_some_and(|p| !p.observation_readable) {
                continue;
            }
            if entry.entry_range[0] < min_entry_index || entry.entry_range[0] > max_entry_index {
                continue;
            }
            if let Some(kind) = options.kind {
                if entry.kind != kind {
                    continue;
                }
            }
            if let Some(part) = options.tool_part {
                if entry.kind != ReferenceKind::Tool {
                    continue;
                }
                let Some(actual) = entry.tool_part else {
                    continue;
                };
                if !part.matches(actual) {
                    continue;
                }
            }
            if let Some(name) = tool_name {
                if entry.tool_name.as_deref() != Some(name) {
                    continue;
                }
            }
            if !query.is_empty()
                && !self
                    .at_order(entry.entry_range[0])
                    .is_some_and(|e| e.contains(&query))
            {
                continue;
            }
            if skipped < options.offset {
                skipped += 1;
                continue;
            }
            hits.push(SearchHit {
                id: entry.id.clone(),
                origin: entry.origin.clone(),
                kind: entry.kind,
                tool_part: entry.tool_part,
                tool_name: entry.tool_name.clone(),
                entry_range: entry.entry_range,
                label: entry.label.clone(),
                summary: entry.summary.clone(),
            });
            if hits.len() >= limit {
                break;
            }
        }

        hits
    }

    pub fn read(&self, selector: ReadSelector<'_>, options: ReadOptions) -> ReadResult {
        let max_items = options.max_items.clamp(1, MAX_READ_MAX_ITEMS);
        let max_bytes = options.max_bytes.max(1);
        let mut entries = Vec::new();
        let mut bytes = 0usize;
        let mut truncated = false;

        let selected: Vec<&ReferenceEntry> = match selector {
            ReadSelector::Id(id) => self
                .index
                .iter()
                .filter(|entry| entry.id.as_str() == id)
                .collect(),
            ReadSelector::EntryRange([start, end]) => self
                .index
                .iter()
                .filter(|entry| entry.entry_range[0] >= start && entry.entry_range[0] <= end)
                .collect(),
        };

        for entry in selected {
            if entry.use_policy.is_some_and(|p| !p.observation_readable) {
                continue;
            }
            if entries.len() >= max_items {
                truncated = true;
                break;
            }
            if entry.kind == ReferenceKind::Tool {
                if !options.include_tools {
                    continue;
                }
                if let Some(actual) = entry.tool_part {
                    if !options.tool_part.matches(actual) {
                        continue;
                    }
                }
            }
            let Some(captured) = self.at_order(entry.entry_range[0]) else {
                continue;
            };
            let remaining = max_bytes.saturating_sub(bytes);
            if remaining == 0 {
                truncated = true;
                break;
            }
            let rendered = captured.render(entry, options.detail, remaining);
            truncated |= rendered.truncated;
            let text = rendered.text;
            bytes = bytes.saturating_add(text.len());
            entries.push(ReadEntry {
                id: entry.id.clone(),
                origin: entry.origin.clone(),
                kind: entry.kind,
                tool_part: entry.tool_part,
                tool_name: entry.tool_name.clone(),
                entry_range: entry.entry_range,
                label: entry.label.clone(),
                text,
                projection_prefix_bytes: rendered.projection_prefix_bytes,
                tool_body: rendered.tool_body,
            });
            if truncated {
                break;
            }
        }

        ReadResult { entries, truncated }
    }

    /// Resolves the committed tool-call input for a provider call id. This is
    /// used by explicit-memory receipts only after the containing run is durable,
    /// so a model-authored claim can cite its own committed tool invocation
    /// without inventing a SessionEntryRef.
    pub fn evidence_for_tool_call(&self, call_id: &str) -> Option<SessionEntryEvidence> {
        let captured = self.entries.iter().find(|entry| {
            matches!(
                entry.item().as_deref(),
                Some(Item::ToolCall {
                    call_id: stored_call_id,
                    ..
                }) if stored_call_id == call_id
            )
        })?;
        let reference = self.index.iter().find(|entry| {
            entry.entry_range[0] == captured.order
                && entry.kind == ReferenceKind::Tool
                && entry.tool_part == Some(ToolPart::Input)
        })?;
        self.evidence_for(reference.id.as_str())
    }

    pub fn evidence_for(&self, id: &str) -> Option<SessionEntryEvidence> {
        let entry = self.index.iter().find(|entry| entry.id.as_str() == id)?;
        if entry.use_policy.is_some_and(|p| !p.memory_evidence) {
            return None;
        }
        let captured = self.at_order(entry.entry_range[0])?;
        let excerpt = captured.render(entry, ReadDetail::Compact, 2 * 1024).text;
        Some(SessionEntryEvidence {
            segment_id: captured.source_segment().to_owned(),
            entry_ref: entry.id.clone(),
            origin: entry.origin.clone(),
            entry_range: [captured.source_index(); 2],
            kind: entry.kind,
            tool_part: entry.tool_part,
            label: entry.label.clone(),
            summary: entry.summary.clone(),
            excerpt,
        })
    }
}

pub(crate) fn public_provenance(origin: &HistoryOrigin) -> SessionEntryProvenance {
    match origin {
        HistoryOrigin::HumanInput { .. } | HistoryOrigin::LocalHumanInput => {
            SessionEntryProvenance::HumanInput
        }
        HistoryOrigin::WorkerInput { .. } => SessionEntryProvenance::WorkerInput,
        HistoryOrigin::FlowInstruction { .. } => SessionEntryProvenance::FlowInstruction,
        HistoryOrigin::BackendInstruction { .. } | HistoryOrigin::Provided { .. } => {
            SessionEntryProvenance::BackendInstruction
        }
        HistoryOrigin::ModelOutput { .. } => SessionEntryProvenance::ModelOutput,
        HistoryOrigin::ToolOutput { .. } => SessionEntryProvenance::ToolOutput,
        HistoryOrigin::CompactionSummary
        | HistoryOrigin::DerivedSummary
        | HistoryOrigin::JournalContext => SessionEntryProvenance::DerivedSummary,
        HistoryOrigin::LegacyUnknown => SessionEntryProvenance::LegacyUnknown,
    }
}

fn message_reference_kind(
    origin: &SessionEntryProvenance,
    provider_role: &Role,
    use_policy: Option<protocol::SessionEntryUsePolicy>,
) -> Option<ReferenceKind> {
    if use_policy.is_some() {
        return match provider_role {
            Role::System => Some(ReferenceKind::System),
            Role::User => Some(ReferenceKind::User),
            Role::Assistant => Some(ReferenceKind::Assistant),
        };
    }
    match origin {
        SessionEntryProvenance::HumanInput | SessionEntryProvenance::WorkerInput => {
            Some(ReferenceKind::User)
        }
        SessionEntryProvenance::ModelOutput => Some(ReferenceKind::Assistant),
        SessionEntryProvenance::ToolOutput => Some(ReferenceKind::Tool),
        SessionEntryProvenance::LegacyUnknown => match provider_role {
            Role::User => Some(ReferenceKind::User),
            Role::Assistant => Some(ReferenceKind::Assistant),
            Role::System => None,
        },
        // Flow/backend/system content remains out of the observation surface
        // even when represented with a provider user/system role.
        SessionEntryProvenance::FlowInstruction
        | SessionEntryProvenance::BackendInstruction
        | SessionEntryProvenance::DerivedSummary => None,
    }
}

fn render_item(
    item: &Item,
    entry: &ReferenceEntry,
    detail: ReadDetail,
    max_bytes: usize,
) -> RenderedText {
    use std::fmt::Write as _;
    let mut out = BoundedText::new(max_bytes);
    let tool_body = match item {
        Item::Message { role, content, .. } => {
            let _ = write!(out, "[{} {role:?}] ", entry.id);
            for part in content {
                let _ = out.write_str(part.as_text());
            }
            None
        }
        Item::ToolCall {
            name, arguments, ..
        } => {
            let _ = write!(out, "[{} ToolInput {name}]", entry.id);
            match detail {
                ReadDetail::Compact => {
                    let _ = out.write_str(" (arguments omitted)");
                }
                ReadDetail::Full => {
                    let _ = write!(out, "\narguments: {arguments}");
                }
            }
            Some(match detail {
                ReadDetail::Compact => ToolBodyProjection::OmittedByMode,
                ReadDetail::Full => ToolBodyProjection::Selected,
            })
        }
        Item::ToolResult {
            summary,
            content,
            is_error,
            ..
        } => {
            let _ = write!(
                out,
                "[{} ToolOutput{}]\nsummary: {summary}\ncontent: ",
                entry.id,
                if *is_error { " error" } else { "" }
            );
            let _ = out.write_str(match detail {
                ReadDetail::Compact => "(omitted)",
                ReadDetail::Full => content.as_deref().unwrap_or_default(),
            });
            if entry.attachment_count > 0 {
                let _ = write!(out, "\nattachments: {} image(s)", entry.attachment_count);
            }
            Some(match (detail, content) {
                (_, None) => ToolBodyProjection::NotInProjection,
                (ReadDetail::Compact, Some(_)) => ToolBodyProjection::OmittedByMode,
                (ReadDetail::Full, Some(_)) => ToolBodyProjection::Selected,
            })
        }
        _ => None,
    };
    RenderedText {
        tool_body,
        ..out.finish()
    }
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return "… [truncated]".to_string();
    }
    if text.chars().take(max_chars.saturating_add(1)).count() <= max_chars {
        return text.to_string();
    }
    let mut out = text.chars().take(max_chars).collect::<String>();
    out.push_str("… [truncated]");
    out
}

#[cfg(test)]
mod tests;

impl std::fmt::Debug for SessionCapture {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SessionCapture")
            .field("session_id", &self.session_id)
            .field("segment_id", &self.segment_id)
            .field("capture_id", &self.capture_id)
            .field("entries", &self.entries.len())
            .finish_non_exhaustive()
    }
}

fn check_entry_budget(used: usize, limits: CaptureReadLimits) -> Result<(), CaptureError> {
    if used > limits.max_entries {
        Err(CaptureError::ResourceLimit {
            phase: "capture",
            dimension: "entries",
            limit: limits.max_entries,
            used,
            lower_bound: false,
        })
    } else {
        Ok(())
    }
}

#[cfg(test)]
mod shared_tests;
