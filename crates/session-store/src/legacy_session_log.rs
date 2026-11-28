//! Versioned decoder for Session schemas v4-5, including frozen Feature wire.
//!
//! These types are intentionally private to `session-store`. Current writers,
//! replay, and public projections use [`crate::LogEntry`] exclusively; only the
//! explicit Session schema migration is allowed to deserialize these shapes.

use serde::{Deserialize, Serialize};

#[cfg(test)]
mod tests;

use crate::{
    LogEntry, LoggedHistoryEntry, LoggedItem, LoggedSessionHistoryMetadata,
    LoggedSessionHistoryOrigin, LoggedSystemHistoryEntry, SessionExtension, SystemItem,
};

// Frozen v4 Feature wire. These types are deliberately not exported and are
// never used by LogEntry/SystemItem's current deserializers. Payload structs
// retain the owner's v1 shape rather than erasing typed fields into arbitrary JSON.
#[derive(Debug, Serialize, Deserialize)]
struct JournalStartupPayload {
    snapshot: serde_json::Value,
    snapshot_sha256: String,
    prompt_provenance: crate::PromptRenderProvenance,
}

#[derive(Debug, Serialize, Deserialize)]
struct ResidentSummaryPayload {
    #[serde(default)]
    prompt_provenance: Option<crate::PromptRenderProvenance>,
}

#[derive(Debug, Serialize, Deserialize)]
struct SubjectBehaviorPayload {
    #[serde(default)]
    behavior_md: String,
    #[serde(default)]
    prompt_provenance: Option<crate::PromptRenderProvenance>,
}

#[derive(Debug, Serialize, Deserialize)]
struct SkillActivationPayload {
    name: String,
}

#[derive(Debug, Serialize, Deserialize)]
struct InvocationResultPayload {
    result: protocol::FeatureInvocationResult,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum LegacyFeatureSystemItem {
    JournalStartup {
        body: String,
        #[serde(flatten)]
        payload: JournalStartupPayload,
    },
    ResidentSummaryRefresh {
        body: String,
        #[serde(flatten)]
        payload: ResidentSummaryPayload,
    },
    SubjectBehaviorRefresh {
        body: String,
        #[serde(flatten)]
        payload: SubjectBehaviorPayload,
    },
    SkillActivation {
        body: String,
        #[serde(flatten)]
        payload: SkillActivationPayload,
    },
    FeatureInvocationResult {
        body: String,
        #[serde(flatten)]
        payload: InvocationResultPayload,
    },
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum LegacySystemItem {
    Feature(LegacyFeatureSystemItem),
    // Includes already-migrated Input records for interrupted migration retry.
    Core(SystemItem),
}

impl LegacySystemItem {
    fn into_entry(
        self,
        mut metadata: LoggedSessionHistoryMetadata,
    ) -> Result<LoggedSystemHistoryEntry, crate::InputMetadataError> {
        use crate::InputCompactionUse::{ReferenceInput, Retain};
        let item = match self {
            Self::Core(item) => item,
            Self::Feature(feature) => {
                metadata.validate_input_metadata()?;
                if metadata.input_metadata.is_some() {
                    return Err(crate::InputMetadataError::InconsistentRecord);
                }
                let (body, input_metadata) = match feature {
                    LegacyFeatureSystemItem::JournalStartup { body, payload } => {
                        migrated_feature_input(
                            body,
                            "journal_startup",
                            "journal:startup",
                            payload,
                            ReferenceInput,
                        )?
                    }
                    LegacyFeatureSystemItem::ResidentSummaryRefresh { body, payload } => {
                        migrated_feature_input(
                            body,
                            "resident_summary_refresh",
                            "memory:resident-summary",
                            payload,
                            Retain,
                        )?
                    }
                    LegacyFeatureSystemItem::SubjectBehaviorRefresh { body, payload } => {
                        migrated_feature_input(
                            body,
                            "subject_behavior_refresh",
                            "subject:behavior",
                            payload,
                            Retain,
                        )?
                    }
                    LegacyFeatureSystemItem::SkillActivation { body, payload } => {
                        migrated_feature_input(
                            body,
                            "skill_activation",
                            "skill:activation",
                            payload,
                            Retain,
                        )?
                    }
                    LegacyFeatureSystemItem::FeatureInvocationResult { body, payload } => {
                        migrated_feature_input(
                            body,
                            "feature_invocation_result",
                            "feature:invocation-result",
                            payload,
                            Retain,
                        )?
                    }
                };
                // Identity/origin/derivation are retained, never re-inferred.
                metadata.input_metadata = Some(input_metadata);
                SystemItem::Input { body }
            }
        };
        let entry = LoggedSystemHistoryEntry { item, metadata };
        entry.validate_input_metadata()?;
        Ok(entry)
    }
}

fn migrated_feature_input<T: Serialize>(
    body: String,
    label: &str,
    schema: &str,
    payload: T,
    compaction: crate::InputCompactionUse,
) -> Result<(String, crate::HistoryInputMetadata), crate::InputMetadataError> {
    let metadata = crate::HistoryInputMetadata::new(
        migration_policy(compaction),
        Some(crate::FeatureInputPayload::encode(schema, 1, &payload)?),
        Some(crate::PublicSystemItem {
            kind: label.into(),
            body: body.clone(),
            presentation: crate::PublicSystemPresentation::Context,
        }),
    )?;
    Ok((body, metadata))
}

/// Annotated v4 wire, including already-converted files when the old marker
/// survived an interrupted migration. No ordinary decoder uses it.
#[derive(Debug, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum LegacyAnnotatedLogEntry {
    AnnotatedSystemItem {
        ts: u64,
        entry: LegacySystemHistoryEntry,
        #[serde(default)]
        extensions: Vec<SessionExtension>,
    },
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacySystemHistoryEntry {
    item: LegacySystemItem,
    metadata: LoggedSessionHistoryMetadata,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum LegacyAnnotatedOrCurrent {
    Annotated(LegacyAnnotatedLogEntry),
    Current(LogEntry),
}

impl LegacyAnnotatedOrCurrent {
    fn into_current(self) -> Result<LogEntry, crate::InputMetadataError> {
        match self {
            Self::Annotated(LegacyAnnotatedLogEntry::AnnotatedSystemItem {
                ts,
                entry,
                extensions,
            }) => Ok(LogEntry::AnnotatedSystemItem {
                ts,
                entry: entry.item.into_entry(entry.metadata)?,
                extensions,
            }),
            Self::Current(entry) => Ok(entry),
        }
    }
}

pub(crate) fn decode_entry(schema_version: u32, line: &str) -> Result<LogEntry, serde_json::Error> {
    let mut wire: serde_json::Value = serde_json::from_str(line)?;
    migrate_legacy_metadata_field(&mut wire)?;
    match schema_version {
        4 => serde_json::from_value::<LegacyAnnotatedOrCurrent>(wire)?
            .into_current()
            .map_err(serde::de::Error::custom),
        5 => serde_json::from_value(wire),
        _ => Err(serde::de::Error::custom(format!(
            "unsupported legacy Session schema {schema_version}"
        ))),
    }
}

// The v5 System-only metadata field was widened to role-neutral input metadata
// in v6. Touch only known history slots, never arbitrary Feature payload objects.
// Both keys are an ambiguous source, not permission to discard either value.
fn migrate_legacy_metadata_field(record: &mut serde_json::Value) -> Result<(), serde_json::Error> {
    fn entry(value: &mut serde_json::Value) -> Result<(), serde_json::Error> {
        if let Some(metadata) = value
            .get_mut("metadata")
            .and_then(serde_json::Value::as_object_mut)
        {
            if let Some(old) = metadata.remove("system_input") {
                if metadata.contains_key("input_metadata") {
                    return Err(serde::de::Error::custom(
                        "ambiguous legacy input metadata fields",
                    ));
                }
                metadata.insert("input_metadata".into(), old);
            }
        }
        Ok(())
    }
    let kind = record
        .get("kind")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default()
        .to_owned();
    if matches!(
        kind.as_str(),
        "annotated_system_item"
            | "annotated_assistant_item"
            | "annotated_tool_result"
            | "tool_result_corrected"
    ) {
        if let Some(value) = record.get_mut("entry") {
            entry(value)?;
        }
    }
    if let Some(history) = record
        .get_mut("history")
        .and_then(serde_json::Value::as_array_mut)
    {
        for value in history {
            entry(value)?;
        }
    }
    Ok(())
}

/// Explicit legacy-to-current boundary. No Feature inference belongs in ordinary
/// readers/restoration. Invalid input contracts fail migration; valid content is
/// preserved without applying content-size or JSON-complexity caps.
pub(crate) fn migrate_system_inputs(entry: &mut LogEntry) -> Result<(), crate::InputMetadataError> {
    entry.validate_input_metadata()?;
    match entry {
        // Feature wire has already been converted by the explicit old-schema
        // decoder. Ordinary LogEntry can contain only generic Input/core events.
        LogEntry::AnnotatedSystemItem { entry, .. } => entry.validate_input_metadata()?,
        LogEntry::AnnotatedSegmentStart { history, .. }
        | LogEntry::AnnotatedUserInput { history, .. } => {
            for entry in history {
                migrate_flattened_system_input(entry)?;
            }
        }
        LogEntry::AnnotatedAssistantItem { entry, .. }
        | LogEntry::AnnotatedToolResult { entry, .. }
        | LogEntry::ToolResultCorrected { entry, .. } => {
            migrate_flattened_system_input(entry)?;
        }
        _ => {}
    }
    entry.validate_input_metadata()
}

fn migration_policy(compaction: crate::InputCompactionUse) -> crate::HistoryInputUsePolicy {
    crate::HistoryInputUsePolicy {
        recording_material: crate::InputEvidenceUse::Exclude,
        memory_evidence: crate::InputEvidenceUse::Exclude,
        observation: crate::InputObservationUse::Hidden,
        compaction,
    }
}

fn migrate_flattened_system_input(
    entry: &mut LoggedHistoryEntry,
) -> Result<(), crate::InputMetadataError> {
    // Check before supplying legacy policy: Provided without metadata is a
    // malformed NEW record, not permission to synthesize a producer policy.
    entry.validate_input_metadata()?;
    if entry.metadata.input_metadata.is_none()
        && (matches!(
            entry.item,
            LoggedItem::Message {
                role: crate::LoggedRole::System,
                ..
            }
        ) || matches!(
            entry.metadata.origin,
            LoggedSessionHistoryOrigin::DerivedSummary
                | LoggedSessionHistoryOrigin::CompactionSummary
        ))
    {
        let compaction = match entry.metadata.origin {
            LoggedSessionHistoryOrigin::JournalContext => crate::InputCompactionUse::ReferenceInput,
            LoggedSessionHistoryOrigin::CompactionSummary => {
                crate::InputCompactionUse::OpeningSummary
            }
            _ => crate::InputCompactionUse::Retain,
        };
        // Legacy derived context was excluded from independent evidence. Preserve
        // that established decision explicitly, including synthetic Tool roles;
        // never guess from Tool names or body text. Payload/public stay absent.
        entry.metadata.input_metadata = Some(crate::HistoryInputMetadata::new(
            migration_policy(compaction),
            None,
            None,
        )?);
    }
    entry.validate_input_metadata()
}
