//! Both walks prune excluded branches before consuming directory streams.
//! The descriptor walk also controls directory opens, ignore discovery and
//! cancellation while scanning rejected entries.
use crate::descriptor_ignore::DescriptorIgnores;
use crate::{FsAccessPolicy, FsError, FsTraversalFilter};
use std::path::{Path, PathBuf};
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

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
    fn walk_error(
        &self,
        error: ignore::Error,
        filter: Option<&FsTraversalFilter>,
    ) -> Option<FsError> {
        let source = match error {
            ignore::Error::WithPath { path, err } => {
                // A sparse grant can require traversing an ancestor without
                // granting read access to the ancestor itself. Attribute this
                // failure to the search base, not to the private intermediate.
                let needed =
                    self.visible(&path) || filter.is_some_and(|filter| filter(&path, true));
                if !needed {
                    return None;
                }
                err.into_io_error()?
            }
            // A read_dir stream failure can have no entry name at all.
            ignore::Error::Io(source) => source,
            _ => return None,
        };
        // ignore wraps the original OS error inside a path-bearing walkdir
        // error. Preserve the OS provenance, never its path or display text.
        let code = source.raw_os_error().or_else(|| {
            source
                .get_ref()?
                .source()?
                .downcast_ref::<std::io::Error>()?
                .raw_os_error()
        });
        let safe = code
            .map(std::io::Error::from_raw_os_error)
            .unwrap_or_else(|| source.kind().into());
        Some(FsError::io(self.base, safe))
    }
}

pub(crate) struct Entry {
    pub path: PathBuf,
    pub kind: Option<std::fs::FileType>,
}
pub(crate) enum Walk<'a> {
    Plain {
        walk: ignore::Walk,
        scope: ScanScope<'a>,
        visited: Arc<AtomicUsize>,
        filter: Option<FsTraversalFilter>,
    },
    Descriptor(DescriptorWalk<'a>),
}
impl<'a> Walk<'a> {
    pub fn plain(
        builder: &mut ignore::WalkBuilder,
        scope: ScanScope<'a>,
        include_file_links: bool,
    ) -> Self {
        // walkdir loses the parent path on read_dir stream errors. Reject
        // excluded subtrees before it can consume their streams.
        // Include rejected directories in the budget. Yield at the limit
        // so the outer iterator stops even on a long run of rejections.
        let count = Arc::new(AtomicUsize::new(1)); // root bypasses filter_entry
        let visited = count.clone();
        let filter = scope.access.plain_directory_filter(
            scope.base,
            scope.resolved_base,
            include_file_links,
        );
        let prune = filter.clone();
        builder.filter_entry(move |entry| {
            visited.fetch_add(1, Ordering::Relaxed) >= crate::MAX_TRAVERSAL_ENTRIES
                || !entry.file_type().is_some_and(|kind| kind.is_dir())
                || prune
                    .as_ref()
                    .is_none_or(|filter| filter(entry.path(), true))
        });
        Self::Plain {
            walk: builder.build(),
            scope,
            visited: count,
            filter,
        }
    }
    pub fn descriptor(
        root: &Path,
        access: &'a dyn FsAccessPolicy,
        ignores: DescriptorIgnores,
    ) -> Self {
        Self::Descriptor(DescriptorWalk {
            ignores,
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
            Self::Plain {
                walk,
                scope,
                visited,
                filter,
            } => loop {
                let entry = walk.next()?;
                if visited.load(Ordering::Relaxed) > crate::MAX_TRAVERSAL_ENTRIES {
                    return Some(Err(FsError::InvalidArgument(
                        "search traversal exceeds provider entry limit".into(),
                    )));
                }
                match entry {
                    Ok(entry) => {
                        return Some(Ok(Entry {
                            path: entry.path().to_path_buf(),
                            kind: entry.file_type(),
                        }));
                    }
                    Err(error) => {
                        if let Some(error) = scope.walk_error(error, filter.as_ref()) {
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
    ignores: DescriptorIgnores,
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
            if metadata.is_dir() {
                self.ignores.load_directory(&root, self.access)?;
            }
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
                        || (self.ignores.is_ignored(&path, false)
                            && self.ignores.is_ignored(&path, true))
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
            if !selected || self.ignores.is_ignored(&path, kind.is_dir()) {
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
                self.ignores.load_directory(&path, self.access)?;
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
    fn plain_walk_stream_errors_can_only_arise_in_selected_branches() {
        struct Restricted;
        impl FsAccessPolicy for Restricted {
            fn is_readable(&self, path: &Path) -> bool {
                !path.ends_with("excluded")
            }
            fn is_writable(&self, _: &Path) -> bool {
                false
            }
            fn traversal_filter(&self) -> Option<FsTraversalFilter> {
                Some(Arc::new(|path, _| !path.ends_with("excluded")))
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let scope = ScanScope {
            base: root,
            resolved_base: root,
            access: &Restricted,
        };
        for name in ["excluded", "selected"] {
            let path = root.join(name);
            std::fs::create_dir(&path).unwrap();
            std::fs::write(path.join("probe"), "x").unwrap();
            // Inject the same pathless error at the point an entry from the stream reaches the iterator.
            let result = Walk::plain(&mut ignore::WalkBuilder::new(root), scope, false)
                .try_for_each(|entry| {
                    if entry?.path.ends_with("probe") {
                        return Err(scope
                            .walk_error(
                                ignore::Error::Io(std::io::ErrorKind::TimedOut.into()),
                                None,
                            )
                            .unwrap());
                    }
                    Ok(())
                });
            assert_eq!(result.is_err(), name == "selected");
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
        let Walk::Descriptor(mut walk) = Walk::descriptor(
            root.path(),
            &policy,
            DescriptorIgnores::new(root.path(), root.path(), &policy).unwrap(),
        ) else {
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
            cancel_at: 12,
        };
        let mut walk = Walk::descriptor(
            root.path(),
            &policy,
            DescriptorIgnores::new(root.path(), root.path(), &policy).unwrap(),
        );
        assert!(walk.next().unwrap().is_ok());
        policy.calls.store(0, Ordering::Relaxed);
        assert!(
            matches!(walk.next().unwrap(), Err(FsError::Io { source, .. }) if source.kind() == std::io::ErrorKind::Interrupted)
        );
    }
}
