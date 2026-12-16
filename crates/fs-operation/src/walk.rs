//! Bounded descriptor-provider walk shared by Glob and Grep. Unlike a
//! WalkBuilder predicate, this iterator counts even rejected entries and checks
//! cancellation while scanning them. Denied directories are never enumerated.
use crate::{FsAccessPolicy, FsError, FsTraversalFilter};
use std::path::{Path, PathBuf};

// Neither walker follows links below the authorized base. Use the projected
// identity only to attribute failures on ordinary entries. It cannot authorize
// an open or establish visibility of an unresolved link target.
#[derive(Clone, Copy)]
pub(crate) struct ScanScope<'a> {
    pub access: &'a dyn FsAccessPolicy,
    pub base: &'a Path,
    pub resolved_base: &'a Path,
}
impl ScanScope<'_> {
    fn visible(&self, path: &Path) -> bool {
        path.strip_prefix(self.base).is_ok_and(|relative| {
            relative.to_str().is_some()
                && self
                    .access
                    .is_readable_paths(path, &self.resolved_base.join(relative))
        })
    }
    pub fn resolve(&self, path: &Path, link: bool) -> Result<Option<PathBuf>, FsError> {
        match self.access.resolve_access_path(path) {
            Ok(resolved) => Ok(self
                .access
                .is_readable_paths(path, &resolved)
                .then_some(resolved)),
            Err(_) if link || !self.visible(path) => Ok(None),
            Err(error) => Err(FsError::io(path, error)),
        }
    }
    fn walk_error(&self, error: ignore::Error) -> Option<FsError> {
        match error {
            ignore::Error::WithPath { path, err } if self.visible(&path) => {
                err.into_io_error().map(|source| FsError::io(path, source))
            }
            // A read_dir stream failure can have no entry name at all.
            ignore::Error::Io(source) => Some(FsError::io(self.base, source)),
            _ => None,
        }
    }
}

pub(crate) struct Entry {
    pub path: PathBuf,
    pub kind: Option<std::fs::FileType>,
}
pub(crate) enum Walk<'a> {
    Plain(ignore::Walk, ScanScope<'a>),
    Descriptor(DescriptorWalk<'a>),
}
impl<'a> Walk<'a> {
    /// A rejected directory has been yielded but not enumerated yet. Keep
    /// ignore pruning inside the same bounded descriptor walk as scope pruning.
    pub fn skip_current_dir(&mut self) {
        if let Self::Descriptor(walk) = self {
            walk.pending = None;
        }
    }
    pub fn descriptor(root: &Path, access: &'a dyn FsAccessPolicy) -> Self {
        Self::Descriptor(DescriptorWalk {
            access,
            filter: access.traversal_filter(),
            pending: Some((root.to_path_buf(), 0)),
            root: Some(root.to_path_buf()),
            stack: Vec::new(),
            visited: 0,
            failed: false,
        })
    }
}
impl Iterator for Walk<'_> {
    type Item = Result<Entry, FsError>;
    fn next(&mut self) -> Option<Self::Item> {
        match self {
            Self::Plain(walk, scope) => loop {
                match walk.next()? {
                    Ok(entry) => {
                        return Some(Ok(Entry {
                            path: entry.path().to_path_buf(),
                            kind: entry.file_type(),
                        }));
                    }
                    Err(error) => {
                        if let Some(error) = scope.walk_error(error) {
                            return Some(Err(error));
                        }
                    }
                }
            },
            Self::Descriptor(walk) => walk.next(),
        }
    }
}
pub(crate) struct DescriptorWalk<'a> {
    access: &'a dyn FsAccessPolicy,
    filter: Option<FsTraversalFilter>,
    root: Option<PathBuf>,
    pending: Option<(PathBuf, usize)>,
    stack: Vec<(PathBuf, usize, std::fs::ReadDir)>,
    visited: usize,
    failed: bool,
}
impl DescriptorWalk<'_> {
    fn next_entry(&mut self) -> Result<Option<Entry>, FsError> {
        if let Some(root) = self.root.take() {
            self.access
                .check_cancelled()
                .map_err(|e| FsError::io(&root, e))?;
            let resolved = self
                .access
                .resolve_access_path(&root)
                .map_err(|e| FsError::io(&root, e))?;
            let metadata = self
                .access
                .read_metadata(&root, &resolved)
                .map_err(|e| FsError::io(&root, e))?;
            return Ok(Some(Entry {
                path: root,
                kind: Some(metadata.file_type()),
            }));
        }
        loop {
            if let Some((path, depth)) = self.pending.take() {
                self.access
                    .check_cancelled()
                    .map_err(|e| FsError::io(&path, e))?;
                let selected = self
                    .filter
                    .as_ref()
                    .is_none_or(|filter| filter(&path, true));
                let resolved = self
                    .access
                    .resolve_access_path(&path)
                    .map_err(|e| FsError::io(&path, e))?;
                if selected && self.access.can_enumerate_directory(&path, &resolved) {
                    if depth >= 128 {
                        return Err(FsError::InvalidArgument(
                            "descriptor traversal depth exceeds provider limit 128".into(),
                        ));
                    }
                    let entries = self
                        .access
                        .open_read_dir(&path, &resolved)
                        .map_err(|e| FsError::io(&path, e))?;
                    self.stack.push((path, depth, entries));
                }
            }
            let Some((parent, depth, entries)) = self.stack.last_mut() else {
                return Ok(None);
            };
            self.access
                .check_cancelled()
                .map_err(|e| FsError::io(&*parent, e))?;
            let Some(entry) = entries.next() else {
                self.stack.pop();
                continue;
            };
            self.visited = self.visited.saturating_add(1);
            if self.visited > crate::MAX_TRAVERSAL_ENTRIES {
                return Err(FsError::InvalidArgument(
                    "descriptor traversal exceeds provider entry limit".into(),
                ));
            }
            let entry = entry.map_err(|e| FsError::io(&*parent, e))?;
            if entry.file_name().to_str().is_none() {
                continue;
            }
            let path = parent.join(entry.file_name());
            // On filesystems without d_type the type lookup itself can fail.
            // Do not surface an error for a name rejected in both roles.
            let kind = match entry.file_type() {
                Ok(kind) => kind,
                Err(error) => {
                    if self
                        .filter
                        .as_ref()
                        .is_some_and(|filter| !filter(&path, false) && !filter(&path, true))
                        || !self.access.is_readable_paths(&path, &path)
                    {
                        continue;
                    }
                    return Err(FsError::io(&path, error));
                }
            };
            let selected = self
                .filter
                .as_ref()
                .is_none_or(|filter| filter(&path, kind.is_dir()));
            if !selected {
                continue;
            }
            // Files are resolved by the consumer after ignore/type selection.
            // Confined traversal never follows links, including file links.
            if !kind.is_dir() && !kind.is_file() {
                continue;
            }
            if kind.is_dir() {
                let scope = ScanScope {
                    access: self.access,
                    base: parent,
                    resolved_base: parent,
                };
                if scope.resolve(&path, false)?.is_none() {
                    continue;
                }
                self.pending = Some((path.clone(), depth.saturating_add(1)));
            }
            return Ok(Some(Entry {
                path,
                kind: Some(kind),
            }));
        }
    }
}
impl Iterator for DescriptorWalk<'_> {
    type Item = Result<Entry, FsError>;
    fn next(&mut self) -> Option<Self::Item> {
        if self.failed {
            return None;
        }
        match self.next_entry() {
            Ok(entry) => entry.map(Ok),
            Err(error) => {
                self.failed = true;
                Some(Err(error))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    struct RejectFiles {
        calls: AtomicUsize,
        cancel_at: usize,
    }
    impl FsAccessPolicy for RejectFiles {
        fn is_readable(&self, _: &Path) -> bool {
            true
        }
        fn is_writable(&self, _: &Path) -> bool {
            false
        }
        fn traversal_filter(&self) -> Option<FsTraversalFilter> {
            Some(Arc::new(|_, directory| directory))
        }
        fn check_cancelled(&self) -> std::io::Result<()> {
            if self.calls.fetch_add(1, Ordering::Relaxed) >= self.cancel_at {
                Err(std::io::Error::from(std::io::ErrorKind::Interrupted))
            } else {
                Ok(())
            }
        }
    }
    #[test]
    fn descriptor_walk_counts_rejected_entries_toward_the_entry_budget() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("rejected"), "must not be opened").unwrap();
        let policy = RejectFiles {
            calls: AtomicUsize::new(0),
            cancel_at: usize::MAX,
        };
        let Walk::Descriptor(mut walk) = Walk::descriptor(root.path(), &policy) else {
            panic!()
        };
        assert!(walk.next().unwrap().is_ok());
        walk.visited = crate::MAX_TRAVERSAL_ENTRIES;
        assert!(matches!(
            walk.next().unwrap(),
            Err(FsError::InvalidArgument(_))
        ));
    }
    #[test]
    fn descriptor_walk_checks_cancellation_while_scanning_only_rejected_entries() {
        let root = tempfile::tempdir().unwrap();
        for index in 0..20 {
            std::fs::write(root.path().join(index.to_string()), "must not be opened").unwrap();
        }
        let policy = RejectFiles {
            calls: AtomicUsize::new(0),
            cancel_at: 4,
        };
        let mut walk = Walk::descriptor(root.path(), &policy);
        assert!(walk.next().unwrap().is_ok());
        assert!(
            matches!(walk.next().unwrap(), Err(FsError::Io { source, .. }) if source.kind() == std::io::ErrorKind::Interrupted)
        );
    }
}
