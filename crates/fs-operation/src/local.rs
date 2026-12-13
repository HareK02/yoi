use std::cmp::Ordering;
use std::collections::BinaryHeap;
use std::ffi::OsString;
use std::fs;
use std::io::{BufReader, Read};
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

use crate::{
    AtomicWriteMode, BoundedReadLimits, ContentHash, EditRequest, EditResult, EntryKind,
    FsAccessPolicy, FsError, FsPath, ListCursor, ListEntry, ListRequest, ListResult,
    ReadBytesRequest, ReadBytesResult, ReadRequest, ReadResult, StatRequest, StatResult,
    WriteRequest, WriteResult, direct_symlink,
};

const READ_BUFFER_BYTES: usize = 16 * 1024;

/// Execute stat while keeping host paths inside the provider boundary.
pub fn run_stat(
    root: &Path,
    request: StatRequest,
    access: &dyn FsAccessPolicy,
) -> Result<StatResult, FsError> {
    let logical = request.path;
    access
        .check_cancelled()
        .map_err(|error| map_io(&logical, error))?;
    let path = resolve(root, &logical)?;
    let resolved = access
        .resolve_access_path(&path)
        .map_err(|error| map_io(&logical, error))?;
    if !access.is_readable_paths(&path, &resolved) {
        return Err(FsError::OutOfScope(PathBuf::from(logical.as_str())));
    }
    let metadata = access
        .read_metadata(&path, &resolved)
        .map_err(|error| map_io(&logical, error))?;
    let kind = if metadata.file_type().is_symlink() {
        EntryKind::Symlink
    } else if metadata.is_file() {
        EntryKind::File
    } else if metadata.is_dir() {
        EntryKind::Directory
    } else {
        EntryKind::Other
    };
    Ok(StatResult {
        path: logical,
        kind,
        size: metadata.len(),
    })
}

pub fn run_read(
    root: &Path,
    request: ReadRequest,
    access: &dyn FsAccessPolicy,
) -> Result<ReadResult, FsError> {
    run_read_with_limits(root, request, access, None)
}

/// Execute a read while enforcing provider-owned source and response bounds.
///
/// The source is streamed through a fixed-size buffer. Files larger than the
/// configured source bound fail before their content is read, and growth after
/// the metadata check is fenced while streaming.
pub fn run_read_bounded(
    root: &Path,
    request: ReadRequest,
    access: &dyn FsAccessPolicy,
    limits: BoundedReadLimits,
) -> Result<ReadResult, FsError> {
    run_read_with_limits(root, request, access, Some(limits))
}

fn run_read_with_limits(
    root: &Path,
    request: ReadRequest,
    access: &dyn FsAccessPolicy,
    limits: Option<BoundedReadLimits>,
) -> Result<ReadResult, FsError> {
    let logical = request.path;
    access
        .check_cancelled()
        .map_err(|error| map_io(&logical, error))?;
    let path = resolve(root, &logical)?;
    let target = require_access(&path, &logical, access, false, false)?;
    let file = access
        .open_read_file(&path, &target)
        .map_err(|error| map_io(&logical, error))?;
    let metadata = file.metadata().map_err(|error| map_io(&logical, error))?;
    if metadata.is_dir() {
        return Err(FsError::IsDirectory(PathBuf::from(logical.as_str())));
    }
    if !metadata.is_file() {
        return Err(FsError::InvalidArgument(
            "read source must be a regular file".to_string(),
        ));
    }
    if let Some(limits) = limits
        && metadata.len() > limits.max_source_bytes
    {
        return Err(FsError::InvalidArgument(format!(
            "read source size {} exceeds provider limit {}",
            metadata.len(),
            limits.max_source_bytes
        )));
    }

    let response_limit = limits
        .map(|limits| request.max_bytes.min(limits.max_response_bytes))
        .unwrap_or(request.max_bytes);
    let retained_limit = response_limit.saturating_add(4);
    let selected_end = request.offset.saturating_add(request.limit);
    let mut selected = Vec::with_capacity(retained_limit.min(READ_BUFFER_BYTES));
    let mut selected_bytes_seen = 0usize;
    let mut current_line = 0usize;
    let mut source_bytes_seen = 0u64;
    let mut last_byte = None;
    let mut content_hasher = Sha256::new();
    let mut reader = BufReader::with_capacity(READ_BUFFER_BYTES, file);
    let mut buffer = [0u8; READ_BUFFER_BYTES];
    loop {
        access
            .check_cancelled()
            .map_err(|error| map_io(&logical, error))?;
        let read_limit = limits
            .map(|limits| {
                limits
                    .max_source_bytes
                    .saturating_sub(source_bytes_seen)
                    .saturating_add(1)
                    .min(READ_BUFFER_BYTES as u64) as usize
            })
            .unwrap_or(READ_BUFFER_BYTES);
        let read = reader
            .read(&mut buffer[..read_limit])
            .map_err(|error| map_io(&logical, error))?;
        if read == 0 {
            break;
        }
        source_bytes_seen = source_bytes_seen.saturating_add(read as u64);
        if let Some(limits) = limits
            && source_bytes_seen > limits.max_source_bytes
        {
            return Err(FsError::InvalidArgument(format!(
                "read source exceeds provider limit {}",
                limits.max_source_bytes
            )));
        }
        content_hasher.update(&buffer[..read]);
        for byte in &buffer[..read] {
            if current_line >= request.offset && current_line < selected_end {
                selected_bytes_seen = selected_bytes_seen.saturating_add(1);
                if selected.len() < retained_limit {
                    selected.push(*byte);
                }
            }
            if *byte == b'\n' {
                current_line = current_line.saturating_add(1);
            }
            last_byte = Some(*byte);
        }
    }

    #[cfg(unix)]
    if crate::identity_validator(&metadata).map_err(|e| map_io(&logical, e))?
        != crate::identity_validator(
            &reader
                .get_ref()
                .metadata()
                .map_err(|e| map_io(&logical, e))?,
        )
        .map_err(|e| map_io(&logical, e))?
    {
        return Err(FsError::Conflict(logical.as_str().to_string()));
    }

    let total_lines =
        current_line.saturating_add(usize::from(last_byte.is_some_and(|byte| byte != b'\n')));
    if request.offset > total_lines && request.offset != 0 {
        return Err(FsError::InvalidArgument(format!(
            "offset {} exceeds file length {total_lines}",
            request.offset
        )));
    }
    let end = request
        .offset
        .saturating_add(request.limit)
        .min(total_lines);
    let byte_truncated = selected_bytes_seen > response_limit;
    if byte_truncated {
        selected.truncate(crate::text::bounded_utf8_len(&selected, response_limit));
    }
    Ok(ReadResult {
        path: logical,
        bytes: selected,
        start_line: request.offset,
        total_lines,
        content_hash: content_hasher.finalize().into(),
        truncated: end < total_lines || byte_truncated,
        byte_truncated,
    })
}

pub fn run_read_bytes(
    root: &Path,
    request: ReadBytesRequest,
    access: &dyn FsAccessPolicy,
) -> Result<ReadBytesResult, FsError> {
    run_read_bytes_with_limits(root, request, access, None)
}

pub fn run_read_bytes_bounded(
    root: &Path,
    request: ReadBytesRequest,
    access: &dyn FsAccessPolicy,
    limits: BoundedReadLimits,
) -> Result<ReadBytesResult, FsError> {
    run_read_bytes_with_limits(root, request, access, Some(limits))
}

fn run_read_bytes_with_limits(
    root: &Path,
    request: ReadBytesRequest,
    access: &dyn FsAccessPolicy,
    limits: Option<BoundedReadLimits>,
) -> Result<ReadBytesResult, FsError> {
    let logical = request.path;
    if request.max_bytes == 0 {
        return Err(FsError::InvalidArgument(
            "byte read max_bytes must be greater than zero".to_string(),
        ));
    }
    if let Some(limits) = limits
        && request.max_bytes > limits.max_response_bytes
    {
        return Err(FsError::InvalidArgument(format!(
            "byte read response limit is {} bytes",
            limits.max_response_bytes
        )));
    }

    access
        .check_cancelled()
        .map_err(|error| map_io(&logical, error))?;
    let path = resolve(root, &logical)?;
    let target = require_access(&path, &logical, access, false, false)?;
    let file = access
        .open_read_file(&path, &target)
        .map_err(|error| map_io(&logical, error))?;
    let metadata = file.metadata().map_err(|error| map_io(&logical, error))?;
    if metadata.is_dir() {
        return Err(FsError::IsDirectory(PathBuf::from(logical.as_str())));
    }
    if !metadata.is_file() {
        return Err(FsError::InvalidArgument(
            "byte read source must be a regular file".to_string(),
        ));
    }
    if let Some(limits) = limits
        && metadata.len() > limits.max_source_bytes
    {
        return Err(FsError::InvalidArgument(format!(
            "byte read source exceeds provider limit {}",
            limits.max_source_bytes
        )));
    }

    let mut bytes = Vec::with_capacity(request.max_bytes.min(READ_BUFFER_BYTES));
    let mut source_bytes = 0_u64;
    let mut hasher = Sha256::new();
    let mut reader = BufReader::with_capacity(READ_BUFFER_BYTES, file);
    let mut buffer = [0_u8; READ_BUFFER_BYTES];
    loop {
        access
            .check_cancelled()
            .map_err(|error| map_io(&logical, error))?;
        let read_limit = limits
            .map(|limits| {
                limits
                    .max_source_bytes
                    .saturating_sub(source_bytes)
                    .saturating_add(1)
                    .min(READ_BUFFER_BYTES as u64) as usize
            })
            .unwrap_or(READ_BUFFER_BYTES);
        let read = reader
            .read(&mut buffer[..read_limit])
            .map_err(|error| map_io(&logical, error))?;
        if read == 0 {
            break;
        }
        let chunk_start = source_bytes;
        source_bytes = source_bytes.saturating_add(read as u64);
        if let Some(limits) = limits
            && source_bytes > limits.max_source_bytes
        {
            return Err(FsError::InvalidArgument(format!(
                "byte read source exceeds provider limit {}",
                limits.max_source_bytes
            )));
        }
        hasher.update(&buffer[..read]);

        if bytes.len() < request.max_bytes && source_bytes > request.offset {
            let start = request.offset.saturating_sub(chunk_start).min(read as u64) as usize;
            let retained = (request.max_bytes - bytes.len()).min(read - start);
            bytes.extend_from_slice(&buffer[start..start + retained]);
        }
    }

    let content_hash: ContentHash = hasher.finalize().into();
    if request
        .expected_hash
        .is_some_and(|expected| expected != content_hash)
    {
        return Err(FsError::Conflict(logical.as_str().to_string()));
    }
    if request.offset > source_bytes {
        return Err(FsError::InvalidArgument(format!(
            "byte offset {} exceeds file size {source_bytes}",
            request.offset
        )));
    }
    let eof = request.offset.saturating_add(bytes.len() as u64) == source_bytes;
    Ok(ReadBytesResult {
        path: logical,
        bytes,
        offset: request.offset,
        total_bytes: source_bytes,
        content_hash,
        eof,
    })
}

pub fn run_write(
    root: &Path,
    request: WriteRequest,
    access: &dyn FsAccessPolicy,
) -> Result<WriteResult, FsError> {
    let logical = request.path;
    access
        .check_cancelled()
        .map_err(|error| map_io(&logical, error))?;
    enforce_write_bound(&logical, request.content.len(), access)?;
    let path = resolve(root, &logical)?;
    let target = require_access(&path, &logical, access, true, false)?;
    let metadata = match access.read_metadata(&path, &target) {
        Ok(metadata) => Some(metadata),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => return Err(map_io(&logical, error)),
    };
    let created = metadata.is_none();
    if let Some(metadata) = metadata {
        if metadata.is_dir() {
            return Err(FsError::IsDirectory(PathBuf::from(logical.as_str())));
        }
        // Create-new collisions need no preimage allocation. Replacement hashes
        // are streamed so an ordinary local provider with no size ceiling does
        // not allocate the whole destination just to compare its digest.
        let Some(expected) = request.expected_hash else {
            return Err(FsError::Conflict(logical.as_str().to_string()));
        };
        let actual = hash_mutation_preimage(&logical, &path, &target, metadata, access)?;
        if expected != actual {
            return Err(FsError::Conflict(logical.as_str().to_string()));
        }
        access
            .atomic_write_file(&path, &target, &request.content, AtomicWriteMode::Replace)
            .map_err(|error| map_io(&logical, error))?;
    } else {
        if request.expected_hash.is_some() {
            return Err(FsError::Conflict(logical.as_str().to_string()));
        }
        access
            .atomic_write_file(&path, &target, &request.content, AtomicWriteMode::CreateNew)
            .map_err(|error| {
                if error.kind() == std::io::ErrorKind::AlreadyExists {
                    FsError::Conflict(logical.as_str().to_string())
                } else {
                    map_io(&logical, error)
                }
            })?;
    }
    Ok(WriteResult {
        bytes_written: request.content.len(),
        created,
    })
}

pub fn run_edit(
    root: &Path,
    request: EditRequest,
    access: &dyn FsAccessPolicy,
) -> Result<EditResult, FsError> {
    let logical = request.path;
    access
        .check_cancelled()
        .map_err(|error| map_io(&logical, error))?;
    let path = resolve(root, &logical)?;
    let target = require_access(&path, &logical, access, true, false)?;
    let metadata = access
        .read_metadata(&path, &target)
        .map_err(|error| map_io(&logical, error))?;
    if metadata.is_dir() {
        return Err(FsError::IsDirectory(PathBuf::from(logical.as_str())));
    }
    let bytes = read_mutation_preimage(&logical, &path, &target, metadata, access)?;
    let actual_hash = hash_bytes(&bytes);
    if actual_hash != request.expected_hash {
        return Err(FsError::Conflict(logical.as_str().to_string()));
    }
    let content = String::from_utf8(bytes).map_err(|_| {
        FsError::InvalidArgument(format!("{} is not valid UTF-8", logical.as_str()))
    })?;
    let args = crate::text::EditArgs {
        old_string: request.old_string,
        new_string: request.new_string,
        replace_all: request.replace_all,
    };
    let edited = crate::text::edit(
        &content,
        &args,
        crate::text::TextLimits {
            max_input_bytes: access.max_write_bytes(),
            max_output_bytes: access.max_write_bytes(),
            max_replacements: access.max_edit_replacements(),
        },
    )
    .map_err(|error| map_text_error(&logical, error))?;
    access
        .atomic_write_file(
            &path,
            &target,
            edited.content.as_bytes(),
            AtomicWriteMode::Replace,
        )
        .map_err(|error| map_io(&logical, error))?;
    Ok(EditResult {
        replacements: edited.replacements,
        bytes_written: edited.bytes_written,
        content_hash: hash_bytes(edited.content.as_bytes()),
    })
}

fn list_order(
    left_kind: EntryKind,
    left: &FsPath,
    right_kind: EntryKind,
    right: &FsPath,
) -> Ordering {
    (left_kind != EntryKind::Directory)
        .cmp(&(right_kind != EntryKind::Directory))
        .then_with(|| left.as_str().cmp(right.as_str()))
}

struct RetainedListEntry(ListEntry);

impl PartialEq for RetainedListEntry {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}
impl Eq for RetainedListEntry {}
impl Ord for RetainedListEntry {
    fn cmp(&self, other: &Self) -> Ordering {
        list_order(self.0.kind, &self.0.path, other.0.kind, &other.0.path)
    }
}
impl PartialOrd for RetainedListEntry {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

fn list_entry_bytes(entry: &ListEntry) -> usize {
    entry.path.as_str().len().saturating_add(64)
}

/// Bounded live pagination of direct children.
///
/// Sorts directories first, then logical paths within each group. Cursors are exclusive ordering
/// keys and need not still exist. List applies provider read/enumeration scope, not ignore/dotfile
/// filters. The full scan retains only limit+1 candidates within an aggregate path-byte limit.
/// Enumeration order is unspecified, so a full page does not end scanning. Totals describe current
/// visible entries, including those before the cursor.
///
/// No cross-page snapshot: insertions, removals, renames, and kind changes may omit or duplicate entries.
/// Cancellation and traversal ceilings apply even to excluded entries; resource exhaustion is not
/// converted into silent success.
pub fn run_list(
    root: &Path,
    request: ListRequest,
    access: &dyn FsAccessPolicy,
) -> Result<ListResult, FsError> {
    let logical = request.path;
    if let Some(after) = &request.after {
        if after.path.is_root()
            || Path::new(after.path.as_str()).parent() != Some(Path::new(logical.as_str()))
        {
            return Err(FsError::InvalidArgument(
                "List cursor must name a direct child of the listed directory".into(),
            ));
        }
    }
    access
        .check_cancelled()
        .map_err(|error| map_io(&logical, error))?;
    let path = resolve(root, &logical)?;
    let logical_base = path.clone();
    let path = require_access(&path, &logical, access, false, true)?;
    let metadata = access
        .open_read_file(&logical_base, &path)
        .and_then(|directory| directory.metadata())
        .map_err(|error| map_io(&logical, error))?;
    if !metadata.is_dir() {
        return Err(FsError::NotDirectory(PathBuf::from(logical.as_str())));
    }
    if !access.can_enumerate_directory(&logical_base, &path) {
        return Ok(ListResult {
            entries: Vec::new(),
            total_entries: 0,
            total_bytes: 0,
            truncated: false,
            next_after: None,
        });
    }
    let mut entries: BinaryHeap<RetainedListEntry> = BinaryHeap::new();
    let mut retained_limit = request.limit.saturating_add(1);
    let mut retained_path_bytes = 0_usize;
    let mut total_entries = 0usize;
    let mut total_bytes = 0u64;
    let mut remaining_entries = 0usize;
    let read_dir = access
        .open_read_dir(&logical_base, &path)
        .map_err(|error| map_io(&logical, error))?;
    for (entry_index, entry) in read_dir.enumerate() {
        access
            .check_cancelled()
            .map_err(|error| map_io(&logical, error))?;
        if entry_index >= crate::MAX_TRAVERSAL_ENTRIES {
            return Err(FsError::InvalidArgument(format!(
                "directory traversal exceeds provider limit {}",
                crate::MAX_TRAVERSAL_ENTRIES
            )));
        }
        let entry = entry.map_err(|error| map_io(&logical, error))?;
        if entry.file_name().to_str().is_none() {
            continue;
        }
        let logical_absolute = logical_base.join(entry.file_name());
        let resolved = match access.resolve_access_path(&logical_absolute) {
            Ok(resolved) => resolved,
            Err(_) => continue,
        };
        if !access.is_readable_paths(&logical_absolute, &resolved) {
            continue;
        }
        let metadata = access
            .read_metadata(&logical_absolute, &resolved)
            .map_err(|error| map_io(&logical, error))?;
        let kind = if metadata.file_type().is_symlink() {
            EntryKind::Symlink
        } else if metadata.is_file() {
            EntryKind::File
        } else if metadata.is_dir() {
            EntryKind::Directory
        } else {
            EntryKind::Other
        };
        let relative = logical_absolute.strip_prefix(root).map_err(|_| {
            FsError::InvalidArgument("provider returned a path outside its root".to_string())
        })?;
        let Some(relative) = relative.to_str() else {
            continue;
        };
        let Ok(result_path) = FsPath::new(relative) else {
            continue;
        };
        total_entries += 1;
        total_bytes = total_bytes.saturating_add(metadata.len());
        if request.after.as_ref().is_some_and(|after| {
            list_order(kind, &result_path, after.kind, &after.path) != Ordering::Greater
        }) {
            continue;
        }
        remaining_entries += 1;
        let candidate = RetainedListEntry(ListEntry {
            path: result_path,
            kind,
            size: metadata.len(),
        });
        if entries.len() == retained_limit {
            if candidate >= *entries.peek().expect("nonempty List retention") {
                continue;
            }
            retained_path_bytes -= list_entry_bytes(&entries.pop().unwrap().0);
        }
        retained_path_bytes = retained_path_bytes.saturating_add(list_entry_bytes(&candidate.0));
        entries.push(candidate);
        // Evict greatest keys, never stop scanning: enumeration order is
        // unspecified and a later entry may precede every retained key.
        while retained_path_bytes > crate::MAX_RESULT_PATH_BYTES {
            retained_path_bytes -= list_entry_bytes(&entries.pop().unwrap().0);
            // Never grow cardinality again after a byte-bound eviction: a
            // later short path must not leap over a discarded earlier key.
            retained_limit = entries.len();
        }
        if retained_limit == 0 {
            return Err(FsError::InvalidArgument(
                "List entry exceeds provider response bound".into(),
            ));
        }
    }
    let mut entries: Vec<_> = entries
        .into_sorted_vec()
        .into_iter()
        .map(|entry| entry.0)
        .collect();
    entries.truncate(request.limit);
    // Continuation duplicates the last path on the wire; include it in the
    // aggregate provider response bound too.
    let mut response_bytes: usize = entries.iter().map(list_entry_bytes).sum();
    while remaining_entries > entries.len()
        && entries.last().is_some_and(|last| {
            response_bytes.saturating_add(list_entry_bytes(last)) > crate::MAX_RESULT_PATH_BYTES
        })
    {
        response_bytes -= list_entry_bytes(&entries.pop().unwrap());
    }
    if request.limit > 0 && remaining_entries > 0 && entries.is_empty() {
        return Err(FsError::InvalidArgument(
            "List entry exceeds provider response bound".into(),
        ));
    }
    let truncated = remaining_entries > entries.len();
    let next_after = if truncated {
        entries.last().map(|entry| ListCursor {
            kind: entry.kind,
            path: entry.path.clone(),
        })
    } else {
        None
    };
    Ok(ListResult {
        entries,
        total_entries,
        total_bytes,
        truncated,
        next_after,
    })
}

fn enforce_write_bound(
    logical: &FsPath,
    bytes: usize,
    access: &dyn FsAccessPolicy,
) -> Result<(), FsError> {
    crate::text::check_output_bytes(
        bytes,
        crate::text::TextLimits {
            max_output_bytes: access.max_write_bytes(),
            ..Default::default()
        },
    )
    .map_err(|error| map_text_error(logical, error))
}

fn map_text_error(logical: &FsPath, error: crate::text::TextError) -> FsError {
    use crate::text::TextError;

    let message = match error {
        TextError::InputTooLarge { limit, .. } | TextError::OutputTooLarge { limit, .. } => {
            format!("{} exceeds provider write limit {limit}", logical.as_str())
        }
        TextError::ReplacementLimitExceeded { limit, .. } => format!(
            "{} exceeds provider Edit replacement limit {limit}",
            logical.as_str()
        ),
        TextError::Decode(error) => format!("invalid arguments: {error}"),
        TextError::EmptyOldString => "old_string must not be empty".to_string(),
        TextError::IdenticalStrings => "old_string and new_string are identical".to_string(),
        TextError::NotFound => "old_string was not found".to_string(),
        TextError::MultipleMatches { occurrences } => format!(
            "old_string matched {occurrences} times; set replace_all=true or provide a unique string"
        ),
        TextError::Overflow => "edited content size overflowed".to_string(),
    };
    FsError::InvalidArgument(message)
}

fn hash_mutation_preimage(
    logical: &FsPath,
    path: &Path,
    target: &Path,
    metadata: std::fs::Metadata,
    access: &dyn FsAccessPolicy,
) -> Result<ContentHash, FsError> {
    if let Some(limit) = access.max_write_bytes()
        && metadata.len() > limit as u64
    {
        return Err(FsError::InvalidArgument(format!(
            "{} exceeds provider write limit {limit}",
            logical.as_str()
        )));
    }
    let mut file = access
        .open_read_file(path, target)
        .map_err(|error| map_io(logical, error))?;
    let mut buffer = [0; READ_BUFFER_BYTES];
    let mut total = 0_usize;
    let mut hasher = Sha256::new();
    loop {
        access
            .check_cancelled()
            .map_err(|error| map_io(logical, error))?;
        let read = file
            .read(&mut buffer)
            .map_err(|error| map_io(logical, error))?;
        if read == 0 {
            break;
        }
        total = total.saturating_add(read);
        enforce_write_bound(logical, total, access)?;
        hasher.update(&buffer[..read]);
    }
    Ok(hasher.finalize().into())
}

fn read_mutation_preimage(
    logical: &FsPath,
    path: &Path,
    target: &Path,
    metadata: std::fs::Metadata,
    access: &dyn FsAccessPolicy,
) -> Result<Vec<u8>, FsError> {
    if let Some(limit) = access.max_write_bytes()
        && metadata.len() > limit as u64
    {
        return Err(FsError::InvalidArgument(format!(
            "{} exceeds provider write limit {limit}",
            logical.as_str()
        )));
    }
    let mut file = access
        .open_read_file(path, target)
        .map_err(|error| map_io(logical, error))?;
    let mut bytes = Vec::new();
    if let Some(limit) = access.max_write_bytes() {
        file.take(limit.saturating_add(1) as u64)
            .read_to_end(&mut bytes)
            .map_err(|error| map_io(logical, error))?;
        enforce_write_bound(logical, bytes.len(), access)?;
    } else {
        file.read_to_end(&mut bytes)
            .map_err(|error| map_io(logical, error))?;
    }
    Ok(bytes)
}

fn resolve(root: &Path, logical: &FsPath) -> Result<PathBuf, FsError> {
    if !root.is_absolute() {
        return Err(FsError::RelativePath(root.to_path_buf()));
    }
    Ok(if logical.as_str().is_empty() {
        root.to_path_buf()
    } else {
        root.join(logical.as_str())
    })
}

fn require_access(
    path: &Path,
    logical: &FsPath,
    access: &dyn FsAccessPolicy,
    write: bool,
    allow_symlink_directory: bool,
) -> Result<PathBuf, FsError> {
    let resolved = access.resolve_access_path(path).map_err(|error| {
        // A dangling direct link has no resolved identity, but still needs the
        // existing sanitized repair diagnostic rather than an ordinary missing-file error.
        if error.kind() == std::io::ErrorKind::NotFound
            && direct_symlink(path).is_some_and(|info| !info.target_exists)
        {
            FsError::BrokenSymlink {
                path: PathBuf::from(logical.as_str()),
                link: PathBuf::from(logical.as_str()),
                target: PathBuf::from("<provider-internal target>"),
            }
        } else {
            map_io(logical, error)
        }
    })?;
    let symlink = (resolved != path).then(|| direct_symlink(path)).flatten();
    if let Some(info) = symlink.as_ref()
        && !info.target_exists
    {
        return Err(FsError::BrokenSymlink {
            path: PathBuf::from(logical.as_str()),
            link: PathBuf::from(logical.as_str()),
            target: PathBuf::from("<provider-internal target>"),
        });
    }
    if let Some(info) = symlink {
        let allowed = if write {
            access.is_writable_paths(path, &resolved)
        } else {
            access.is_readable_paths(path, &resolved)
        };
        if !allowed {
            return Err(FsError::SymlinkOutOfScope {
                path: PathBuf::from(logical.as_str()),
                target: PathBuf::from("<provider-internal target>"),
                required_permission: if write { "write" } else { "read" },
            });
        }
        if !allow_symlink_directory && info.resolved_path.is_dir() {
            return Err(FsError::SymlinkTargetIsDirectory {
                path: PathBuf::from(logical.as_str()),
                target: PathBuf::from("<provider-internal target>"),
            });
        }
        return Ok(resolved);
    }
    let allowed = if write {
        access.is_writable_paths(path, &resolved)
    } else {
        access.is_readable_paths(path, &resolved)
    };
    if allowed {
        Ok(resolved)
    } else if write {
        Err(FsError::ReadOnly(PathBuf::from(logical.as_str())))
    } else {
        Err(FsError::OutOfScope(PathBuf::from(logical.as_str())))
    }
}

/// Resolve every existing component of an absolute provider path while
/// retaining a missing final tail for create operations. Dangling symlinks are
/// rejected because no resolved authority identity can be established.
pub fn resolve_access_path(path: &Path) -> std::io::Result<PathBuf> {
    let mut cursor = path;
    let mut missing = Vec::<OsString>::new();
    loop {
        match fs::canonicalize(cursor) {
            Ok(mut resolved) => {
                for component in missing.iter().rev() {
                    resolved.push(component);
                }
                return Ok(resolved);
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                if fs::symlink_metadata(cursor)
                    .is_ok_and(|metadata| metadata.file_type().is_symlink())
                {
                    return Err(error);
                }
                let name = cursor.file_name().ok_or(error)?;
                missing.push(name.to_os_string());
                cursor = cursor.parent().ok_or_else(|| {
                    std::io::Error::new(
                        std::io::ErrorKind::NotFound,
                        "path has no existing ancestor",
                    )
                })?;
            }
            Err(error) => return Err(error),
        }
    }
}

fn hash_bytes(content: &[u8]) -> ContentHash {
    Sha256::digest(content).into()
}

fn map_io(logical: &FsPath, error: std::io::Error) -> FsError {
    match error.kind() {
        std::io::ErrorKind::NotFound => FsError::NotFound(PathBuf::from(logical.as_str())),
        _ => FsError::Io {
            path: PathBuf::from(logical.as_str()),
            source: error,
        },
    }
}

#[cfg(test)]
mod bounded_read_tests {
    use std::path::{Path, PathBuf};

    use super::*;

    struct RootAccess(PathBuf);

    impl FsAccessPolicy for RootAccess {
        fn is_readable(&self, path: &Path) -> bool {
            path.starts_with(&self.0)
        }

        fn is_writable(&self, _path: &Path) -> bool {
            false
        }
    }

    #[test]
    fn bounded_read_rejects_an_oversized_source_before_loading_content() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let source = root.join("large.log");
        let file = fs::File::create(&source).unwrap();
        file.set_len(4097).unwrap();

        let error = run_read_bounded(
            &root,
            ReadRequest {
                path: FsPath::new("large.log").unwrap(),
                offset: 0,
                limit: 10,
                max_bytes: usize::MAX,
            },
            &RootAccess(root.clone()),
            BoundedReadLimits::new(4096, 1024).unwrap(),
        )
        .unwrap_err();

        assert!(matches!(error, FsError::InvalidArgument(_)));
        assert!(error.to_string().contains("exceeds provider limit 4096"));
    }

    #[test]
    fn bounded_read_distinguishes_utf8_byte_cut_from_complete_line_continuation() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        fs::write(root.join("text"), "雪雪needle\nnext").unwrap();
        for (offset, max_bytes, bytes, more, cut) in [
            (0, 5, "雪", true, true),
            (0, 64, "雪雪needle\n", true, false),
            (1, 64, "next", false, false),
        ] {
            let result = run_read_bounded(
                &root,
                ReadRequest {
                    path: FsPath::new("text").unwrap(),
                    offset,
                    limit: 1,
                    max_bytes,
                },
                &RootAccess(root.clone()),
                BoundedReadLimits::new(1024, 64).unwrap(),
            )
            .unwrap();
            assert_eq!(result.bytes, bytes.as_bytes());
            assert_eq!(result.truncated, more);
            assert_eq!(result.byte_truncated, cut);
        }
    }

    #[test]
    fn bounded_read_caps_retained_response_independently_of_request() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        fs::write(root.join("events.log"), "alpha\nbeta\ngamma\n").unwrap();

        let result = run_read_bounded(
            &root,
            ReadRequest {
                path: FsPath::new("events.log").unwrap(),
                offset: 0,
                limit: 10,
                max_bytes: usize::MAX,
            },
            &RootAccess(root.clone()),
            BoundedReadLimits::new(1024, 5).unwrap(),
        )
        .unwrap();

        assert_eq!(result.bytes, b"alpha");
        assert_eq!(result.total_lines, 3);
        assert!(result.truncated);
        assert!(result.byte_truncated);
    }
}

#[cfg(test)]
mod text_policy_tests {
    use super::*;

    struct Access {
        root: PathBuf,
        bytes: Option<usize>,
        replacements: Option<usize>,
    }

    impl FsAccessPolicy for Access {
        fn is_readable(&self, path: &Path) -> bool {
            path.starts_with(&self.root)
        }

        fn is_writable(&self, path: &Path) -> bool {
            path.starts_with(&self.root)
        }

        fn max_write_bytes(&self) -> Option<usize> {
            self.bytes
        }

        fn max_edit_replacements(&self) -> Option<usize> {
            self.replacements
        }
    }

    #[test]
    fn edit_policy_errors_preserve_the_preimage_and_provider_messages() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let source = "a a";
        fs::write(root.join("text.txt"), source).unwrap();
        let access = Access {
            root: root.clone(),
            bytes: Some(4),
            replacements: Some(1),
        };
        for (old, new, all, expected_message) in [
            ("", "x", false, "old_string must not be empty"),
            ("a", "a", false, "old_string and new_string are identical"),
            (
                "missing",
                "x",
                false,
                "text.txt exceeds provider write limit 4",
            ),
            ("b", "x", false, "old_string was not found"),
            (
                "a",
                "x",
                false,
                "old_string matched 2 times; set replace_all=true or provide a unique string",
            ),
            (
                "a",
                "x",
                true,
                "text.txt exceeds provider Edit replacement limit 1",
            ),
            (
                "a a",
                "😀x",
                false,
                "text.txt exceeds provider write limit 4",
            ),
        ] {
            let error = run_edit(
                &root,
                EditRequest {
                    path: FsPath::new("text.txt").unwrap(),
                    old_string: old.into(),
                    new_string: new.into(),
                    replace_all: all,
                    expected_hash: hash_bytes(source.as_bytes()),
                },
                &access,
            )
            .unwrap_err();
            assert!(
                matches!(error, FsError::InvalidArgument(message) if message == expected_message)
            );
            assert_eq!(fs::read_to_string(root.join("text.txt")).unwrap(), source);
        }
        let access = Access {
            replacements: None,
            ..access
        };
        let error = run_edit(
            &root,
            EditRequest {
                path: FsPath::new("text.txt").unwrap(),
                old_string: "a".into(),
                new_string: "xxx".into(),
                replace_all: true,
                expected_hash: hash_bytes(source.as_bytes()),
            },
            &access,
        )
        .unwrap_err();
        assert!(
            matches!(error, FsError::InvalidArgument(message) if message == "text.txt exceeds provider write limit 4")
        );
        assert_eq!(fs::read_to_string(root.join("text.txt")).unwrap(), source);
    }

    #[test]
    fn edit_keeps_cas_before_content_policy_and_hashes_the_core_result() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        fs::write(root.join("text.txt"), "é😀").unwrap();
        let access = Access {
            root: root.clone(),
            bytes: None,
            replacements: None,
        };
        let error = run_edit(
            &root,
            EditRequest {
                path: FsPath::new("text.txt").unwrap(),
                old_string: String::new(),
                new_string: "x".into(),
                replace_all: false,
                expected_hash: [0; 32],
            },
            &access,
        )
        .unwrap_err();
        assert!(matches!(error, FsError::Conflict(_)));
        let result = run_edit(
            &root,
            EditRequest {
                path: FsPath::new("text.txt").unwrap(),
                old_string: "é".into(),
                new_string: "界".into(),
                replace_all: false,
                expected_hash: hash_bytes("é😀".as_bytes()),
            },
            &access,
        )
        .unwrap();
        assert_eq!(result.replacements, 1);
        assert_eq!(result.bytes_written, 7);
        assert_eq!(result.content_hash, hash_bytes("界😀".as_bytes()));
        assert_eq!(fs::read_to_string(root.join("text.txt")).unwrap(), "界😀");
    }

    #[test]
    fn local_write_remains_binary_safe_and_maps_shared_bounds() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let access = Access {
            root: root.clone(),
            bytes: Some(2),
            replacements: None,
        };
        let result = run_write(
            &root,
            WriteRequest {
                path: FsPath::new("binary").unwrap(),
                content: vec![0xff, 0],
                expected_hash: None,
            },
            &access,
        )
        .unwrap();
        assert_eq!(result.bytes_written, 2);
        assert_eq!(fs::read(root.join("binary")).unwrap(), vec![0xff, 0]);
        let error = run_write(
            &root,
            WriteRequest {
                path: FsPath::new("large").unwrap(),
                content: vec![0xff, 0, 1],
                expected_hash: None,
            },
            &access,
        )
        .unwrap_err();
        assert!(
            matches!(error, FsError::InvalidArgument(message) if message == "large exceeds provider write limit 2")
        );
        assert!(!root.join("large").exists());
    }
}

#[cfg(test)]
mod write_preimage_tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};

    struct Access {
        root: PathBuf,
        opened: AtomicUsize,
        checks: AtomicUsize,
        limit: Option<usize>,
        grow_on_open: bool,
    }
    impl FsAccessPolicy for Access {
        fn is_readable(&self, path: &Path) -> bool {
            path.starts_with(&self.root)
        }
        fn is_writable(&self, path: &Path) -> bool {
            path.starts_with(&self.root)
        }
        fn max_write_bytes(&self) -> Option<usize> {
            self.limit
        }
        fn check_cancelled(&self) -> std::io::Result<()> {
            self.checks.fetch_add(1, AtomicOrdering::SeqCst);
            Ok(())
        }
        fn open_read_file(&self, _: &Path, target: &Path) -> std::io::Result<fs::File> {
            self.opened.fetch_add(1, AtomicOrdering::SeqCst);
            if self.grow_on_open {
                fs::write(target, vec![b'g'; self.limit.unwrap() + 1])?;
            }
            fs::File::open(target)
        }
    }
    fn access(root: &Path) -> Access {
        Access {
            root: root.to_path_buf(),
            opened: AtomicUsize::new(0),
            checks: AtomicUsize::new(0),
            limit: None,
            grow_on_open: false,
        }
    }
    fn write(expected_hash: Option<ContentHash>) -> WriteRequest {
        WriteRequest {
            path: FsPath::new("existing").unwrap(),
            content: b"new".to_vec(),
            expected_hash,
        }
    }
    #[test]
    fn create_new_collision_does_not_open_or_allocate_the_preimage() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("existing"), b"untouched").unwrap();
        let access = access(dir.path());
        assert!(matches!(
            run_write(dir.path(), write(None), &access),
            Err(FsError::Conflict(_))
        ));
        assert_eq!(access.opened.load(AtomicOrdering::SeqCst), 0);
        assert_eq!(fs::read(dir.path().join("existing")).unwrap(), b"untouched");
    }
    #[test]
    fn replacement_streams_the_complete_preimage_and_fences_growth_at_the_provider_limit() {
        let dir = tempfile::tempdir().unwrap();
        let bytes = vec![0xff; READ_BUFFER_BYTES * 3 + 7];
        fs::write(dir.path().join("existing"), &bytes).unwrap();
        let access = access(dir.path());
        run_write(dir.path(), write(Some(hash_bytes(&bytes))), &access).unwrap();
        assert!(access.checks.load(AtomicOrdering::SeqCst) >= 5);
        assert_eq!(fs::read(dir.path().join("existing")).unwrap(), b"new");
        let mut access = access;
        access.limit = Some(READ_BUFFER_BYTES);
        access.grow_on_open = true;
        assert!(matches!(
            run_write(dir.path(), write(Some(hash_bytes(b"new"))), &access),
            Err(FsError::InvalidArgument(_))
        ));
        assert_eq!(
            fs::read(dir.path().join("existing")).unwrap(),
            vec![b'g'; READ_BUFFER_BYTES + 1]
        );
    }
}
