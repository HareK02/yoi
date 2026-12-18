//! Body access borrows the fixed common history view. Public export is the only
//! operation that materializes transport entries; ordinary exploration never does.
use super::*;

impl CapturedHistoryEntry {
    // Portable bodies are authoritative: their Item projection omits canonical
    // descriptors, raw-field distinctions and attachment counts.
    fn portable_body(&self) -> Option<&CaptureBody> {
        (self.history.is_none() && self.source.is_none())
            .then(|| self.dto.get().map(|dto| &dto.body))
            .flatten()
    }

    pub(super) fn item(&self) -> Option<Cow<'_, Item>> {
        if let Some((history, position)) = &self.history {
            let entry = &history.entries()[*position];
            if matches!(
                entry.item,
                Item::Message {
                    role: Role::System,
                    ..
                }
            ) {
                let public = entry.annotation.input_metadata.as_ref()?.public_item()?;
                return Some(Cow::Owned(Item::system_message(public.body.clone())));
            }
            Some(Cow::Borrowed(&entry.item))
        } else {
            self.item.as_ref().map(Cow::Borrowed)
        }
    }

    pub(super) fn source_index(&self) -> u64 {
        if let Some(original) = &self.original {
            return original.source_index();
        }
        if let Some(source) = &self.source {
            return source.entry_index;
        }
        self.history
            .as_ref()
            .map(|(_, i)| *i as u64)
            .unwrap_or_else(|| self.dto.get().expect("portable entry").source.entry_index)
    }

    pub(super) fn policy(&self) -> CaptureUsePolicy {
        if let Some(policy) = self.policy_override {
            return policy;
        }
        if let Some((history, position)) = &self.history {
            history.entries()[*position]
                .annotation
                .input_metadata
                .as_ref()
                .map(|i| CaptureUsePolicy::from(i.usage()))
                .unwrap_or(CaptureUsePolicy::PUBLIC)
        } else {
            self.dto.get().expect("portable entry").policy
        }
    }

    pub(super) fn attachment_count(&self) -> usize {
        if let Some(count) = self.attachment_count_override {
            return count;
        }
        if let Some(body) = self.portable_body() {
            return match body {
                CaptureBody::ToolResult {
                    attachment_count, ..
                } => *attachment_count,
                _ => 0,
            };
        }
        if let Some((history, position)) = &self.history {
            match &history.entries()[*position].item {
                Item::ToolResult { attachments, .. } => attachments.len(),
                _ => 0,
            }
        } else {
            if let Some(Item::ToolResult { attachments, .. }) = &self.item {
                return attachments.len();
            }
            match self.dto.get().map(|d| &d.body) {
                Some(CaptureBody::ToolResult {
                    attachment_count, ..
                }) => *attachment_count,
                _ => 0,
            }
        }
    }

    pub(super) fn dto(&self) -> &CaptureEntryDto {
        self.dto.get_or_init(|| {
            let history = self
                .history
                .as_ref()
                .map(|(history, position)| &history.entries()[*position]);
            let mut body = CaptureBody::project(
                self.item().expect("projected item").as_ref(),
                &self.origin,
                history.is_some_and(|h| h.annotation.input_metadata.is_some())
                    || self.source.is_some(),
            )
            .expect("public projection");
            if let CaptureBody::ToolResult {
                attachment_count, ..
            } = &mut body
            {
                *attachment_count = self.attachment_count();
            }
            CaptureEntryDto {
                entry_id: self.entry_id.0.clone(),
                order: self.order,
                source: self.source(),
                policy: self.policy(),
                body,
            }
        })
    }

    pub(super) fn contains(&self, query: &FoldedQuery) -> bool {
        let item = self
            .history
            .as_ref()
            .map(|(h, i)| &h.entries()[*i].item)
            .or(self.item.as_ref());
        match item {
            Some(Item::ToolCall {
                name, arguments, ..
            }) => query.contains(
                name.chars()
                    .chain(std::iter::once('\n'))
                    .chain(arguments.chars()),
            ),
            Some(Item::ToolResult {
                summary, content, ..
            }) => query.contains(
                summary
                    .chars()
                    .chain(std::iter::once('\n'))
                    .chain(content.as_deref().unwrap_or_default().chars()),
            ),
            _ => query.contains(self.fields().into_iter().flat_map(|(_, text)| text.chars())),
        }
    }
    pub(super) fn public_system_text(&self) -> Option<&str> {
        let Some((history, position)) = self.history.as_ref() else {
            return match self.item.as_ref() {
                Some(Item::Message {
                    role: Role::System,
                    content,
                    ..
                }) if content.len() == 1 => Some(content[0].as_text()),
                _ => None,
            };
        };
        let entry = &history.entries()[*position];
        if !matches!(
            entry.item,
            Item::Message {
                role: Role::System,
                ..
            }
        ) {
            return None;
        }
        entry
            .annotation
            .input_metadata
            .as_ref()?
            .public_item()
            .map(|p| p.body.as_str())
    }
    pub(super) fn fields(&self) -> Vec<(RawField, &str)> {
        if let Some(body) = self.portable_body() {
            return body.fields();
        }
        if let Some(text) = self.public_system_text() {
            return vec![(RawField::PublicSystem, text)];
        }
        let item = self
            .history
            .as_ref()
            .map(|(h, i)| &h.entries()[*i].item)
            .or(self.item.as_ref());
        match item {
            Some(Item::Message { content, .. }) => content
                .iter()
                .enumerate()
                .map(|(i, p)| (RawField::MessagePart(i), p.as_text()))
                .collect(),
            Some(Item::ToolCall { arguments, .. }) => vec![(RawField::ToolArguments, arguments)],
            Some(Item::ToolResult {
                summary, content, ..
            }) => {
                let mut fields = vec![(RawField::ToolSummary, summary.as_str())];
                if let Some(text) = content {
                    fields.push((RawField::ToolContent, text));
                }
                fields
            }
            _ => self.dto.get().map(|d| d.body.fields()).unwrap_or_default(),
        }
    }
    pub(super) fn metadata(&self, field: RawField) -> CaptureBodyMetadata {
        if let Some(body) = self.portable_body() {
            return body.metadata(field);
        }
        if self.public_system_text().is_some() {
            return CaptureBodyMetadata::PublicSystem;
        }
        let item = self
            .history
            .as_ref()
            .map(|(h, i)| &h.entries()[*i].item)
            .or(self.item.as_ref());
        match item {
            Some(Item::Message { role, content, .. }) => CaptureBodyMetadata::Message {
                role: if *role == Role::User {
                    CaptureRole::User
                } else {
                    CaptureRole::Assistant
                },
                refusal: matches!(field,RawField::MessagePart(i) if matches!(content.get(i),Some(agen::ContentPart::Refusal {..}))),
            },
            Some(Item::ToolCall { call_id, name, .. }) => CaptureBodyMetadata::ToolCall {
                call_id: call_id.clone(),
                name: name.clone(),
            },
            Some(Item::ToolResult {
                call_id,
                content,
                is_error,
                ..
            }) => CaptureBodyMetadata::ToolResult {
                call_id: call_id.clone(),
                has_content: content.is_some(),
                is_error: *is_error,
                attachment_count: self.attachment_count(),
            },
            _ => self
                .dto
                .get()
                .expect("portable metadata")
                .body
                .metadata(field),
        }
    }
    pub(super) fn render(
        &self,
        entry: &ReferenceEntry,
        detail: ReadDetail,
        max_bytes: usize,
    ) -> RenderedText {
        if let Some(text) = self.public_system_text() {
            let mut out = BoundedText::new(max_bytes);
            use std::fmt::Write as _;
            let _ = write!(out, "[{} System] ", entry.id);
            let _ = out.write_str(text);
            return out.finish();
        }
        if let Some(item) = self.item() {
            return render_item(item.as_ref(), entry, detail, max_bytes);
        }
        let mut out = BoundedText::new(max_bytes);
        use std::fmt::Write as _;
        match self.dto.get().map(|d| &d.body) {
            Some(CaptureBody::RunCompleted { result }) => {
                let _ = write!(out, "[{} RunCompleted]\nresult: {result:?}", entry.id);
            }
            Some(CaptureBody::RunError { message, failure }) => {
                let _ = write!(
                    out,
                    "[{} RunError]\nfailure: {failure:?}\n{message}",
                    entry.id
                );
            }
            _ => {}
        }
        out.finish()
    }
}

// Streaming Unicode lowercase matching avoids allocating another full body per search.
pub(super) struct FoldedQuery {
    needle: Vec<char>,
    prefix: Vec<usize>,
}
impl FoldedQuery {
    pub(super) fn new(query: &str) -> Self {
        let needle: Vec<char> = query.chars().collect();
        let mut prefix = vec![0; needle.len()];
        for i in 1..needle.len() {
            let mut j = prefix[i - 1];
            while j > 0 && needle[i] != needle[j] {
                j = prefix[j - 1];
            }
            if needle[i] == needle[j] {
                j += 1;
            }
            prefix[i] = j;
        }
        Self { needle, prefix }
    }
    pub(super) fn is_empty(&self) -> bool {
        self.needle.is_empty()
    }
    fn contains(&self, chars: impl Iterator<Item = char>) -> bool {
        if self.is_empty() {
            return true;
        }
        let mut j = 0;
        for ch in chars.flat_map(char::to_lowercase) {
            while j > 0 && ch != self.needle[j] {
                j = self.prefix[j - 1];
            }
            if ch == self.needle[j] {
                j += 1;
            }
            if j == self.needle.len() {
                return true;
            }
        }
        false
    }
}

impl CapturedHistoryEntry {
    pub(super) fn source_segment(&self) -> &str {
        self.original
            .as_ref()
            .map(|o| o.source_segment())
            .unwrap_or(&self.segment)
    }
}
impl SessionCapture {
    /// Join already selected adopted prefixes, oldest first. Source coordinates
    /// remain original while a legal tool-result correction replaces its version.
    fn from_adopted_lineage(
        session_id: impl Into<String>,
        segment_id: impl Into<String>,
        captures: Vec<Self>,
    ) -> Result<Self, CaptureError> {
        let session_id = session_id.into();
        let segment_id = segment_id.into();
        let mut seen = std::collections::HashMap::<String, usize>::new();
        let mut entries: Vec<CapturedHistoryEntry> = Vec::new();
        for capture in captures {
            if capture.session_id != session_id {
                return Err(CaptureError::ForeignReference);
            }
            for entry in capture.entries.iter() {
                if let Some(&index) = seen.get(&entry.entry_id.0) {
                    let previous = &entries[index];
                    let old = previous.item();
                    let new = entry.item();
                    if old.as_deref() == new.as_deref() {
                        continue;
                    }
                    if !matches!((old.as_deref(), new.as_deref()), (Some(Item::ToolResult {call_id:a,..}),Some(Item::ToolResult {call_id:b,..})) if a == b)
                    {
                        return Err(CaptureError::Invalid("conflicting adopted entry identity"));
                    }
                    let mut replacement = entry.clone();
                    replacement.order = previous.order;
                    replacement.original = previous
                        .original
                        .clone()
                        .or_else(|| Some(Arc::new(previous.clone())));
                    replacement.dto = OnceLock::new();
                    entries[index] = replacement;
                } else {
                    let mut entry = entry.clone();
                    entry.order = entries.len() as u64;
                    seen.insert(entry.entry_id.0.clone(), entries.len());
                    entries.push(entry);
                }
            }
        }
        Self::build(session_id, segment_id, entries.len() as u64, entries)
    }
}

impl CapturedHistoryEntry {
    pub(super) fn selected(&self, order: u64) -> Self {
        if self.history.is_some() {
            return Self {
                use_policy: self.use_policy,
                item: None,
                history: self.history.clone(),
                order,
                segment: self.segment.clone(),
                entry_id: self.entry_id.clone(),
                origin: self.origin.clone(),
                dto: OnceLock::new(),
                original: self.original.clone(),
                source: self.source.clone(),
                policy_override: self.policy_override,
                attachment_count_override: self.attachment_count_override,
            };
        }
        let mut selected = self.clone();
        selected.order = order;
        if let Some(dto) = selected.dto.get_mut() {
            dto.order = order;
        }
        selected
    }

    pub(super) fn portable(dto: CaptureEntryDto) -> Self {
        Self {
            use_policy: Some(protocol::SessionEntryUsePolicy {
                observation_readable: dto.policy.observation_readable,
                memory_evidence: dto.policy.memory_evidence,
            }),
            item: dto.body.to_item(),
            history: None,
            order: dto.order,
            segment: dto.source.segment_id.clone(),
            entry_id: crate::LoggedSessionHistoryEntryId(dto.entry_id.clone()),
            origin: dto.source.provenance.clone(),
            dto: OnceLock::from(dto),
            original: None,
            source: None,
            policy_override: None,
            attachment_count_override: None,
        }
    }
    pub(super) fn source(&self) -> CaptureSource {
        if let Some(original) = &self.original {
            return original.source();
        }
        if let Some(source) = &self.source {
            return source.clone();
        }
        if let Some(dto) = self.dto.get() {
            return dto.source.clone();
        }
        let (history, position) = self.history.as_ref().expect("history source");
        let entry = &history.entries()[*position];
        CaptureSource {
            segment_id: self.segment.clone(),
            entry_index: *position as u64,
            provenance: self.origin.clone(),
            history_origin: Some(entry.annotation.origin.clone()),
            derived_from: entry
                .annotation
                .derivation
                .as_ref()
                .map(|d| d.sources.iter().map(|id| id.0.clone()).collect())
                .unwrap_or_default(),
        }
    }
}

/// Rendering never allocates a full body before applying the return-byte budget.
pub(super) struct BoundedText {
    text: String,
    limit: usize,
    truncated: bool,
}
impl BoundedText {
    pub(super) fn new(limit: usize) -> Self {
        Self {
            text: String::new(),
            limit,
            truncated: false,
        }
    }
    pub(super) fn finish(self) -> RenderedText {
        let Self {
            mut text,
            limit,
            truncated,
        } = self;
        let marker = "… [truncated]";
        if truncated {
            let keep = limit.saturating_sub(marker.len());
            let mut end = keep.min(text.len());
            while !text.is_char_boundary(end) {
                end -= 1;
            }
            text.truncate(end);
        }
        let projection_prefix_bytes = text.len();
        if truncated && limit >= marker.len() {
            text.push_str(marker);
        }
        RenderedText {
            text,
            truncated,
            projection_prefix_bytes,
            tool_body: None,
        }
    }
}
impl std::fmt::Write for BoundedText {
    fn write_str(&mut self, text: &str) -> std::fmt::Result {
        // A later field must not fill the gap left by a split UTF-8 character.
        if self.truncated {
            return Ok(());
        }
        let remaining = self.limit.saturating_sub(self.text.len());
        let mut end = text.len().min(remaining);
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        self.text.push_str(&text[..end]);
        self.truncated = end < text.len();
        Ok(())
    }
}

pub(super) struct RenderedText {
    pub(super) text: String,
    pub(super) truncated: bool,
    pub(super) projection_prefix_bytes: usize,
    pub(super) tool_body: Option<super::ToolBodyProjection>,
}

impl SessionCapture {
    /// Assemble already-adopted committed views under the Host's common replay
    /// fence. Validate all logical identities before public policy projection,
    /// including a later hidden version; exclusion is not a collision bypass.
    pub fn from_adopted_history_views(
        session_id: impl Into<String>,
        segment_id: impl Into<String>,
        views: Vec<(String, Arc<agen::History<SessionHistoryMetadata>>)>,
        corrected_entries: &std::collections::HashSet<String>,
    ) -> Result<Self, CaptureError> {
        if views.len() > 256 {
            return Err(CaptureError::ResourceLimit {
                phase: "capture",
                dimension: "segments",
                limit: 256,
                used: views.len(),
                lower_bound: false,
            });
        }
        let count = views.iter().fold(0usize, |sum, (_, history)| {
            sum.saturating_add(history.len())
        });
        check_entry_budget(count, CaptureReadLimits::default())?;
        let mut seen =
            std::collections::HashMap::<&str, &HistoryEntry<SessionHistoryMetadata>>::new();
        for (_, history) in &views {
            for entry in history.entries() {
                if let Some(previous) = seen.get(entry.annotation.entry_id.0.as_str()) {
                    if previous.annotation != entry.annotation {
                        return Err(CaptureError::Invalid("adopted entry metadata collision"));
                    }
                    if previous.item != entry.item
                        && (!corrected_entries.contains(&entry.annotation.entry_id.0)
                            || !matches!((&previous.item,&entry.item),(Item::ToolResult {call_id:a,..},Item::ToolResult {call_id:b,..}) if a==b))
                    {
                        return Err(CaptureError::Invalid("adopted entry version collision"));
                    }
                }
                seen.insert(&entry.annotation.entry_id.0, entry);
            }
        }
        drop(seen);
        let session_id = session_id.into();
        let segment_id = segment_id.into();
        let captures = views
            .into_iter()
            .map(|(segment, history)| Self::from_history_view(session_id.clone(), segment, history))
            .collect::<Result<Vec<_>, _>>()?;
        Self::from_adopted_lineage(session_id, segment_id, captures)
    }
}
