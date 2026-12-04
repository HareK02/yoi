//! Snapshot identity hashes borrowed public fields, not a serialized whole-history DTO.
//! The byte ceiling bounds acquisition work independently of portable export size.
use super::*;
use sha2::{Digest, Sha256};
use std::io::Write;

#[derive(Debug, Clone, Copy)]
pub struct CaptureReadLimits {
    pub max_entries: usize,
    pub max_scan_bytes: usize,
    pub max_metadata_bytes: usize,
}
impl Default for CaptureReadLimits {
    fn default() -> Self {
        // Each retained entry allocates an index slot. Body hashing borrows storage;
        // its ceiling matches the Host's bounded replay allocation, not an export DTO.
        Self {
            max_entries: 100_000,
            max_scan_bytes: 256 * 1024 * 1024,
            max_metadata_bytes: 8 * 1024 * 1024,
        }
    }
}
struct HashWriter {
    hash: Sha256,
    used: usize,
    limit: usize,
}
impl Write for HashWriter {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.used = self.used.saturating_add(bytes.len());
        if self.used > self.limit {
            return Err(std::io::Error::other("capture scan budget"));
        }
        self.hash.update(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}
fn refusal(dimension: &'static str, limit: usize, used: usize, lower_bound: bool) -> CaptureError {
    CaptureError::ResourceLimit {
        phase: "capture",
        dimension,
        limit,
        used,
        lower_bound,
    }
}
impl HashWriter {
    fn bytes(&mut self, bytes: &[u8]) -> Result<(), CaptureError> {
        self.write_all(&(bytes.len() as u64).to_le_bytes())
            .and_then(|_| self.write_all(bytes))
            .map_err(|_| refusal("scan_bytes", self.limit, self.used, true))
    }
    fn metadata(&mut self, value: &impl Serialize, limit: usize) -> Result<(), CaptureError> {
        let before = self.used;
        // Metadata has its own bounded writer; a large origin cannot consume an
        // unbounded serialization pass before any text is read.
        let old_limit = self.limit;
        self.limit = self.limit.min(before.saturating_add(limit));
        let result = serde_json::to_writer(&mut *self, value);
        let local_limit = self.limit;
        self.limit = old_limit;
        result.map_err(|_| {
            if local_limit < old_limit {
                refusal(
                    "metadata_bytes",
                    limit,
                    self.used.saturating_sub(before),
                    true,
                )
            } else {
                refusal("scan_bytes", old_limit, self.used, true)
            }
        })
    }
}
#[derive(Serialize)]
pub(super) struct SourceIdentity<'a> {
    segment_id: &'a str,
    entry_index: u64,
    provenance: &'a SessionEntryProvenance,
    history_origin: Option<&'a HistoryOrigin>,
    derived_from: Vec<&'a str>,
}
impl CapturedHistoryEntry {
    pub(super) fn identity_source(&self) -> SourceIdentity<'_> {
        if let Some(original) = &self.original {
            return original.identity_source();
        }
        if let Some(source) = &self.source {
            return SourceIdentity {
                segment_id: &source.segment_id,
                entry_index: source.entry_index,
                provenance: &source.provenance,
                history_origin: source.history_origin.as_ref(),
                derived_from: source.derived_from.iter().map(String::as_str).collect(),
            };
        }
        if let Some((history, position)) = &self.history {
            let entry = &history.entries()[*position];
            return SourceIdentity {
                segment_id: &self.segment,
                entry_index: *position as u64,
                provenance: &self.origin,
                history_origin: Some(&entry.annotation.origin),
                derived_from: entry
                    .annotation
                    .derivation
                    .as_ref()
                    .map(|d| d.sources.iter().map(|id| id.0.as_str()).collect())
                    .unwrap_or_default(),
            };
        }
        let source = &self.dto.get().expect("portable source").source;
        SourceIdentity {
            segment_id: &source.segment_id,
            entry_index: source.entry_index,
            provenance: &source.provenance,
            history_origin: source.history_origin.as_ref(),
            derived_from: source.derived_from.iter().map(String::as_str).collect(),
        }
    }
}
pub(super) fn fingerprint(
    session: &str,
    segment: &str,
    count: u64,
    entries: &[CapturedHistoryEntry],
    limits: CaptureReadLimits,
) -> Result<String, CaptureError> {
    if entries.len() > limits.max_entries {
        return Err(refusal("entries", limits.max_entries, entries.len(), false));
    }
    let mut writer = HashWriter {
        hash: Sha256::new(),
        used: 0,
        limit: limits.max_scan_bytes,
    };
    writer.bytes(b"session-capture-fields-v1")?;
    writer.bytes(session.as_bytes())?;
    writer.bytes(segment.as_bytes())?;
    writer.bytes(&count.to_le_bytes())?;
    let mut ids = std::collections::HashSet::new();
    for entry in entries {
        if !ids.insert(&entry.entry_id.0) {
            return Err(CaptureError::Invalid("duplicate entry identity"));
        }
        if SessionEntryRef::parse(&format!("E{}", entry.entry_id.0)).is_none() {
            return Err(CaptureError::Invalid("entry identity"));
        }
        writer.bytes(entry.entry_id.0.as_bytes())?;
        writer.bytes(&entry.order.to_le_bytes())?;
        let item = entry
            .history
            .as_ref()
            .map(|(h, i)| &h.entries()[*i].item)
            .or(entry.item.as_ref());
        let identities: Vec<&str> = match item {
            Some(Item::ToolCall { call_id, name, .. }) => vec![call_id, name],
            Some(Item::ToolResult { call_id, .. }) => vec![call_id],
            _ => Vec::new(),
        };
        for identity in identities {
            if identity.len() > 4096 {
                return Err(refusal("identity_bytes", 4096, identity.len(), false));
            }
        }
        writer.metadata(&entry.identity_source(), limits.max_metadata_bytes)?;
        writer.metadata(&entry.policy(), limits.max_metadata_bytes)?;
        writer.metadata(
            &entry.metadata(RawField::MessagePart(0)),
            limits.max_metadata_bytes,
        )?;
        let fields = entry.fields();
        writer.bytes(&(fields.len() as u64).to_le_bytes())?;
        for (field, text) in fields {
            writer.metadata(&entry.metadata(field), limits.max_metadata_bytes)?;
            writer.metadata(&field, limits.max_metadata_bytes)?;
            writer.bytes(text.as_bytes())?;
        }
    }
    Ok(writer
        .hash
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect())
}
