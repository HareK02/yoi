#![cfg(target_os = "linux")]
use crate::*;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
struct Filtered {
    root: PathBuf,
    seen: Arc<Mutex<Vec<PathBuf>>>,
}
impl FsAccessPolicy for Filtered {
    fn resolve_access_path(&self, path: &Path) -> std::io::Result<PathBuf> {
        if path.ends_with("fault-dir") {
            return Err(std::io::ErrorKind::TimedOut.into());
        }
        Ok(path.into())
    }
    fn is_readable(&self, path: &Path) -> bool {
        path.starts_with(&self.root) && !path.starts_with(self.root.join("search/denied"))
    }
    fn is_writable(&self, _: &Path) -> bool {
        false
    }
    fn open_traversal_root(
        &self,
        _: &Path,
        resolved: &Path,
    ) -> std::io::Result<Option<FsTraversalRoot>> {
        use std::os::fd::AsRawFd;
        let file = std::fs::File::open(resolved)?;
        let walk = PathBuf::from(format!("/proc/self/fd/{}", file.as_raw_fd()));
        Ok(Some(FsTraversalRoot::new_at(
            walk,
            file,
            resolved.to_path_buf(),
        )))
    }
    fn traversal_filter(&self) -> Option<FsTraversalFilter> {
        let denied = self.root.join("search/denied");
        let seen = self.seen.clone();
        Some(Arc::new(move |path, _| {
            seen.lock().unwrap().push(path.to_path_buf());
            !path.starts_with(&denied)
        }))
    }
    fn open_read_file(&self, _: &Path, resolved: &Path) -> std::io::Result<std::fs::File> {
        assert!(
            !resolved.starts_with(self.root.join("search/denied")),
            "denied source opened"
        );
        std::fs::File::open(resolved)
    }
}
#[test]
fn descriptor_search_anchor_and_predicate_prune_before_denied_directory_descent() {
    let root = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(root.path().join("search/denied/deep")).unwrap();
    std::fs::write(root.path().join("search/allowed.txt"), "needle allowed").unwrap();
    std::fs::write(
        root.path().join("search/denied/deep/secret.txt"),
        "needle secret",
    )
    .unwrap();
    std::fs::write(root.path().join("outside.txt"), "needle outside").unwrap();
    let policy = Filtered {
        root: root.path().to_path_buf(),
        seen: Arc::new(Mutex::new(Vec::new())),
    };
    let glob = run_glob(
        root.path(),
        &root.path().join("search"),
        GlobRequest {
            path: FsPath::new("search").unwrap(),
            pattern: "**/*.txt".into(),
            limit: 100,
        },
        &policy,
    )
    .unwrap();
    assert_eq!(glob.paths, vec![FsPath::new("search/allowed.txt").unwrap()]);
    let grep = run_grep(
        root.path(),
        root.path().join("search"),
        GrepRequest {
            path: FsPath::new("search").unwrap(),
            pattern: "needle".into(),
            glob: None,
            file_type: None,
            case_insensitive: false,
            before_context: 0,
            after_context: 0,
            multiline: false,
            output_mode: GrepOutputMode::Content,
            offset: 0,
            limit: 100,
        },
        &policy,
    )
    .unwrap();
    assert_eq!(grep.paths, vec![FsPath::new("search/allowed.txt").unwrap()]);
    let seen = policy.seen.lock().unwrap();
    assert!(
        seen.iter()
            .any(|path| path == &root.path().join("search/denied"))
    );
    assert!(
        !seen
            .iter()
            .any(|path| path.starts_with(root.path().join("search/denied/deep")))
    );
    assert!(
        !seen
            .iter()
            .any(|path| path == &root.path().join("outside.txt"))
    );
}

fn searches(root: &Path, policy: &dyn FsAccessPolicy) -> [Result<Vec<FsPath>, FsError>; 2] {
    let glob = run_glob(
        root,
        root,
        GlobRequest {
            path: FsPath::root(),
            pattern: "**/*.txt".into(),
            limit: 100,
        },
        policy,
    );
    let grep = run_grep(
        root,
        root.into(),
        GrepRequest {
            path: FsPath::root(),
            pattern: "needle".into(),
            glob: Some("**/*.txt".into()),
            file_type: None,
            case_insensitive: false,
            before_context: 0,
            after_context: 0,
            multiline: false,
            output_mode: GrepOutputMode::Content,
            offset: 0,
            limit: 100,
        },
        policy,
    );
    [glob.map(|r| r.paths), grep.map(|r| r.paths)]
}
struct Plain;
impl FsAccessPolicy for Plain {
    fn is_readable(&self, path: &Path) -> bool {
        !path.components().any(|c| c.as_os_str() == "denied")
    }
    fn is_writable(&self, _: &Path) -> bool {
        false
    }
    fn read_metadata(&self, logical: &Path, resolved: &Path) -> std::io::Result<std::fs::Metadata> {
        if logical.ends_with("metadata.txt") {
            return Err(std::io::ErrorKind::TimedOut.into());
        }
        std::fs::metadata(resolved)
    }
    fn resolve_access_path(&self, path: &Path) -> std::io::Result<PathBuf> {
        if path.ends_with("fault.txt") {
            return Err(std::io::Error::other("private provider detail"));
        }
        resolve_access_path(path)
    }
}
#[test]
fn scan_resolve_failure_is_not_an_empty_or_partial_success() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    std::fs::write(root.join("fault.txt"), "needle").unwrap();
    for partial in [false, true] {
        if partial {
            std::fs::write(root.join("visible.txt"), "needle").unwrap();
        }
        let results = searches(root, &Plain);
        assert!(
            results.iter().all(|r| matches!(r, Err(FsError::Io { .. }))),
            "{results:?}"
        );
    }
}
#[test]
fn glob_link_metadata_failure_is_not_an_exclusion() {
    let root = tempfile::tempdir().unwrap();
    std::fs::write(root.path().join("target"), "needle").unwrap();
    std::os::unix::fs::symlink("target", root.path().join("metadata.txt")).unwrap();
    let [glob, grep] = searches(root.path(), &Plain);
    assert!(
        matches!(glob, Err(FsError::Io { source, .. }) if source.kind() == std::io::ErrorKind::TimedOut)
    );
    assert!(grep.unwrap().is_empty());
}
#[test]
fn scan_exclusions_do_not_disclose_failures() {
    use std::os::unix::{fs::symlink, net::UnixListener};
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    std::fs::write(root.join(".ignore"), "ignored/\n").unwrap();
    for dir in ["denied", "ignored"] {
        std::fs::create_dir(root.join(dir)).unwrap();
        std::fs::write(root.join(dir).join("fault.txt"), "needle").unwrap();
    }
    symlink("denied/fault.txt", root.join("alias.txt")).unwrap();
    symlink("missing", root.join("broken.txt")).unwrap();
    let _socket = UnixListener::bind(root.join("special.txt")).unwrap();
    for result in searches(root, &Plain) {
        assert!(result.unwrap().is_empty());
    }
}
#[test]
fn scan_os_denial_fails_for_authorized_files_and_directories_only() {
    use std::os::unix::fs::PermissionsExt;
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    for name in ["file.txt", "folder", "denied"] {
        let path = root.join(name);
        if name == "file.txt" {
            std::fs::write(&path, "needle").unwrap();
        } else {
            std::fs::create_dir(&path).unwrap();
        }
        let permissions = path.metadata().unwrap().permissions();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0)).unwrap();
        let denied = std::fs::File::open(&path)
            .is_err_and(|e| e.kind() == std::io::ErrorKind::PermissionDenied);
        let results = searches(root, &Plain);
        std::fs::set_permissions(&path, permissions).unwrap();
        if name == "denied" {
            for result in results {
                assert!(result.unwrap().is_empty());
            }
        } else if denied {
            for result in results {
                assert!(
                    matches!(result, Err(FsError::Io { source, .. })
                    if source.kind() == std::io::ErrorKind::PermissionDenied),
                    "{name}"
                );
            }
        }
        if path.is_file() {
            std::fs::remove_file(path).unwrap();
        } else {
            std::fs::remove_dir(path).unwrap();
        }
    }
}

#[test]
fn descriptor_directory_resolution_only_fails_for_nonignored_entries() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    std::fs::create_dir(root.join("fault-dir")).unwrap();
    let policy = Filtered {
        root: root.into(),
        seen: Default::default(),
    };
    for result in searches(root, &policy) {
        assert!(
            matches!(result,Err(FsError::Io{source,..}) if source.kind()==std::io::ErrorKind::TimedOut)
        );
    }
    std::fs::write(root.join(".ignore"), "fault-dir/\n").unwrap();
    for result in searches(root, &policy) {
        assert!(result.unwrap().is_empty());
    }
}
