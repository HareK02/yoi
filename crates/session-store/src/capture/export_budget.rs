use super::*;

impl CapturedHistoryEntry {
    fn source_budget(&self, limits: CaptureLimits) -> Result<usize, CaptureError> {
        if let Some(original) = &self.original {
            return original.source_budget(limits);
        }
        let (origin, derived): (Option<&HistoryOrigin>, Vec<&str>) =
            if let Some(source) = &self.source {
                (
                    source.history_origin.as_ref(),
                    source.derived_from.iter().map(String::as_str).collect(),
                )
            } else if let Some((history, position)) = &self.history {
                let entry = &history.entries()[*position];
                (
                    Some(&entry.annotation.origin),
                    entry
                        .annotation
                        .derivation
                        .as_ref()
                        .map(|d| d.sources.iter().map(|id| id.0.as_str()).collect())
                        .unwrap_or_default(),
                )
            } else {
                let source = &self.dto.get().expect("portable source").source;
                (
                    source.history_origin.as_ref(),
                    source.derived_from.iter().map(String::as_str).collect(),
                )
            };
        identity(self.source_segment(), limits)?;
        if derived.len() > limits.max_derivation_sources {
            return Err(resource(
                "export",
                "derivation_sources",
                limits.max_derivation_sources,
                derived.len(),
                false,
            ));
        }
        let mut bytes = self.source_segment().len();
        for id in derived {
            identity(id, limits)?;
            bytes = bytes.saturating_add(id.len());
        }
        if let Some(origin) = origin {
            let used = json_size(origin, limits.max_text_bytes).map_err(|error| match error {
                CaptureError::ResourceLimit {
                    used, lower_bound, ..
                } => resource(
                    "export",
                    "origin_bytes",
                    limits.max_text_bytes,
                    used,
                    lower_bound,
                ),
                other => other,
            })?;
            bytes = bytes.saturating_add(used);
        }
        Ok(bytes)
    }
}
impl SessionCapture {
    // Check cheap borrowed dimensions before any portable body/source ownership.
    pub(super) fn export_preflight(&self, limits: CaptureLimits) -> Result<(), CaptureError> {
        identity(&self.session_id, limits)?;
        identity(&self.segment_id, limits)?;
        if self.entries.len() > limits.max_entries {
            return Err(resource(
                "export",
                "entries",
                limits.max_entries,
                self.entries.len(),
                false,
            ));
        }
        let mut bytes = self.session_id.len().saturating_add(self.segment_id.len());
        for entry in self.entries.iter() {
            identity(&entry.entry_id.0, limits)?;
            bytes = bytes
                .saturating_add(entry.entry_id.0.len())
                .saturating_add(entry.source_budget(limits)?);
            for (_, text) in entry.fields() {
                if text.len() > limits.max_text_bytes {
                    return Err(resource(
                        "export",
                        "text_bytes",
                        limits.max_text_bytes,
                        text.len(),
                        false,
                    ));
                }
                bytes = bytes.saturating_add(text.len());
            }
            if bytes > limits.max_bytes {
                return Err(resource(
                    "export",
                    "encoded_bytes",
                    limits.max_bytes,
                    bytes,
                    true,
                ));
            }
        }
        Ok(())
    }
}
