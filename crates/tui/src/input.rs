//! Multiline input buffer storing characters and typed references as an Atom sequence.
//!
//! Paste, Feature invocation, and attachment chips are indivisible; the cursor sits
//! between Atoms. Display placeholders are separate from outgoing Segments; pasted
//! content expands to its original body on send. Raw slash text and paste are not
//! inferred to be Feature calls; only confirmed invocations are sent as typed input.

use std::{
    cell::RefCell,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use ratatui::style::{Color, Style};
use ratatui::text::{Line, Span};
use unicode_width::UnicodeWidthChar;

pub const MAX_PLAIN_TEXT_PASTE_CHARS: usize = 50;
pub const MAX_PLAIN_TEXT_PASTE_LOGICAL_LINES: usize = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PasteMeasurement {
    pub chars: usize,
    pub logical_lines: usize,
}

impl PasteMeasurement {
    pub fn presentation(self) -> PastePresentation {
        if self.chars <= MAX_PLAIN_TEXT_PASTE_CHARS
            && self.logical_lines <= MAX_PLAIN_TEXT_PASTE_LOGICAL_LINES
        {
            PastePresentation::Text
        } else {
            PastePresentation::Chip
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PastePresentation {
    Text,
    Chip,
}

pub fn measure_paste(content: &str) -> PasteMeasurement {
    PasteMeasurement {
        chars: content.chars().count(),
        logical_lines: logical_line_count(content),
    }
}

/// Empty content has zero logical lines. Otherwise LF, lone CR, and CRLF each
/// advance one line; a CRLF pair is one break rather than two.
pub fn logical_line_count(content: &str) -> usize {
    if content.is_empty() {
        return 0;
    }

    let mut lines = 1;
    let mut chars = content.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '\r' => {
                if chars.peek() == Some(&'\n') {
                    chars.next();
                }
                lines += 1;
            }
            '\n' => lines += 1,
            _ => {}
        }
    }
    lines
}

#[derive(Debug, Clone)]
pub struct PasteRef {
    pub id: u32,
    pub chars: usize,
    pub lines: usize,
    pub content: String,
}

impl PasteRef {
    pub fn label(&self) -> String {
        format!(
            "[Clipboard #{} | {} chars, {} lines]",
            self.id, self.chars, self.lines
        )
    }
}

/// `@<path>` chip — confirmed completion of a file-system reference.
/// Directories remain valid chips because Worker resolves normal directory refs
/// to shallow `[Dir: <path>]` listings at submit time.
#[derive(Debug, Clone)]
pub struct FileRefAtom {
    pub path: String,
}

impl FileRefAtom {
    pub fn label(&self) -> String {
        format!("@{}", self.path)
    }
}

/// A new Flow start request, never an implicit continuation or replacement.
/// Continue the pinned active Flow with normal text and no Flow atom.
#[derive(Debug, Clone)]
pub struct FlowRefAtom {
    pub selector: String,
}

impl FlowRefAtom {
    pub fn label(&self) -> String {
        format!("[Start Flow: {}]", self.selector)
    }
}

#[derive(Debug, Clone)]
pub struct FeatureInvokeAtom {
    pub invocation: protocol::FeatureInvocation,
}

impl FeatureInvokeAtom {
    pub fn label(&self) -> String {
        self.invocation.display_input()
    }
}

#[derive(Debug, Clone)]
pub enum Atom {
    Char(char),
    Unknown,
    AttachmentStage {
        id: String,
        file_name: String,
        failed: bool,
    },
    Paste(PasteRef),
    PasteArtifact(protocol::PasteArtifactRef),
    UploadedFile(protocol::UploadedFileRef),
    FileRef(FileRefAtom),
    FeatureInvoke(FeatureInvokeAtom),
    FlowRef(FlowRefAtom),
}

impl Atom {
    /// Style + visible label for atoms that render as a single
    /// indivisible chip. Returns `None` for `Atom::Char`.
    fn chip(&self) -> Option<(Style, String)> {
        match self {
            Atom::Char(_) => None,
            Atom::Unknown => Some((
                Style::default().fg(Color::Red),
                "[unknown input segment]".into(),
            )),
            Atom::AttachmentStage {
                file_name, failed, ..
            } => Some((
                Style::default().fg(Color::Cyan),
                format!(
                    "[Attached {file_name} | {}]",
                    if *failed {
                        "failed; Alt+Enter retries"
                    } else {
                        "uploading"
                    }
                ),
            )),
            Atom::Paste(p) => Some((Style::default().fg(Color::Magenta), p.label())),
            Atom::PasteArtifact(artifact) => Some((
                Style::default().fg(Color::Magenta),
                format!(
                    "[Paste artifact {} | {} chars, {} lines, {}, {}, created {} ms]",
                    artifact.artifact_id,
                    artifact.char_count,
                    artifact.line_count,
                    artifact.media_type.as_str(),
                    artifact.availability.as_str(),
                    artifact.created_at_ms
                ),
            )),
            Atom::UploadedFile(file) => Some((
                Style::default().fg(Color::Cyan),
                format!(
                    "[Attached {} | {} bytes, ready]",
                    file.file_name, file.byte_len
                ),
            )),
            Atom::FileRef(r) => Some((Style::default().fg(Color::Cyan), r.label())),
            Atom::FeatureInvoke(invocation) => {
                Some((Style::default().fg(Color::Yellow), invocation.label()))
            }
            Atom::FlowRef(r) => Some((Style::default().fg(Color::Yellow), r.label())),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AtomClass {
    Word(WordKind),
    Sep,
    /// Indivisible chip — paste / file ref. Word motion treats one chip as one unit; deletion
    /// removes the whole atom.
    Chip,
}

/// Sub-classification of word atoms. A run of equal `WordKind` is one word;
/// a kind switch is a word boundary. Lets `Ctrl+Left/Right` step over
/// runs of hiragana/katakana/han/ASCII independently when they sit adjacent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WordKind {
    Ascii,
    Hiragana,
    Katakana,
    Han,
    Other,
}

fn atom_class(atom: &Atom) -> AtomClass {
    match atom {
        Atom::Char(c) => char_class(*c),
        Atom::Unknown
        | Atom::AttachmentStage { .. }
        | Atom::Paste(_)
        | Atom::PasteArtifact(_)
        | Atom::UploadedFile(_)
        | Atom::FileRef(_)
        | Atom::FeatureInvoke(_)
        | Atom::FlowRef(_) => AtomClass::Chip,
    }
}

fn char_class(c: char) -> AtomClass {
    if c.is_ascii_alphanumeric() || c == '_' {
        return AtomClass::Word(WordKind::Ascii);
    }
    let cp = c as u32;
    match cp {
        0x3040..=0x309F => AtomClass::Word(WordKind::Hiragana),
        0x30A0..=0x30FF | 0x31F0..=0x31FF | 0xFF65..=0xFF9F => AtomClass::Word(WordKind::Katakana),
        0x3400..=0x4DBF | 0x4E00..=0x9FFF | 0xF900..=0xFAFF | 0x20000..=0x2FFFF => {
            AtomClass::Word(WordKind::Han)
        }
        _ if c.is_alphanumeric() => AtomClass::Word(WordKind::Other),
        _ => AtomClass::Sep,
    }
}

fn first_unquoted_char(value: &str, target: char) -> Option<usize> {
    unquoted_char_indices(value).find_map(|(index, ch)| (ch == target).then_some(index))
}

fn last_unquoted_char(value: &str, target: char) -> Option<usize> {
    unquoted_char_indices(value)
        .filter_map(|(index, ch)| (ch == target).then_some(index))
        .last()
}

fn unquoted_char_indices(value: &str) -> impl Iterator<Item = (usize, char)> + '_ {
    let mut quoted = false;
    let mut escaped = false;
    value.char_indices().filter(move |(_, ch)| {
        if !escaped && *ch == '"' {
            quoted = !quoted;
            escaped = false;
            return false;
        }
        let visible = !quoted;
        escaped = quoted && !escaped && *ch == '\\';
        if *ch != '\\' {
            escaped = false;
        }
        visible
    })
}

#[derive(Clone)]
struct SelectedInvocation {
    start: usize,
    descriptor: protocol::FeatureInvocationDescriptor,
    invocation_id: String,
}

/// A pending completion is cancelled by the first subsequent input/cursor edit.
/// Returning to identical text does not revive that request.
#[derive(Debug, Clone)]
pub(crate) struct CompletionInputWatch(Arc<AtomicBool>);

impl CompletionInputWatch {
    pub(crate) fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::Relaxed)
    }
}

pub struct InputBuffer {
    pending_completion: RefCell<Option<Arc<AtomicBool>>>,
    atoms: Vec<Atom>,
    selected_invocations: Vec<SelectedInvocation>,
    removed_attachment_stages: Vec<String>,
    /// Insertion point in `0..=atoms.len()`.
    cursor: usize,
    /// Top wrapped row of the visible composer viewport.
    scroll_offset: usize,
    /// Uploaded draft chips removed by explicit editing and awaiting client-side cleanup.
    removed_uploaded_files: Vec<protocol::UploadedFileRef>,
    /// Monotonic counter reused across the TUI process lifetime.
    next_paste_id: u32,
}

impl Default for InputBuffer {
    fn default() -> Self {
        Self {
            pending_completion: RefCell::new(None),
            atoms: Vec::new(),
            selected_invocations: Vec::new(),
            removed_attachment_stages: Vec::new(),
            cursor: 0,
            scroll_offset: 0,
            removed_uploaded_files: Vec::new(),
            next_paste_id: 1,
        }
    }
}

impl Drop for InputBuffer {
    fn drop(&mut self) {
        self.cancel_completion_on_edit();
    }
}

impl InputBuffer {
    pub(crate) fn watch_completion_input(&self) -> CompletionInputWatch {
        CompletionInputWatch(Arc::clone(
            self.pending_completion
                .borrow_mut()
                .get_or_insert_with(|| Arc::new(AtomicBool::new(false))),
        ))
    }

    fn cancel_completion_on_edit(&mut self) {
        if let Some(pending) = self.pending_completion.get_mut().take() {
            pending.store(true, Ordering::Relaxed);
        }
    }

    pub fn new() -> Self {
        Self::default()
    }

    pub fn clear(&mut self) {
        self.cancel_completion_on_edit();
        self.selected_invocations.clear();
        self.atoms.clear();
        self.cursor = 0;
        self.scroll_offset = 0;
    }

    pub fn is_empty(&self) -> bool {
        self.atoms.is_empty()
    }

    pub fn cursor_at_start(&self) -> bool {
        self.cursor == 0
    }

    pub fn cursor_at_end(&self) -> bool {
        self.cursor == self.atoms.len()
    }

    /// Replace the whole composer with protocol segments previously emitted
    /// by [`submit_segments`](Self::submit_segments), preserving typed chips
    /// and placing the cursor at the end of the restored input.
    pub fn replace_with_segments(&mut self, segments: &[protocol::Segment]) {
        self.cancel_completion_on_edit();
        self.selected_invocations.clear();
        self.atoms.clear();
        for segment in segments {
            match segment {
                protocol::Segment::Text { content } => {
                    self.atoms.extend(content.chars().map(Atom::Char));
                }
                protocol::Segment::Paste {
                    id,
                    chars,
                    lines,
                    content,
                } => {
                    self.next_paste_id = self.next_paste_id.max(id.saturating_add(1).max(1));
                    self.atoms.push(Atom::Paste(PasteRef {
                        id: *id,
                        chars: *chars as usize,
                        lines: *lines as usize,
                        content: content.clone(),
                    }));
                }
                protocol::Segment::PasteArtifact { artifact } => {
                    self.atoms.push(Atom::PasteArtifact(artifact.clone()));
                }
                protocol::Segment::UploadedFile { file } => {
                    self.atoms.push(Atom::UploadedFile(file.clone()));
                }
                protocol::Segment::FileRef { path } => {
                    self.atoms
                        .push(Atom::FileRef(FileRefAtom { path: path.clone() }));
                }
                protocol::Segment::FeatureInvoke { invocation } => {
                    self.atoms.push(Atom::FeatureInvoke(FeatureInvokeAtom {
                        invocation: invocation.clone(),
                    }));
                }
                protocol::Segment::Flow { selector } => {
                    self.atoms.push(Atom::FlowRef(FlowRefAtom {
                        selector: selector.clone(),
                    }));
                }
                protocol::Segment::Unknown => {
                    self.atoms.push(Atom::Unknown);
                }
            }
        }
        self.cursor = self.atoms.len();
    }

    pub fn insert_char(&mut self, c: char) {
        self.cancel_completion_on_edit();
        self.adjust_selection(self.cursor, self.cursor, 1);
        self.atoms.insert(self.cursor, Atom::Char(c));
        self.cursor += 1;
    }

    pub fn insert_str(&mut self, text: &str) {
        for c in text.chars() {
            self.insert_char(c);
        }
    }

    pub fn plain_text(&self) -> String {
        let mut text = String::new();
        for atom in &self.atoms {
            match atom {
                Atom::Char(c) => text.push(*c),
                Atom::Unknown => text.push_str("[unknown input segment]"),
                Atom::AttachmentStage { file_name, .. } => {
                    text.push_str(&format!("[Staging {file_name}]"))
                }
                Atom::Paste(paste) => text.push_str(&paste.content),
                Atom::PasteArtifact(artifact) => {
                    text.push_str(&protocol::Segment::flatten_to_text(&[
                        protocol::Segment::PasteArtifact {
                            artifact: artifact.clone(),
                        },
                    ]))
                }
                Atom::UploadedFile(file) => {
                    text.push_str(&format!("[Attached file: {}]", file.file_name));
                }
                Atom::FileRef(file) => text.push_str(&file.path),
                Atom::FeatureInvoke(invocation) => text.push_str(&invocation.label()),
                Atom::FlowRef(flow) => text.push_str(&flow.selector),
            }
        }
        text
    }

    pub fn insert_newline(&mut self) {
        self.insert_char('\n');
    }

    pub fn insert_paste(&mut self, content: String) {
        self.cancel_completion_on_edit();
        let measurement = measure_paste(&content);
        if measurement.presentation() == PastePresentation::Text {
            self.insert_str(&content);
            return;
        }

        let id = self.next_paste_id;
        self.next_paste_id = self.next_paste_id.wrapping_add(1);
        self.adjust_selection(self.cursor, self.cursor, 1);
        self.atoms.insert(
            self.cursor,
            Atom::Paste(PasteRef {
                id,
                chars: measurement.chars,
                lines: measurement.logical_lines,
                content,
            }),
        );
        self.cursor += 1;
    }

    #[cfg(test)]
    pub fn insert_uploaded_file(&mut self, file: protocol::UploadedFileRef) {
        self.cancel_completion_on_edit();
        self.adjust_selection(self.cursor, self.cursor, 1);
        self.atoms.insert(self.cursor, Atom::UploadedFile(file));
        self.cursor += 1;
    }

    // Selections belong to an exact occurrence, never to all text matching a name.
    fn adjust_selection(&mut self, start: usize, end: usize, inserted: usize) {
        self.selected_invocations.retain_mut(|selection| {
            if start < end && (start..end).contains(&selection.start) {
                return false;
            }
            if selection.start >= end {
                selection.start = selection.start - (end - start) + inserted;
            }
            true
        });
    }

    pub fn select_feature_invocation(
        &mut self,
        start: usize,
        descriptor: protocol::FeatureInvocationDescriptor,
    ) {
        self.cancel_completion_on_edit();
        self.selected_invocations
            .retain(|selection| selection.start != start);
        self.selected_invocations.push(SelectedInvocation {
            start,
            descriptor,
            invocation_id: protocol::new_submission_request_id(),
        });
    }

    pub fn has_selected_feature_invocations(&self) -> bool {
        !self.selected_invocations.is_empty()
    }

    pub fn retry_attachment_stage(&mut self, id: &str) {
        self.cancel_completion_on_edit();
        for atom in &mut self.atoms {
            if let Atom::AttachmentStage {
                id: stage_id,
                failed,
                ..
            } = atom
            {
                if stage_id == id {
                    *failed = false;
                }
            }
        }
    }

    pub fn finalize_feature_invocations(&mut self) -> Result<(), String> {
        // Validate first so invalid arguments cannot partially chip a draft.
        let mut parsed = Vec::new();
        for selection in &self.selected_invocations {
            let text = self.atoms[selection.start..]
                .iter()
                .take_while(|atom| matches!(atom, Atom::Char(_)))
                .filter_map(|atom| {
                    if let Atom::Char(ch) = atom {
                        Some(*ch)
                    } else {
                        None
                    }
                })
                .collect::<String>();
            let invocation = protocol::parse_feature_invocation(
                &text,
                0,
                &selection.descriptor,
                selection.invocation_id.clone(),
            )
            .map_err(|error| error.to_string())?;
            parsed.push((
                selection.start,
                text[..invocation.end].chars().count(),
                invocation.invocation,
            ));
        }
        parsed.sort_by_key(|(start, _, _)| std::cmp::Reverse(*start));
        for (start, count, invocation) in parsed {
            self.replace_atoms(
                start,
                start + count,
                vec![Atom::FeatureInvoke(FeatureInvokeAtom { invocation })],
            );
        }
        Ok(())
    }

    fn replace_atoms(&mut self, start: usize, end: usize, atoms: Vec<Atom>) {
        self.cancel_completion_on_edit();
        let inserted = atoms.len();
        self.adjust_selection(start, end, inserted);
        let removed = self.atoms.splice(start..end, atoms).collect::<Vec<_>>();
        for atom in removed {
            self.record_removed_atom(atom);
        }
        if self.cursor >= end {
            self.cursor = self.cursor - (end - start) + inserted;
        } else if self.cursor > start {
            self.cursor = start + inserted;
        }
    }

    pub fn adjacent_feature_invocation(&self) -> Option<protocol::FeatureInvocation> {
        [self.cursor.checked_sub(1), Some(self.cursor)]
            .into_iter()
            .flatten()
            .find_map(|index| match self.atoms.get(index) {
                Some(Atom::FeatureInvoke(atom)) => Some(atom.invocation.clone()),
                _ => None,
            })
    }

    pub fn edit_feature_invocation(
        &mut self,
        id: &str,
        descriptor: protocol::FeatureInvocationDescriptor,
    ) -> bool {
        let Some((index, invocation)) =
            self.atoms
                .iter()
                .enumerate()
                .find_map(|(index, atom)| match atom {
                    Atom::FeatureInvoke(atom) if atom.invocation.invocation_id == id => {
                        Some((index, atom.invocation.clone()))
                    }
                    _ => None,
                })
        else {
            return false;
        };
        if invocation.identity != descriptor.identity {
            return false;
        }
        let text = invocation.display_input();
        self.replace_atoms(index, index + 1, text.chars().map(Atom::Char).collect());
        self.cursor = index + text.chars().count() - 1;
        self.selected_invocations.push(SelectedInvocation {
            start: index,
            descriptor,
            invocation_id: invocation.invocation_id,
        });
        true
    }

    pub fn stage_attachment(&mut self, invocation_id: &str, id: String, file_name: String) -> bool {
        let Some(index) = self.atoms.iter().position(|atom| matches!(atom, Atom::FeatureInvoke(atom) if atom.invocation.invocation_id == invocation_id)) else { return false; };
        self.replace_atoms(
            index,
            index + 1,
            vec![Atom::AttachmentStage {
                id,
                file_name,
                failed: false,
            }],
        );
        true
    }

    pub fn has_attachment_stages(&self) -> bool {
        self.atoms
            .iter()
            .any(|atom| matches!(atom, Atom::AttachmentStage { .. }))
    }

    pub fn attachment_stage_ids(&self) -> Vec<String> {
        self.atoms
            .iter()
            .filter_map(|atom| {
                if let Atom::AttachmentStage { id, .. } = atom {
                    Some(id.clone())
                } else {
                    None
                }
            })
            .collect()
    }

    pub fn adjacent_failed_attachment(&self) -> Option<String> {
        [self.cursor.checked_sub(1), Some(self.cursor)]
            .into_iter()
            .flatten()
            .find_map(|index| match self.atoms.get(index) {
                Some(Atom::AttachmentStage {
                    id, failed: true, ..
                }) => Some(id.clone()),
                _ => None,
            })
    }

    pub fn finish_attachment_stage(
        &mut self,
        id: &str,
        file: Option<protocol::UploadedFileRef>,
    ) -> bool {
        self.cancel_completion_on_edit();
        let Some(index) = self.atoms.iter().position(
            |atom| matches!(atom, Atom::AttachmentStage { id: stage_id, .. } if stage_id == id),
        ) else {
            return false;
        };
        if let Some(file) = file {
            self.atoms[index] = Atom::UploadedFile(file);
        } else if let Atom::AttachmentStage { failed, .. } = &mut self.atoms[index] {
            *failed = true;
        }
        true
    }

    pub fn take_removed_attachment_stages(&mut self) -> Vec<String> {
        std::mem::take(&mut self.removed_attachment_stages)
    }

    /// Replace `atoms[start..self.cursor]` (the in-flight `@<typed>` /
    /// active `@<typed>` file token) with the corresponding chip atom
    /// and place the cursor right after the chip. Used by the completion
    /// confirm path.
    pub fn replace_with_file_ref(&mut self, start: usize, path: String) {
        self.replace_atoms(
            start,
            self.cursor,
            vec![Atom::FileRef(FileRefAtom { path })],
        );
        self.cursor = start + 1;
    }

    /// Replace `atoms[start..self.cursor]` with the chars of `text`,
    /// leaving cursor at the end of the inserted run. Used by the Tab
    /// completion path: the popup-selected entry is inserted as raw
    /// text (not a chip) so the user can keep typing — e.g. drill into
    /// a directory whose value ends with `/`.
    pub fn char_at(&self, index: usize) -> Option<char> {
        match self.atoms.get(index) {
            Some(Atom::Char(ch)) => Some(*ch),
            _ => None,
        }
    }

    pub fn replace_with_text_at(&mut self, start: usize, text: &str) {
        self.replace_atoms(start, self.cursor, text.chars().map(Atom::Char).collect());
        self.cursor = start + text.chars().count();
    }

    pub fn can_complete_argument_name(&self, prefix_start: usize) -> bool {
        let mut before = prefix_start;
        while self.char_at(before).is_some_and(char::is_whitespace) {
            let Some(previous) = before.checked_sub(1) else {
                return false;
            };
            before = previous;
        }
        matches!(self.char_at(before), Some('(' | ','))
    }

    pub fn replace_feature_name_completion(&mut self, start: usize, text: &str) {
        let mut end = self.cursor;
        while self
            .char_at(end)
            .is_some_and(|ch| ch.is_ascii_alphanumeric() || ch == '-')
        {
            end += 1;
        }
        if self.char_at(end) == Some('(') {
            end += 1;
        }
        self.replace_atoms(start, end, text.chars().map(Atom::Char).collect());
        self.cursor = start + text.chars().count();
    }

    pub fn replace_argument_completion(&mut self, start: usize, text: &str) {
        // Replace the whole value including an existing closing quote when editing its middle.
        let mut end = self.cursor;
        let quoted = self.char_at(start) == Some('"');
        let mut escaped = false;
        while let Some(ch) = self.char_at(end) {
            if !quoted && (ch == ',' || ch == ')' || ch.is_whitespace()) {
                break;
            }
            end += 1;
            if quoted && !escaped && ch == '"' {
                break;
            }
            escaped = ch == '\\' && !escaped;
            if ch != '\\' {
                escaped = false;
            }
        }
        if quoted && self.char_at(end.saturating_sub(1)) != Some('"') {
            end = self.cursor;
        }
        self.replace_atoms(start, end, text.chars().map(Atom::Char).collect());
        self.cursor = start + text.chars().count();
    }

    pub fn pending_feature_argument_completion(
        &self,
        descriptors: &[protocol::FeatureInvocationDescriptor],
    ) -> Option<(
        protocol::CompletionKind,
        usize,
        String,
        protocol::CompletionContext,
    )> {
        if self.cursor == 0 {
            return None;
        }
        let selection = self
            .selected_invocations
            .iter()
            .filter(|selected| selected.start < self.cursor)
            .max_by_key(|selected| selected.start)?;
        let run_start = selection.start;
        let descriptor = &selection.descriptor;
        if !descriptors
            .iter()
            .any(|candidate| candidate.identity == descriptor.identity)
        {
            return None;
        }
        let invocation = self.atoms[run_start..self.cursor]
            .iter()
            .map(|atom| match atom {
                Atom::Char(ch) => Some(*ch),
                _ => None,
            })
            .collect::<Option<String>>()?;
        let open = invocation.find('(')?;
        let arguments = &invocation[open + 1..];
        if first_unquoted_char(arguments, ')').is_some() {
            return None;
        }
        let current_start = last_unquoted_char(arguments, ',').map_or(0, |index| index + 1);
        let current = &arguments[current_start..];
        let leading = current.len() - current.trim_start().len();
        let current = &current[leading..];
        let (argument, prefix_offset, mut prefix) =
            if let Some(equal) = first_unquoted_char(current, '=') {
                let name = current[..equal].trim();
                let mut value = &current[equal + 1..];
                let mut offset = equal + 1;
                let value_leading = value.len() - value.trim_start().len();
                value = value.trim_start();
                offset += value_leading;
                if let Some(unquoted) = value.strip_prefix('"') {
                    value = unquoted;
                    offset += 1;
                }
                (Some(name.to_string()), offset, value.to_string())
            } else {
                let mut previous_start = 0;
                let mut position = 0;
                for comma in unquoted_char_indices(&arguments[..current_start])
                    .filter_map(|(index, ch)| (ch == ',').then_some(index))
                {
                    if first_unquoted_char(&arguments[previous_start..comma], '=').is_none() {
                        position += 1;
                    }
                    previous_start = comma + 1;
                }
                let positional = descriptor
                    .arguments
                    .iter()
                    .find(|argument| argument.position == Some(position));
                if (current.is_empty() && positional.is_none())
                    || (current.bytes().all(|byte| {
                        byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_'
                    }) && positional.is_none())
                {
                    (None, 0, current.to_string())
                } else {
                    let mut value = current;
                    let mut offset = 0;
                    if let Some(unquoted) = value.strip_prefix('"') {
                        value = unquoted;
                        offset = 1;
                    }
                    (
                        positional.map(|argument| argument.name.clone()),
                        offset,
                        value.to_string(),
                    )
                }
            };
        if prefix_offset > 0 && current[..prefix_offset].ends_with('"') {
            if serde_json::from_str::<String>(&format!("\"{}", prefix)).is_ok() {
                return None;
            }
            prefix = serde_json::from_str::<String>(&format!("\"{}\"", prefix)).ok()?;
        }
        let prefix_start = run_start
            + invocation[..open + 1].chars().count()
            + arguments[..current_start + leading].chars().count()
            + current[..prefix_offset].chars().count();
        Some((
            protocol::CompletionKind::FeatureArgument,
            prefix_start.saturating_sub(1),
            prefix,
            protocol::CompletionContext {
                invocation: descriptor.identity.clone(),
                argument,
            },
        ))
    }

    /// If the cursor is currently inside a `@<typed>` /
    /// `/<typed>` token that satisfies the trigger rules, return the
    /// kind, the index of the leading sigil atom, and the typed text
    /// after the sigil (sigil itself excluded).
    ///
    /// Trigger rules:
    /// - The sigil (`@` / `#`) must be preceded by start-of-input,
    ///   whitespace, or another chip atom — otherwise this is normal
    ///   text (e.g. the `/` in `src/main.rs` is not a completion trigger).
    /// - Whitespace, newlines and chip atoms invalidate an in-flight
    ///   token — `@foo /` closes the `@foo` candidate as soon as the
    ///   space lands.
    pub fn pending_completion_prefix(&self) -> Option<(protocol::CompletionKind, usize, String)> {
        if self.cursor == 0 {
            return None;
        }
        let mut typed = String::new();
        for i in (0..self.cursor).rev() {
            match &self.atoms[i] {
                Atom::Char(c) => {
                    if c.is_whitespace() {
                        return None;
                    }
                    let kind = match c {
                        '@' => Some(protocol::CompletionKind::File),
                        '/' if !typed.contains(['(', ')', '=', ',']) => {
                            Some(protocol::CompletionKind::Feature)
                        }
                        _ => None,
                    };
                    if let Some(k) = kind {
                        let leading_ok = match self.atoms.get(i.wrapping_sub(1)).filter(|_| i > 0) {
                            None => true, // start of input
                            Some(Atom::Char(prev)) => prev.is_whitespace(),
                            Some(_) => true, // chip
                        };
                        if leading_ok {
                            return Some((k, i, typed));
                        }
                    }
                    typed.insert(0, *c);
                }
                _ => {
                    // Chip atoms cannot appear inside a candidate token.
                    return None;
                }
            }
        }
        None
    }

    pub fn take_removed_uploaded_files(&mut self) -> Vec<protocol::UploadedFileRef> {
        std::mem::take(&mut self.removed_uploaded_files)
    }

    fn record_removed_atom(&mut self, atom: Atom) {
        match atom {
            Atom::UploadedFile(file) => self.removed_uploaded_files.push(file),
            Atom::AttachmentStage { id, .. } => self.removed_attachment_stages.push(id),
            _ => {}
        }
    }

    pub fn delete_before(&mut self) {
        if self.cursor == 0 {
            return;
        }
        self.cursor -= 1;
        self.replace_atoms(self.cursor, self.cursor + 1, Vec::new());
    }

    pub fn delete_after(&mut self) {
        if self.cursor < self.atoms.len() {
            self.replace_atoms(self.cursor, self.cursor + 1, Vec::new());
        }
    }

    /// Delete one word backward — the same span [`Self::move_word_left`] would
    /// jump over.
    pub fn delete_word_before(&mut self) {
        let end = self.cursor;
        self.move_word_left();
        let start = self.cursor;
        self.replace_atoms(start, end, Vec::new());
    }

    pub fn move_left(&mut self) {
        self.cancel_completion_on_edit();
        self.cursor = self.cursor.saturating_sub(1);
    }

    pub fn move_right(&mut self) {
        self.cancel_completion_on_edit();
        self.cursor = (self.cursor + 1).min(self.atoms.len());
    }

    /// Move backward by one word. Skips a run of separators, then a run of
    /// atoms sharing the same [`AtomClass`] — so `Word(Hiragana)` next to
    /// `Word(Han)` are separate blocks, and a `Paste` atom is its own block.
    pub fn move_word_left(&mut self) {
        self.cancel_completion_on_edit();
        while self.cursor > 0 && atom_class(&self.atoms[self.cursor - 1]) == AtomClass::Sep {
            self.cursor -= 1;
        }
        if self.cursor == 0 {
            return;
        }
        let kind = atom_class(&self.atoms[self.cursor - 1]);
        while self.cursor > 0 && atom_class(&self.atoms[self.cursor - 1]) == kind {
            self.cursor -= 1;
        }
    }

    /// Move forward by one word. Mirror of [`Self::move_word_left`].
    pub fn move_word_right(&mut self) {
        self.cancel_completion_on_edit();
        while self.cursor < self.atoms.len()
            && atom_class(&self.atoms[self.cursor]) == AtomClass::Sep
        {
            self.cursor += 1;
        }
        if self.cursor == self.atoms.len() {
            return;
        }
        let kind = atom_class(&self.atoms[self.cursor]);
        while self.cursor < self.atoms.len() && atom_class(&self.atoms[self.cursor]) == kind {
            self.cursor += 1;
        }
    }

    pub fn move_start(&mut self) {
        self.cancel_completion_on_edit();
        self.cursor = 0;
    }

    fn logical_line_ranges(&self) -> Vec<(usize, usize)> {
        let mut ranges = Vec::new();
        let mut start = 0;
        let mut index = 0;
        while index < self.atoms.len() {
            let break_len = match self.atoms[index] {
                Atom::Char('\r') => {
                    if matches!(self.atoms.get(index + 1), Some(Atom::Char('\n'))) {
                        2
                    } else {
                        1
                    }
                }
                Atom::Char('\n') => 1,
                _ => {
                    index += 1;
                    continue;
                }
            };
            ranges.push((start, index));
            index += break_len;
            start = index;
        }
        ranges.push((start, self.atoms.len()));
        ranges
    }

    fn logical_line_and_col(&self) -> (Vec<(usize, usize)>, usize, usize) {
        let ranges = self.logical_line_ranges();
        for (line, &(start, end)) in ranges.iter().enumerate() {
            if self.cursor <= end {
                return (ranges, line, self.cursor.saturating_sub(start));
            }
            if let Some(&(next_start, _)) = ranges.get(line + 1)
                && self.cursor < next_start
            {
                return (ranges, line + 1, 0);
            }
        }
        let line = ranges.len().saturating_sub(1);
        let col = self.cursor.saturating_sub(ranges[line].0);
        (ranges, line, col)
    }

    pub fn move_home(&mut self) {
        self.cancel_completion_on_edit();
        let (ranges, line, _) = self.logical_line_and_col();
        self.cursor = ranges[line].0;
    }

    pub fn move_end(&mut self) {
        self.cancel_completion_on_edit();
        let (ranges, line, _) = self.logical_line_and_col();
        self.cursor = ranges[line].1;
    }

    /// Move one logical line up, preserving column (atom count from
    /// current line start). No-op if already on the first line.
    pub fn move_up(&mut self) {
        self.cancel_completion_on_edit();
        let (ranges, line, col) = self.logical_line_and_col();
        if line == 0 {
            return;
        }
        let (start, end) = ranges[line - 1];
        self.cursor = start + col.min(end - start);
    }

    /// Move one logical line down, preserving column.
    pub fn move_down(&mut self) {
        self.cancel_completion_on_edit();
        let (ranges, line, col) = self.logical_line_and_col();
        let Some(&(start, end)) = ranges.get(line + 1) else {
            return;
        };
        self.cursor = start + col.min(end - start);
    }

    /// Build the typed `Vec<Segment>` sent over the protocol. Adjacent
    /// `Atom::Char`s are concatenated into a single `Segment::Text`; each
    /// chip atom (`Paste` / `FileRef`)
    /// becomes a standalone `Segment` so that clients re-rendering an
    /// `Event::UserMessage` see the same indivisible chip rather than a
    /// flattened string.
    pub fn submit_segments(&self) -> Vec<protocol::Segment> {
        let mut out = Vec::new();
        let mut buf = String::new();
        let flush_text = |buf: &mut String, out: &mut Vec<protocol::Segment>| {
            if !buf.is_empty() {
                out.push(protocol::Segment::text(std::mem::take(buf)));
            }
        };
        for a in &self.atoms {
            match a {
                Atom::Char(c) => buf.push(*c),
                Atom::Unknown => {
                    flush_text(&mut buf, &mut out);
                    out.push(protocol::Segment::Unknown);
                }
                // Staging is client-owned and never a submit payload.
                Atom::AttachmentStage { .. } => {}
                Atom::Paste(p) => {
                    flush_text(&mut buf, &mut out);
                    out.push(protocol::Segment::Paste {
                        id: p.id,
                        chars: p.chars as u32,
                        lines: p.lines as u32,
                        content: p.content.clone(),
                    });
                }
                Atom::PasteArtifact(artifact) => {
                    flush_text(&mut buf, &mut out);
                    out.push(protocol::Segment::PasteArtifact {
                        artifact: artifact.clone(),
                    });
                }
                Atom::UploadedFile(file) => {
                    flush_text(&mut buf, &mut out);
                    out.push(protocol::Segment::UploadedFile { file: file.clone() });
                }
                Atom::FileRef(r) => {
                    flush_text(&mut buf, &mut out);
                    out.push(protocol::Segment::FileRef {
                        path: r.path.clone(),
                    });
                }
                Atom::FeatureInvoke(invocation) => {
                    flush_text(&mut buf, &mut out);
                    out.push(protocol::Segment::FeatureInvoke {
                        invocation: invocation.invocation.clone(),
                    });
                }
                Atom::FlowRef(r) => {
                    flush_text(&mut buf, &mut out);
                    out.push(protocol::Segment::Flow {
                        selector: r.selector.clone(),
                    });
                }
            }
        }
        if !buf.is_empty() {
            out.push(protocol::Segment::text(buf));
        }
        out
    }

    /// Visible rendering wrapped to `content_width` display columns, plus
    /// `(row, col)` of the cursor where `col` is a Unicode display column
    /// within the wrapped layout.
    pub fn render(&self, content_width: u16) -> InputRender {
        let w = content_width.max(1) as usize;
        let text_style = Style::default();

        // Row-builder state. `pending` + `pending_width` batch consecutive
        // same-style chars into one Span per flush.
        let mut rows: Vec<Vec<Span<'static>>> = vec![Vec::new()];
        let mut row_width: usize = 0;
        let mut pending = String::new();
        let mut pending_width: usize = 0;
        let mut pending_style = text_style;

        let mut cursor_row: u16 = 0;
        let mut cursor_col: u16 = 0;
        let mut cursor_set = false;
        let mut previous_was_cr = false;

        // Record cursor once, at the point right before `atom` would be
        // placed — accounting for a wrap that the atom itself will cause.
        fn cursor_before(
            leading_width: usize,
            row_width: usize,
            pending_width: usize,
            content_w: usize,
            cur_rows: usize,
        ) -> (u16, u16) {
            let here = row_width + pending_width;
            // If the atom's first-char width would overflow and the row
            // isn't empty, the cursor sits at the start of the wrap row.
            if leading_width > 0 && here + leading_width > content_w && here > 0 {
                (cur_rows as u16, 0)
            } else {
                ((cur_rows - 1) as u16, here as u16)
            }
        }

        for (i, atom) in self.atoms.iter().enumerate() {
            if !cursor_set && i == self.cursor {
                let leading = match atom {
                    Atom::Char('\n' | '\r') => 0,
                    Atom::Char(c) => UnicodeWidthChar::width(*c).unwrap_or(0),
                    other => other
                        .chip()
                        .and_then(|(_, label)| label.chars().next())
                        .and_then(UnicodeWidthChar::width)
                        .unwrap_or(0),
                };
                let (r, c) = cursor_before(leading, row_width, pending_width, w, rows.len());
                cursor_row = r;
                cursor_col = c;
                cursor_set = true;
            }

            match atom {
                Atom::Char('\r') => {
                    flush_pending(
                        &mut pending,
                        &mut pending_width,
                        pending_style,
                        &mut rows,
                        &mut row_width,
                    );
                    rows.push(Vec::new());
                    row_width = 0;
                    previous_was_cr = true;
                }
                Atom::Char('\n') if previous_was_cr => {
                    previous_was_cr = false;
                }
                Atom::Char('\n') => {
                    flush_pending(
                        &mut pending,
                        &mut pending_width,
                        pending_style,
                        &mut rows,
                        &mut row_width,
                    );
                    rows.push(Vec::new());
                    row_width = 0;
                    previous_was_cr = false;
                }
                Atom::Char(c) => {
                    previous_was_cr = false;
                    let cw = UnicodeWidthChar::width(*c).unwrap_or(0);
                    if pending_style != text_style && !pending.is_empty() {
                        flush_pending(
                            &mut pending,
                            &mut pending_width,
                            pending_style,
                            &mut rows,
                            &mut row_width,
                        );
                    }
                    pending_style = text_style;
                    place_char(
                        *c,
                        cw,
                        &mut pending,
                        &mut pending_width,
                        pending_style,
                        &mut rows,
                        &mut row_width,
                        w,
                    );
                }
                other => {
                    previous_was_cr = false;
                    let (chip_style, label) = other.chip().expect("non-char atom has a chip");
                    if pending_style != chip_style && !pending.is_empty() {
                        flush_pending(
                            &mut pending,
                            &mut pending_width,
                            pending_style,
                            &mut rows,
                            &mut row_width,
                        );
                    }
                    pending_style = chip_style;
                    for c in label.chars() {
                        let cw = UnicodeWidthChar::width(c).unwrap_or(0);
                        place_char(
                            c,
                            cw,
                            &mut pending,
                            &mut pending_width,
                            pending_style,
                            &mut rows,
                            &mut row_width,
                            w,
                        );
                    }
                }
            }
        }

        // Flush trailing pending chars.
        flush_pending(
            &mut pending,
            &mut pending_width,
            pending_style,
            &mut rows,
            &mut row_width,
        );

        // Cursor at end-of-buffer.
        if !cursor_set && self.cursor == self.atoms.len() {
            if row_width >= w && w > 0 {
                // Last row is full — land the cursor on a fresh line so
                // it stays visible instead of hanging off the right edge.
                rows.push(Vec::new());
                cursor_row = (rows.len() - 1) as u16;
                cursor_col = 0;
            } else {
                cursor_row = (rows.len() - 1) as u16;
                cursor_col = row_width as u16;
            }
        }

        let lines: Vec<Line<'static>> = rows.into_iter().map(Line::from).collect();

        InputRender {
            lines,
            cursor_row,
            cursor_col,
            viewport_start_row: 0,
        }
    }

    /// Clip a full render to `visible_height` rows, updating the stored
    /// vertical scroll offset just enough to keep the cursor row visible.
    pub fn apply_cursor_viewport(&mut self, render: &mut InputRender, visible_height: u16) {
        let height = visible_height.max(1) as usize;
        let total_rows = render.lines.len().max(1);
        let max_offset = total_rows.saturating_sub(height);
        self.scroll_offset = self.scroll_offset.min(max_offset);

        let cursor_row = render.cursor_row as usize;
        if cursor_row < self.scroll_offset {
            self.scroll_offset = cursor_row;
        } else if cursor_row >= self.scroll_offset.saturating_add(height) {
            self.scroll_offset = cursor_row.saturating_add(1).saturating_sub(height);
        }
        self.scroll_offset = self.scroll_offset.min(max_offset);
        render.apply_viewport(self.scroll_offset, height);
    }
}

/// Append a single char, wrapping to a new row first when it would
/// overflow `content_w`. The row is allowed to hold a single oversized
/// char (e.g. a wide CJK glyph on a 1-column layout) so we never loop.
fn place_char(
    c: char,
    cw: usize,
    pending: &mut String,
    pending_width: &mut usize,
    style: Style,
    rows: &mut Vec<Vec<Span<'static>>>,
    row_width: &mut usize,
    content_w: usize,
) {
    let here = *row_width + *pending_width;
    if here + cw > content_w && here > 0 {
        flush_pending(pending, pending_width, style, rows, row_width);
        rows.push(Vec::new());
        *row_width = 0;
    }
    pending.push(c);
    *pending_width += cw;
}

fn flush_pending(
    pending: &mut String,
    pending_width: &mut usize,
    style: Style,
    rows: &mut [Vec<Span<'static>>],
    row_width: &mut usize,
) {
    if pending.is_empty() {
        return;
    }
    let taken = std::mem::take(pending);
    *row_width += *pending_width;
    *pending_width = 0;
    if let Some(last) = rows.last_mut() {
        last.push(Span::styled(taken, style));
    }
}

pub struct InputRender {
    pub lines: Vec<Line<'static>>,
    pub cursor_row: u16,
    pub cursor_col: u16,
    /// First wrapped row included in `lines` after viewport clipping.
    pub viewport_start_row: u16,
}

impl InputRender {
    fn apply_viewport(&mut self, offset: usize, height: usize) {
        let offset = offset.min(self.lines.len().saturating_sub(1));
        self.viewport_start_row = offset as u16;
        self.cursor_row = self.cursor_row.saturating_sub(self.viewport_start_row);
        let lines = std::mem::take(&mut self.lines);
        self.lines = lines.into_iter().skip(offset).take(height).collect();
        if self.lines.is_empty() {
            self.lines.push(Line::raw(""));
        }
    }
}

#[cfg(test)]
mod render_viewport_tests {
    use super::*;

    fn buf_from(text: &str) -> InputBuffer {
        let mut buf = InputBuffer::new();
        for c in text.chars() {
            buf.insert_char(c);
        }
        buf
    }

    fn render_lines(buf: &mut InputBuffer, width: u16, height: u16) -> Vec<String> {
        let mut render = buf.render(width);
        buf.apply_cursor_viewport(&mut render, height);
        render
            .lines
            .iter()
            .map(|line| {
                line.spans
                    .iter()
                    .map(|span| span.content.as_ref())
                    .collect()
            })
            .collect()
    }

    #[test]
    fn short_input_rendering_stays_unscrolled() {
        let mut buf = buf_from("one\ntwo");
        let mut render = buf.render(20);
        buf.apply_cursor_viewport(&mut render, 5);

        assert_eq!(buf.scroll_offset, 0);
        assert_eq!(render.viewport_start_row, 0);
        assert_eq!(render.cursor_row, 1);
        assert_eq!(render.cursor_col, 3);
        assert_eq!(render_lines(&mut buf, 20, 5), ["one", "two"]);
    }

    #[test]
    fn input_viewport_follows_cursor_at_bottom() {
        let mut buf = buf_from("0\n1\n2\n3\n4");
        let mut render = buf.render(20);
        buf.apply_cursor_viewport(&mut render, 3);

        assert_eq!(buf.scroll_offset, 2);
        assert_eq!(render.viewport_start_row, 2);
        assert_eq!(render.cursor_row, 2);
        assert_eq!(render.cursor_col, 1);
        assert_eq!(render_lines(&mut buf, 20, 3), ["2", "3", "4"]);
    }

    #[test]
    fn input_viewport_scrolls_when_cursor_moves_above_or_below() {
        let mut buf = buf_from("0\n1\n2\n3\n4");
        assert_eq!(render_lines(&mut buf, 20, 3), ["2", "3", "4"]);
        assert_eq!(buf.scroll_offset, 2);

        buf.move_up();
        assert_eq!(render_lines(&mut buf, 20, 3), ["2", "3", "4"]);
        assert_eq!(buf.scroll_offset, 2);

        buf.move_up();
        assert_eq!(render_lines(&mut buf, 20, 3), ["2", "3", "4"]);
        assert_eq!(buf.scroll_offset, 2);

        buf.move_up();
        assert_eq!(render_lines(&mut buf, 20, 3), ["1", "2", "3"]);
        assert_eq!(buf.scroll_offset, 1);

        buf.move_down();
        assert_eq!(render_lines(&mut buf, 20, 3), ["1", "2", "3"]);
        assert_eq!(buf.scroll_offset, 1);

        buf.move_down();
        assert_eq!(render_lines(&mut buf, 20, 3), ["1", "2", "3"]);
        assert_eq!(buf.scroll_offset, 1);

        buf.move_down();
        assert_eq!(render_lines(&mut buf, 20, 3), ["2", "3", "4"]);
        assert_eq!(buf.scroll_offset, 2);
    }

    #[test]
    fn input_viewport_clamps_after_line_deletion() {
        let mut buf = buf_from("0\n1\n2\n3\n4\n5");
        assert_eq!(render_lines(&mut buf, 20, 3), ["3", "4", "5"]);
        assert_eq!(buf.scroll_offset, 3);

        for _ in 0..6 {
            buf.delete_before();
        }
        assert_eq!(render_lines(&mut buf, 20, 3), ["0", "1", "2"]);
        assert_eq!(buf.scroll_offset, 0);
    }
}

#[cfg(test)]
mod paste_policy_tests {
    use super::*;
    use protocol::Segment;
    use serde::Deserialize;

    #[derive(Debug, Deserialize)]
    struct Fixture {
        max_plain_text_chars: usize,
        max_plain_text_logical_lines: usize,
        cases: Vec<FixtureCase>,
    }

    #[derive(Debug, Deserialize)]
    struct FixtureCase {
        name: String,
        parts: Vec<FixturePart>,
        char_count: usize,
        logical_line_count: usize,
        presentation: FixturePresentation,
    }

    #[derive(Debug, Deserialize)]
    struct FixturePart {
        value: String,
        repeat: usize,
    }

    #[derive(Debug, Deserialize, PartialEq, Eq)]
    #[serde(rename_all = "lowercase")]
    enum FixturePresentation {
        Text,
        Chip,
    }

    fn fixture() -> Fixture {
        serde_json::from_str(include_str!(
            "../../../tests/fixtures/composer-paste-policy.json"
        ))
        .expect("shared composer paste policy fixture must be valid")
    }

    fn fixture_content(case: &FixtureCase) -> String {
        case.parts
            .iter()
            .map(|part| part.value.repeat(part.repeat))
            .collect()
    }

    #[test]
    fn tui_follows_shared_paste_presentation_contract() {
        let fixture = fixture();
        assert_eq!(fixture.max_plain_text_chars, MAX_PLAIN_TEXT_PASTE_CHARS);
        assert_eq!(
            fixture.max_plain_text_logical_lines,
            MAX_PLAIN_TEXT_PASTE_LOGICAL_LINES
        );

        for case in fixture.cases {
            let content = fixture_content(&case);
            let measurement = measure_paste(&content);
            let expected_presentation = match case.presentation {
                FixturePresentation::Text => PastePresentation::Text,
                FixturePresentation::Chip => PastePresentation::Chip,
            };
            assert_eq!(measurement.chars, case.char_count, "{} chars", case.name);
            assert_eq!(
                measurement.logical_lines, case.logical_line_count,
                "{} logical lines",
                case.name
            );
            assert_eq!(
                measurement.presentation(),
                expected_presentation,
                "{} presentation",
                case.name
            );
        }
    }

    #[test]
    fn short_paste_is_editable_text_at_the_cursor() {
        let mut buffer = InputBuffer::new();
        buffer.insert_str("ac");
        buffer.move_left();
        buffer.insert_paste("b".to_owned());

        assert_eq!(buffer.plain_text(), "abc");
        assert!(
            buffer
                .atoms
                .iter()
                .all(|atom| matches!(atom, Atom::Char(_)))
        );
        assert_eq!(
            buffer.submit_segments(),
            vec![Segment::text("abc".to_owned())]
        );
    }

    #[test]
    fn short_multiline_paste_preserves_original_line_endings_as_text() {
        let content = "ab\r\ncd\ref";
        let mut buffer = InputBuffer::new();
        buffer.insert_paste(content.to_owned());

        assert_eq!(buffer.plain_text(), content);
        assert!(
            buffer
                .atoms
                .iter()
                .all(|atom| matches!(atom, Atom::Char(_)))
        );
        assert_eq!(
            buffer.submit_segments(),
            vec![Segment::text(content.to_owned())]
        );

        let rendered: Vec<String> = buffer
            .render(80)
            .lines
            .iter()
            .map(|line| {
                line.spans
                    .iter()
                    .map(|span| span.content.as_ref())
                    .collect()
            })
            .collect();
        assert_eq!(rendered, vec!["ab", "cd", "ef"]);

        buffer.move_up();
        assert_eq!(buffer.cursor, 6);
        buffer.move_up();
        assert_eq!(buffer.cursor, 2);
        buffer.move_down();
        assert_eq!(buffer.cursor, 6);
        buffer.move_home();
        assert_eq!(buffer.cursor, 4);
        buffer.move_end();
        assert_eq!(buffer.cursor, 6);
    }

    #[test]
    fn empty_paste_is_a_noop() {
        let mut buffer = InputBuffer::new();
        buffer.insert_str("unchanged");
        let paste_id = buffer.next_paste_id;
        buffer.insert_paste(String::new());

        assert_eq!(buffer.plain_text(), "unchanged");
        assert_eq!(buffer.next_paste_id, paste_id);
    }
}

#[cfg(test)]
mod submit_segments_tests {
    use super::*;
    use protocol::Segment;

    #[test]
    fn pure_text_collapses_to_one_text_segment() {
        let mut buf = InputBuffer::new();
        for c in "hello".chars() {
            buf.insert_char(c);
        }
        let segs = buf.submit_segments();
        assert_eq!(segs.len(), 1);
        match &segs[0] {
            Segment::Text { content } => assert_eq!(content, "hello"),
            other => panic!("expected Text, got {other:?}"),
        }
    }

    #[test]
    fn paste_emits_separate_segment_with_metadata() {
        let mut buf = InputBuffer::new();
        for c in "see ".chars() {
            buf.insert_char(c);
        }
        let pasted = "line1\nline2\nline3\nline4";
        buf.insert_paste(pasted.into());
        for c in " end".chars() {
            buf.insert_char(c);
        }
        let segs = buf.submit_segments();
        assert_eq!(segs.len(), 3);
        match &segs[0] {
            Segment::Text { content } => assert_eq!(content, "see "),
            other => panic!("expected Text, got {other:?}"),
        }
        match &segs[1] {
            Segment::Paste {
                chars,
                lines,
                content,
                ..
            } => {
                assert_eq!(content, pasted);
                assert_eq!(*chars, pasted.chars().count() as u32);
                assert_eq!(*lines, 4);
            }
            other => panic!("expected Paste, got {other:?}"),
        }
        match &segs[2] {
            Segment::Text { content } => assert_eq!(content, " end"),
            other => panic!("expected Text, got {other:?}"),
        }
    }

    #[test]
    fn restored_direct_paste_remains_a_typed_segment_without_reclassification() {
        let original = Segment::Paste {
            id: 7,
            chars: 1,
            lines: 1,
            content: "x".to_owned(),
        };
        let mut buf = InputBuffer::new();
        buf.replace_with_segments(std::slice::from_ref(&original));

        assert_eq!(buf.submit_segments(), vec![original]);
    }

    #[test]
    fn restored_paste_artifact_remains_a_typed_segment() {
        let artifact = protocol::PasteArtifactRef {
            artifact_id: "019ca7c8-57b6-7f05-8edf-524147aba7b2".to_string(),
            created_at_ms: 1_700_000_000_000,
            media_type: protocol::PasteArtifactMediaType::TextPlainUtf8,
            availability: protocol::PasteArtifactAvailability::Available,
            byte_len: 65_536,
            char_count: 65_530,
            line_count: 200,
            sha256: "a".repeat(64),
            source_entry_id: "entry-1".to_string(),
        };
        let original = Segment::PasteArtifact {
            artifact: artifact.clone(),
        };
        let mut buf = InputBuffer::new();
        buf.replace_with_segments(std::slice::from_ref(&original));

        assert_eq!(
            buf.submit_segments(),
            vec![Segment::PasteArtifact { artifact }]
        );
    }

    #[test]
    fn empty_buffer_yields_empty_segments() {
        let buf = InputBuffer::new();
        assert!(buf.submit_segments().is_empty());
    }

    #[test]
    fn leading_paste_does_not_emit_empty_text() {
        let mut buf = InputBuffer::new();
        buf.insert_paste("X".repeat(MAX_PLAIN_TEXT_PASTE_CHARS + 1));
        let segs = buf.submit_segments();
        assert_eq!(segs.len(), 1);
        assert!(matches!(segs[0], Segment::Paste { .. }));
    }

    #[test]
    fn file_ref_chip_emits_file_ref_segment() {
        let mut buf = InputBuffer::new();
        for c in "see @sr".chars() {
            buf.insert_char(c);
        }
        buf.replace_with_file_ref(4, "src/main.rs".into());
        let segs = buf.submit_segments();
        assert_eq!(segs.len(), 2);
        assert!(matches!(&segs[0], Segment::Text { content } if content == "see "));
        match &segs[1] {
            Segment::FileRef { path } => assert_eq!(path, "src/main.rs"),
            other => panic!("expected FileRef, got {other:?}"),
        }
    }

    #[test]
    fn replace_with_file_ref_swallows_in_flight_token() {
        let mut buf = InputBuffer::new();
        for c in "see @sr".chars() {
            buf.insert_char(c);
        }
        // pending_completion_prefix returns the sigil index (4 = '@').
        let (_, start, prefix) = buf.pending_completion_prefix().unwrap();
        assert_eq!(start, 4);
        assert_eq!(prefix, "sr");
        buf.replace_with_file_ref(start, "src/main.rs".into());
        let segs = buf.submit_segments();
        assert_eq!(segs.len(), 2);
        assert!(matches!(&segs[0], Segment::Text { content } if content == "see "));
        assert!(matches!(&segs[1], Segment::FileRef { path } if path == "src/main.rs"));
    }
}

#[cfg(test)]
mod completion_prefix_tests {
    use super::*;
    use protocol::CompletionKind;

    fn buf_from(text: &str) -> InputBuffer {
        let mut buf = InputBuffer::new();
        for c in text.chars() {
            buf.insert_char(c);
        }
        buf
    }

    #[test]
    fn at_sigil_at_start_triggers_file_completion() {
        let buf = buf_from("@sr");
        let (kind, start, prefix) = buf.pending_completion_prefix().unwrap();
        assert_eq!(kind, CompletionKind::File);
        assert_eq!(start, 0);
        assert_eq!(prefix, "sr");
    }

    #[test]
    fn sigil_after_space_triggers() {
        let buf = buf_from("see @x");
        let (kind, start, prefix) = buf.pending_completion_prefix().unwrap();
        assert_eq!(kind, CompletionKind::File);
        assert_eq!(start, 4);
        assert_eq!(prefix, "x");
    }

    #[test]
    fn slash_inside_path_is_not_a_completion_trigger() {
        // After `@src/m`, the only valid trigger is `@`, not the `/`.
        let buf = buf_from("@src/m");
        let (kind, start, prefix) = buf.pending_completion_prefix().unwrap();
        assert_eq!(kind, CompletionKind::File);
        assert_eq!(start, 0);
        assert_eq!(prefix, "src/m");
    }

    #[test]
    fn space_after_sigil_invalidates_token() {
        // `@x ` — once a space lands after the typed text, the candidate
        // is gone (until the user types another sigil).
        let buf = buf_from("@x ");
        assert!(buf.pending_completion_prefix().is_none());
    }

    #[test]
    fn sigil_glued_to_word_is_not_a_trigger() {
        // `foo@bar` — `@` is preceded by a word char, so it stays plain
        // text (covers the case of email addresses and similar).
        let buf = buf_from("foo@bar");
        assert!(buf.pending_completion_prefix().is_none());
    }

    #[test]
    fn trigger_after_chip_atom() {
        let mut buf = InputBuffer::new();
        buf.insert_paste("X".repeat(MAX_PLAIN_TEXT_PASTE_CHARS + 1));
        for c in "@sr".chars() {
            buf.insert_char(c);
        }
        let (kind, start, prefix) = buf.pending_completion_prefix().unwrap();
        assert_eq!(kind, CompletionKind::File);
        assert_eq!(start, 1); // chip at 0, sigil at 1
        assert_eq!(prefix, "sr");
    }

    #[test]
    fn newline_before_cursor_invalidates_trigger() {
        let buf = buf_from("@a\nbc");
        assert!(buf.pending_completion_prefix().is_none());
    }
}

#[cfg(test)]
mod word_motion_tests {
    use super::*;

    fn buf_from(text: &str) -> InputBuffer {
        let mut buf = InputBuffer::new();
        for c in text.chars() {
            buf.insert_char(c);
        }
        buf
    }

    fn cursor(buf: &InputBuffer) -> usize {
        buf.cursor
    }

    #[test]
    fn empty_buffer_is_noop() {
        let mut buf = InputBuffer::new();
        buf.move_word_left();
        assert_eq!(cursor(&buf), 0);
        buf.move_word_right();
        assert_eq!(cursor(&buf), 0);
    }

    #[test]
    fn move_start_lands_at_beginning_of_buffer() {
        let mut buf = buf_from("foo\nbar");
        assert_eq!(cursor(&buf), 7);
        buf.move_start();
        assert_eq!(cursor(&buf), 0);
    }

    #[test]
    fn forward_from_start_lands_after_first_word() {
        let mut buf = buf_from("foo bar baz");
        buf.cursor = 0;
        buf.move_word_right();
        assert_eq!(cursor(&buf), 3); // after "foo"
        buf.move_word_right();
        assert_eq!(cursor(&buf), 7); // after "foo bar"
        buf.move_word_right();
        assert_eq!(cursor(&buf), 11); // after "foo bar baz"
        buf.move_word_right();
        assert_eq!(cursor(&buf), 11); // end stays put
    }

    #[test]
    fn backward_from_end_lands_at_last_word_start() {
        let mut buf = buf_from("foo bar baz");
        buf.move_word_left();
        assert_eq!(cursor(&buf), 8); // start of "baz"
        buf.move_word_left();
        assert_eq!(cursor(&buf), 4); // start of "bar"
        buf.move_word_left();
        assert_eq!(cursor(&buf), 0); // start of "foo"
        buf.move_word_left();
        assert_eq!(cursor(&buf), 0);
    }

    #[test]
    fn skips_runs_of_separators() {
        let mut buf = buf_from("a  ,  b");
        buf.cursor = 1; // just after "a"
        buf.move_word_right();
        assert_eq!(cursor(&buf), 7); // after "b"
        buf.move_word_left();
        assert_eq!(cursor(&buf), 6); // start of "b"
        buf.move_word_left();
        assert_eq!(cursor(&buf), 0); // start of "a"
    }

    #[test]
    fn newline_is_a_separator() {
        let mut buf = buf_from("foo\nbar");
        buf.cursor = 0;
        buf.move_word_right();
        assert_eq!(cursor(&buf), 3);
        buf.move_word_right();
        assert_eq!(cursor(&buf), 7);
        buf.move_word_left();
        assert_eq!(cursor(&buf), 4);
        buf.move_word_left();
        assert_eq!(cursor(&buf), 0);
    }

    #[test]
    fn paste_counts_as_one_word() {
        let mut buf = InputBuffer::new();
        for c in "foo ".chars() {
            buf.insert_char(c);
        }
        buf.insert_paste("anything".repeat(MAX_PLAIN_TEXT_PASTE_CHARS + 1));
        for c in " bar".chars() {
            buf.insert_char(c);
        }
        // atoms: f o o ' ' [P] ' ' b a r  → 9 atoms, paste at index 4
        let end = 9;
        buf.cursor = end;
        buf.move_word_left();
        assert_eq!(cursor(&buf), 6); // start of "bar"
        buf.move_word_left();
        assert_eq!(cursor(&buf), 4); // before paste
        buf.move_word_left();
        assert_eq!(cursor(&buf), 0); // start of "foo"

        buf.cursor = 0;
        buf.move_word_right();
        assert_eq!(cursor(&buf), 3); // after "foo"
        buf.move_word_right();
        assert_eq!(cursor(&buf), 5); // after paste
        buf.move_word_right();
        assert_eq!(cursor(&buf), 9); // after "bar"
    }

    #[test]
    fn underscore_is_a_word_char() {
        let mut buf = buf_from("foo_bar baz");
        buf.cursor = 0;
        buf.move_word_right();
        assert_eq!(cursor(&buf), 7); // "foo_bar" is one word
    }

    #[test]
    fn hiragana_run_is_one_word() {
        // "こんにちは" — 5 hiragana atoms, no separators.
        let mut buf = buf_from("こんにちは");
        buf.cursor = 0;
        buf.move_word_right();
        assert_eq!(cursor(&buf), 5);
        buf.move_word_left();
        assert_eq!(cursor(&buf), 0);
    }

    #[test]
    fn script_switch_is_a_word_boundary() {
        // Han | Hiragana | ASCII
        let mut buf = buf_from("日本語のtest");
        buf.cursor = 0;
        buf.move_word_right();
        assert_eq!(cursor(&buf), 3); // after "日本語"
        buf.move_word_right();
        assert_eq!(cursor(&buf), 4); // after "の"
        buf.move_word_right();
        assert_eq!(cursor(&buf), 8); // after "test"

        buf.move_word_left();
        assert_eq!(cursor(&buf), 4); // start of "test"
        buf.move_word_left();
        assert_eq!(cursor(&buf), 3); // start of "の"
        buf.move_word_left();
        assert_eq!(cursor(&buf), 0); // start of "日本語"
    }

    #[test]
    fn halfwidth_katakana_is_treated_as_katakana() {
        // Halfwidth kana "ｱｲｳｴｵ" has 5 atoms, all of kind Katakana.
        let mut buf = buf_from("ｱｲｳｴｵfoo");
        buf.cursor = 0;
        buf.move_word_right();
        assert_eq!(cursor(&buf), 5); // after "ｱｲｳｴｵ"
        buf.move_word_right();
        assert_eq!(cursor(&buf), 8); // after "foo"

        // Fullwidth and halfwidth katakana share kind Katakana, forming one word.
        let mut buf2 = buf_from("カタｶﾅ");
        buf2.cursor = 0;
        buf2.move_word_right();
        assert_eq!(cursor(&buf2), 4);
    }

    #[test]
    fn katakana_separates_from_ascii() {
        let mut buf = buf_from("カタカナsecret");
        buf.cursor = 0;
        buf.move_word_right();
        assert_eq!(cursor(&buf), 4); // after "カタカナ"
        buf.move_word_right();
        assert_eq!(cursor(&buf), 10); // after "secret"
        buf.move_word_left();
        assert_eq!(cursor(&buf), 4);
        buf.move_word_left();
        assert_eq!(cursor(&buf), 0);
    }

    /// Render atoms as a string for assertions; chip atoms become `<P>`.
    fn as_text(buf: &InputBuffer) -> String {
        let mut out = String::new();
        for a in &buf.atoms {
            match a {
                Atom::Char(c) => out.push(*c),
                Atom::Unknown
                | Atom::AttachmentStage { .. }
                | Atom::Paste(_)
                | Atom::PasteArtifact(_)
                | Atom::UploadedFile(_)
                | Atom::FileRef(_)
                | Atom::FeatureInvoke(_)
                | Atom::FlowRef(_) => out.push_str("<P>"),
            }
        }
        out
    }

    #[test]
    fn delete_word_removes_trailing_word_at_end() {
        let mut buf = buf_from("foo bar");
        buf.delete_word_before();
        assert_eq!(as_text(&buf), "foo ");
        assert_eq!(cursor(&buf), 4);
    }

    #[test]
    fn delete_word_removes_word_at_cursor() {
        let mut buf = buf_from("foo bar");
        buf.cursor = 3; // right after "foo"
        buf.delete_word_before();
        assert_eq!(as_text(&buf), " bar");
        assert_eq!(cursor(&buf), 0);
    }

    #[test]
    fn delete_word_swallows_trailing_separators() {
        let mut buf = buf_from("foo   ");
        buf.delete_word_before();
        assert_eq!(as_text(&buf), "");
        assert_eq!(cursor(&buf), 0);
    }

    #[test]
    fn delete_word_at_start_is_noop() {
        let mut buf = buf_from("foo");
        buf.cursor = 0;
        buf.delete_word_before();
        assert_eq!(as_text(&buf), "foo");
        assert_eq!(cursor(&buf), 0);
    }

    #[test]
    fn delete_word_respects_script_boundary() {
        // One deletion from the end of "日本語の" removes only the hiragana "の".
        let mut buf = buf_from("日本語の");
        buf.delete_word_before();
        assert_eq!(as_text(&buf), "日本語");
        assert_eq!(cursor(&buf), 3);
        buf.delete_word_before();
        assert_eq!(as_text(&buf), "");
        assert_eq!(cursor(&buf), 0);
    }

    #[test]
    fn delete_word_treats_paste_as_one_unit() {
        let mut buf = InputBuffer::new();
        for c in "foo ".chars() {
            buf.insert_char(c);
        }
        buf.insert_paste("anything".repeat(MAX_PLAIN_TEXT_PASTE_CHARS + 1));
        for c in " bar".chars() {
            buf.insert_char(c);
        }
        // atoms: f o o ' ' [P] ' ' b a r  (cursor at end = 9)
        buf.delete_word_before();
        assert_eq!(as_text(&buf), "foo <P> ");
        assert_eq!(cursor(&buf), 6);
        // Next deletion: trailing space then the paste atom (kind=Paste)
        buf.delete_word_before();
        assert_eq!(as_text(&buf), "foo ");
        assert_eq!(cursor(&buf), 4);
    }

    #[test]
    fn japanese_punctuation_is_a_separator() {
        // 「、」 (U+3001) and 「。」 (U+3002) are not word chars.
        let mut buf = buf_from("読んだ、走った。");
        buf.cursor = 0;
        buf.move_word_right();
        assert_eq!(cursor(&buf), 1); // after "読" (han run of 1)
        buf.move_word_right();
        assert_eq!(cursor(&buf), 3); // after "んだ" (hiragana run)
        // "、" is sep — skipped, then han "走"
        buf.move_word_right();
        assert_eq!(cursor(&buf), 5); // after "走"
        buf.move_word_right();
        assert_eq!(cursor(&buf), 7); // after "った"
    }
}

#[cfg(test)]
mod feature_invocation_input_tests {
    use super::*;
    use protocol::{
        FeatureInvocationDescriptor, FeatureInvocationIdentity, FeatureInvocationSyntax,
        InvocationArgumentDescriptor, InvocationArgumentType, InvocationCompletion, Segment,
        UploadedFileAvailability, UploadedFileRef,
    };

    fn descriptor() -> FeatureInvocationDescriptor {
        FeatureInvocationDescriptor {
            identity: FeatureInvocationIdentity("builtin:test/run".into()),
            name: "run".into(),
            aliases: Vec::new(),
            display_name: "Run".into(),
            description: "test".into(),
            syntax: FeatureInvocationSyntax::Parenthesized,
            arguments: vec![InvocationArgumentDescriptor {
                name: "path".into(),
                position: Some(0),
                required: true,
                value_type: InvocationArgumentType::String,
                completion: InvocationCompletion::None,
                description: None,
            }],
            client_adapter: None,
        }
    }

    #[test]
    fn selected_invocations_become_typed_atoms_and_preserve_following_prose() {
        let mut input = InputBuffer::new();
        input.insert_str("before /run(\"資料/a b\") after /run(\"x/y\") done");
        input.select_feature_invocation(7, descriptor());
        input.select_feature_invocation(
            "before /run(\"資料/a b\") after ".chars().count(),
            descriptor(),
        );
        input.finalize_feature_invocations().unwrap();
        let segments = input.submit_segments();
        assert_eq!(
            segments
                .iter()
                .filter(|segment| matches!(segment, Segment::FeatureInvoke { .. }))
                .count(),
            2
        );
        assert!(matches!(segments.last(), Some(Segment::Text { content }) if content == " done"));

        let mut unselected = InputBuffer::new();
        unselected.insert_str("/run(\"x\")");
        unselected.finalize_feature_invocations().unwrap();
        assert!(matches!(
            unselected.submit_segments().as_slice(),
            [Segment::Text { content }] if content == "/run(\"x\")"
        ));
    }

    #[test]
    fn deleting_an_uploaded_file_chip_reports_exact_staged_resource() {
        let file = UploadedFileRef {
            artifact_id: "artifact-1".into(),
            file_name: "report.md".into(),
            media_type: "text/markdown".into(),
            created_at_ms: 1,
            availability: UploadedFileAvailability::Available,
            byte_len: 4,
            sha256: "a".repeat(64),
            source_entry_id: None,
        };
        let mut input = InputBuffer::new();
        input.insert_uploaded_file(file.clone());
        input.delete_before();
        assert_eq!(input.take_removed_uploaded_files(), vec![file]);
        assert!(input.take_removed_uploaded_files().is_empty());
    }
}
