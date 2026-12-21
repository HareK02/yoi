//! Ordinary mount-safe removal uses the existing materialization record and current contents.
//!
//! The provider lease fences Runtime writers. Mount preflight precedes Git and record reads;
//! descriptor-relative checks reject mounts and never follow symlinks during unlink. No tree-wide
//! inventory is captured. Git admission and per-entry checks are not an atomic snapshot against
//! unmanaged processes, which must be quiescent.
//!
//! Keep `.git` until the payload is gone and the materialization record until last. Missing
//! tracked files remain dirty on retry; ignored entries in a pending checkout cannot be attributed
//! to the earlier attempt. Once Git is unusable, only an empty or absent checkout with a valid
//! materialization record can finish automatically. A fresh explicit partial-discard request may
//! remove managed pending residue if the standalone Git layout is incomplete, but cannot override
//! a dirty or unrelated usable checkout. Final rmdir refusal restores the management record only
//! in the same root; an abrupt stop between the two syscalls can leave ownership unprovable.
//! Resuming work with a usable checkout returns the managed state to Active before use.
//! Missing ownership evidence is not permission to remove.
use super::*;
use std::io;

fn cause(reason: WorkdirManagementReason) -> WorkingDirectoryDiagnostic {
    WorkingDirectoryDiagnostic::new(reason, reason.explanation())
}

pub(super) fn os_failure(id: &str, action: &str, error: io::Error) -> WorkingDirectoryDiagnostic {
    let kind = match error.raw_os_error() {
        Some(libc::EXDEV) => WorkdirManagementReason::CleanupMountPresent,
        Some(libc::ENOSYS | libc::EOPNOTSUPP | libc::EINVAL) => {
            WorkdirManagementReason::CleanupMountCheckUnavailable
        }
        Some(libc::EACCES | libc::EPERM) => WorkdirManagementReason::CleanupPermissionDenied,
        Some(libc::EBUSY | libc::ENOTEMPTY | libc::EAGAIN) => {
            WorkdirManagementReason::CleanupResourceBusy
        }
        _ => WorkdirManagementReason::CleanupStorageUnavailable,
    };
    tracing::warn!(target: "yoi::workdir_cleanup", working_directory_id = id,
        action, cause = kind.as_str(), raw_os_error = ?error.raw_os_error(), error = %error,
        "Runtime-private working directory cleanup failure");
    cause(kind)
}

pub(super) fn remove(
    materializer: &RuntimeGitMaterializer,
    id: &str,
    discard_partial: bool,
) -> Result<WorkingDirectoryStatus, WorkingDirectoryDiagnostic> {
    let result = remove_checked(materializer, id, discard_partial);
    if let Err(error) = &result {
        tracing::warn!(target: "yoi::workdir_cleanup", working_directory_id = id,
            action = "cleanup_working_directory", code = %error.code,
            "working directory removal blocked");
    }
    result
}

#[cfg(not(target_os = "linux"))]
fn remove_checked(
    _materializer: &RuntimeGitMaterializer,
    _id: &str,
    _discard_partial: bool,
) -> Result<WorkingDirectoryStatus, WorkingDirectoryDiagnostic> {
    // No fallback to remove_dir_all: mount safety is a precondition.
    Err(cause(WorkdirManagementReason::CleanupMountCheckUnavailable))
}

#[cfg(target_os = "linux")]
use linux::*;

#[cfg(target_os = "linux")]
fn remove_checked(
    materializer: &RuntimeGitMaterializer,
    id: &str,
    discard_partial: bool,
) -> Result<WorkingDirectoryStatus, WorkingDirectoryDiagnostic> {
    remove_with_mount_info(materializer, id, discard_partial, || {
        fs::read("/proc/self/mountinfo")
    })
}

#[cfg(target_os = "linux")]
fn remove_with_mount_info(
    materializer: &RuntimeGitMaterializer,
    id: &str,
    discard_partial: bool,
    mount_info: impl FnOnce() -> io::Result<Vec<u8>>,
) -> Result<WorkingDirectoryStatus, WorkingDirectoryDiagnostic> {
    use std::ffi::OsStr;
    let not_found = || {
        WorkingDirectoryDiagnostic::new(
            WorkdirManagementReason::NotFound,
            "Runtime working directory was not found",
        )
    };
    let io = |action, error| os_failure(id, action, error);
    let parent = fs::File::open(&materializer.runtime_root).map_err(|error| {
        if error.kind() == io::ErrorKind::NotFound {
            not_found()
        } else {
            io("open_runtime_root", error)
        }
    })?;
    let root_name = OsStr::new(id);
    let record_name = OsStr::new(MATERIALIZATION_RECORD);
    let checkout_name = OsStr::new(CHECKOUT_DIR);
    let git_name = OsStr::new(".git");
    let tree = open_directory(&parent, root_name).map_err(|error| match error.raw_os_error() {
        Some(libc::ENOENT) => not_found(),
        Some(libc::ELOOP | libc::ENOTDIR) => {
            cause(WorkdirManagementReason::CleanupOwnershipUnknown)
        }
        _ => io("open_cleanup_root", error),
    })?;
    check_mounts(
        &materializer.working_directory_root(id),
        &mount_info().map_err(|error| {
            let _ = io("read_mountinfo", error);
            cause(WorkdirManagementReason::CleanupMountCheckUnavailable)
        })?,
    )?;
    let (mut record, mut record_identity) = read_record(&tree).map_err(|error| {
        if error.kind() == io::ErrorKind::InvalidData
            || matches!(
                error.raw_os_error(),
                Some(libc::ENOENT | libc::ELOOP | libc::ENOTDIR)
            )
        {
            cause(WorkdirManagementReason::CleanupOwnershipUnknown)
        } else {
            io("read_materialization_record", error)
        }
    })?;
    validate_record(materializer, id, &record.working_directory, &record.root)?;
    let pending = match record.working_directory.status {
        WorkingDirectoryStatusKind::Active => false,
        WorkingDirectoryStatusKind::CleanupPending => true,
        _ => return Err(cause(WorkdirManagementReason::CleanupOwnershipUnknown)),
    };
    // Deprecated sibling records are never evidence or an admission condition.
    // Retire only files for this verified target, never sweep the shared directory.
    if let Err(error) = discard_legacy_files(&parent, id) {
        let _ = io("discard_legacy_cleanup_files", error);
    }
    if !contains_only(&tree, &[record_name, checkout_name]).map_err(|e| io("inspect_layout", e))? {
        return Err(cause(WorkdirManagementReason::CleanupChangesUnknown));
    }
    let checkout = match open_directory(&tree, checkout_name) {
        Ok(checkout) => Some(checkout),
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => return Err(checkout_error(id, "open_checkout", error)),
    };
    let has_payload = match &checkout {
        Some(checkout) => !contains_only(checkout, &[]).map_err(|e| io("inspect_checkout", e))?,
        None => false,
    };
    let git = if let Some(checkout) = &checkout
        && has_payload
    {
        match open_directory(checkout, git_name) {
            Ok(git) => {
                match inspect_git(&record.root, &["rev-parse", "--verify", "HEAD^{tree}"]) {
                    Ok(_) => {
                        check_creation_commit(
                            &record.root,
                            &record.working_directory.evidence.resolved_commit,
                        )?;
                        check_clean_checkout(&record.root, pending && !discard_partial)?;
                    }
                    Err(_)
                        if pending
                            && discard_partial
                            && incomplete_standalone_git(&git)
                                .map_err(|e| io("inspect_git_layout", e))? => {}
                    Err(error) => return Err(error),
                }
                verify_directory(checkout, git_name, &git).map_err(|e| io("recheck_git", e))?;
                Some(git)
            }
            Err(error) if pending && discard_partial && error.kind() == io::ErrorKind::NotFound => {
                None
            }
            Err(error) => return Err(checkout_error(id, "open_git", error)),
        }
    } else {
        None
    };
    verify_directory(&parent, root_name, &tree).map_err(|e| io("recheck_root", e))?;
    if let Some(checkout) = &checkout {
        verify_directory(&tree, checkout_name, checkout).map_err(|e| io("recheck_checkout", e))?;
    }
    // Never modify the shared parent, and catch lack of permission before
    // committing to any Workdir deletion or permission changes.
    check_parent_removal_access(&parent).map_err(|e| io("check_parent_removal_access", e))?;
    prepare_known_directory(&tree).map_err(|e| io("prepare_root_permissions", e))?;
    if !pending {
        // Update only the existing lifecycle field, not deletion evidence.
        record.working_directory.status = WorkingDirectoryStatusKind::CleanupPending;
        record_identity = replace_record(&tree, &record, record_identity)
            .map_err(|e| io("mark_cleanup_pending", e))?;
    }
    if let Some(checkout) = &checkout {
        if has_payload {
            // Never erase a newly appeared .git on the Git-absent path. An
            // initially empty checkout goes straight to rmdir without walking.
            erase_children(checkout, Some(git_name), 0)
                .map_err(|e| io("unlink_checkout_payload", e))?;
        }
        if let Some(git) = git {
            if !contains_only(checkout, &[git_name]).map_err(|e| io("recheck_payload", e))? {
                return Err(cause(WorkdirManagementReason::CleanupChangesPresent));
            }
            verify_directory(&tree, checkout_name, checkout)
                .map_err(|e| io("recheck_checkout", e))?;
            verify_directory(checkout, git_name, &git).map_err(|e| io("recheck_git", e))?;
            prepare_known_directory(checkout).map_err(|e| io("prepare_checkout_permissions", e))?;
            // After admission and payload removal, deliberately retire HEAD
            // first. An interruption from here is a recognizable partial Git
            // teardown, not a usable checkout with protected tracked changes.
            erase_git_head(&git).map_err(|e| io("unlink_git_head", e))?;
            erase_children(&git, None, 0).map_err(|e| io("unlink_git_contents", e))?;
            unlink_directory(checkout, git_name, &git).map_err(|e| io("unlink_git", e))?;
        }
        unlink_directory(&tree, checkout_name, checkout).map_err(|e| io("unlink_checkout", e))?;
    }
    if !contains_only(&tree, &[record_name]).map_err(|e| io("recheck_layout", e))? {
        return Err(cause(WorkdirManagementReason::CleanupChangesPresent));
    }
    verify_directory(&parent, root_name, &tree).map_err(|e| io("recheck_root", e))?;
    unlink_record(&tree, record_identity).map_err(|e| io("unlink_materialization_record", e))?;
    if let Err(error) = unlink_directory(&parent, root_name, &tree) {
        // The kernel refused final removal. Keep the *same* management record
        // only if the original directory is still at this name; never overwrite
        // a replacement. There is no independent recovery file or inventory.
        if let Err(restore_error) = restore_pending_record(&parent, root_name, &tree, &record) {
            let _ = io("restore_materialization_after_rmdir_failure", restore_error);
        }
        return Err(io("unlink_cleanup_root", error));
    }
    parent
        .sync_all()
        .map_err(|e| io("sync_physical_removal", e))?;
    let _ = materializer.repository_access.remove_pending(id);
    let mut summary = record.working_directory.status_summary();
    summary.status = WorkingDirectoryStatusKind::NotFound;
    summary.cleanliness = Some("unknown".to_string());
    Ok(WorkingDirectoryStatus { summary })
}

#[cfg(target_os = "linux")]
fn checkout_error(id: &str, action: &str, error: io::Error) -> WorkingDirectoryDiagnostic {
    match error.raw_os_error() {
        Some(libc::ENOENT | libc::ENOTDIR | libc::ELOOP) => {
            cause(WorkdirManagementReason::CleanupChangesUnknown)
        }
        _ => os_failure(id, action, error),
    }
}

#[cfg(target_os = "linux")]
fn open_git(checkout: &fs::File, id: &str) -> Result<fs::File, WorkingDirectoryDiagnostic> {
    open_directory(checkout, std::ffi::OsStr::new(".git"))
        .map_err(|e| checkout_error(id, "open_git", e))
}

#[cfg(target_os = "linux")]
fn inspect_git(root: &Path, args: &[&str]) -> Result<bool, WorkingDirectoryDiagnostic> {
    let mut command = isolated_git_command();
    command
        .env("GIT_OPTIONAL_LOCKS", "0")
        // Inspect this checkout, not a parent repository or an inherited index.
        .env_remove("GIT_INDEX_FILE")
        .env_remove("GIT_COMMON_DIR")
        .args([
            "-c",
            "core.fsmonitor=false",
            "-c",
            "core.untrackedCache=false",
            "-C",
        ])
        .arg(root)
        .args(["--git-dir=.git", "--work-tree=."])
        .args(args);
    let output = run_repository_git_output(command, REPOSITORY_COMMAND_TIMEOUT)
        .map_err(|_| cause(WorkdirManagementReason::CleanupChangesUnknown))?;
    if !output.status.success() || (!output.stdout.complete && output.stdout.bytes.is_empty()) {
        return Err(cause(WorkdirManagementReason::CleanupChangesUnknown));
    }
    // Status callers only need emptiness; truncation of nonempty output is fine.
    Ok(output.stdout.bytes.is_empty())
}

#[cfg(target_os = "linux")]
fn check_git(root: &Path, creation_commit: &str) -> Result<(), WorkingDirectoryDiagnostic> {
    inspect_git(root, &["rev-parse", "--verify", "HEAD^{tree}"])?;
    check_creation_commit(root, creation_commit)
}

#[cfg(target_os = "linux")]
fn check_creation_commit(
    root: &Path,
    creation_commit: &str,
) -> Result<(), WorkingDirectoryDiagnostic> {
    // A clean unrelated repository at `checkout` is not the materialization.
    // The creation object must still exist, but HEAD can have legitimately moved.
    inspect_git(
        root,
        &[
            "rev-parse",
            "--verify",
            "--end-of-options",
            &format!("{creation_commit}^{{commit}}"),
        ],
    )?;
    Ok(())
}

#[cfg(target_os = "linux")]
fn check_clean_checkout(root: &Path, pending: bool) -> Result<(), WorkingDirectoryDiagnostic> {
    let status = [
        "status",
        "--porcelain",
        "--untracked-files=normal",
        "--ignore-submodules=none",
    ];
    if !inspect_git(root, &status)? {
        return Err(cause(WorkdirManagementReason::CleanupChangesPresent));
    }
    if pending && !inspect_git(root, &[&status[..], &["--ignored=matching"]].concat())? {
        return Err(cause(WorkdirManagementReason::CleanupChangesUnknown));
    }
    Ok(())
}

/// Return a usable checkout to ordinary work, dropping the partial-discard state
/// before effects. Listing, preflight and passive session bindings do not do this.
#[cfg(target_os = "linux")]
pub(super) fn resume_working_use(root: &Path, id: &str) -> Result<(), WorkingDirectoryDiagnostic> {
    use std::ffi::OsStr;
    let io = |action, e| os_failure(id, action, e);
    let tree_path = root
        .parent()
        .ok_or_else(|| cause(WorkdirManagementReason::CleanupOwnershipUnknown))?;
    let parent_path = tree_path
        .parent()
        .ok_or_else(|| cause(WorkdirManagementReason::CleanupOwnershipUnknown))?;
    let parent = fs::File::open(parent_path).map_err(|e| io("open_bind_root", e))?;
    let tree = open_directory(&parent, OsStr::new(id)).map_err(|e| io("open_bind_workdir", e))?;
    let (mut record, identity) = read_record(&tree).map_err(|e| io("read_workdir_record", e))?;
    validate_directory_owner(id, &record.working_directory)?;
    if record.root != root
        || root != tree_path.join(CHECKOUT_DIR)
        || tree_path.file_name() != Some(OsStr::new(id))
    {
        return Err(cause(WorkdirManagementReason::CleanupOwnershipUnknown));
    }
    match record.working_directory.status {
        WorkingDirectoryStatusKind::Active => Ok(()),
        WorkingDirectoryStatusKind::CleanupPending => {
            let checkout = open_directory(&tree, OsStr::new(CHECKOUT_DIR))
                .map_err(|e| checkout_error(id, "open_bind_checkout", e))?;
            open_git(&checkout, id)?;
            check_git(root, &record.working_directory.evidence.resolved_commit)?;
            record.working_directory.status = WorkingDirectoryStatusKind::Active;
            replace_record(&tree, &record, identity)
                .map(|_| ())
                .map_err(|e| io("resume_working_use", e))
        }
        _ => Err(cause(WorkdirManagementReason::NotActive)),
    }
}

pub(super) fn validate_recovery_binding(
    materializer: &RuntimeGitMaterializer,
    id: &str,
    binding: &WorkingDirectoryBinding,
) -> Result<(), WorkingDirectoryDiagnostic> {
    validate_binding(materializer, id, binding)?;
    #[cfg(target_os = "linux")]
    {
        use std::ffi::OsStr;
        let parent = fs::File::open(&materializer.runtime_root)
            .map_err(|e| os_failure(id, "open_bind_root", e))?;
        let tree = open_directory(&parent, OsStr::new(id))
            .map_err(|_| cause(WorkdirManagementReason::CleanupOwnershipUnknown))?;
        let checkout = open_directory(&tree, OsStr::new(CHECKOUT_DIR))
            .map_err(|e| checkout_error(id, "open_bind_checkout", e))?;
        open_git(&checkout, id)?;
        // Dirty is intentional: reattachment lets the owner preserve changes.
        check_git(
            binding.root(),
            &binding.working_directory.evidence.resolved_commit,
        )?;
    }
    #[cfg(not(target_os = "linux"))]
    git_stdout(binding.root(), ["rev-parse", "--verify", "HEAD^{tree}"])
        .map_err(|_| cause(WorkdirManagementReason::CleanupChangesUnknown))?;
    Ok(())
}
pub(super) fn validate_binding(
    materializer: &RuntimeGitMaterializer,
    id: &str,
    binding: &WorkingDirectoryBinding,
) -> Result<(), WorkingDirectoryDiagnostic> {
    validate_record(materializer, id, &binding.working_directory, &binding.root)
}

fn validate_record(
    materializer: &RuntimeGitMaterializer,
    id: &str,
    directory: &WorkingDirectory,
    root: &Path,
) -> Result<(), WorkingDirectoryDiagnostic> {
    validate_directory_owner(id, directory)?;
    if root != materializer.working_directory_root(id).join(CHECKOUT_DIR) {
        return Err(cause(WorkdirManagementReason::CleanupOwnershipUnknown));
    }
    Ok(())
}

fn validate_directory_owner(
    id: &str,
    directory: &WorkingDirectory,
) -> Result<(), WorkingDirectoryDiagnostic> {
    if directory.id != id
        || directory.materializer_kind != MaterializerKind::RuntimeGitClone
        || directory.evidence.materializer_kind != MaterializerKind::RuntimeGitClone
        || directory.repository_id != directory.evidence.repository_id
        || directory.cleanup_target.working_directory_id != id
        || directory.cleanup_target.repository_id != directory.repository_id
        || directory.cleanup_target.kind != "runtime_git_clone"
    {
        return Err(cause(WorkdirManagementReason::CleanupOwnershipUnknown));
    }
    Ok(())
}

// mountinfo escapes spaces, tabs, newlines and backslashes as octal. Parse bytes
// instead of lossy Unicode; malformed input is not permission to recurse.
#[cfg(target_os = "linux")]
fn check_mounts(root: &Path, raw: &[u8]) -> Result<(), WorkingDirectoryDiagnostic> {
    use std::os::unix::ffi::OsStringExt;
    let root = root
        .canonicalize()
        .map_err(|_| cause(WorkdirManagementReason::CleanupOwnershipUnknown))?;
    if raw.is_empty() {
        return Err(cause(WorkdirManagementReason::CleanupMountCheckUnavailable));
    }
    for line in raw.split(|b| *b == b'\n').filter(|line| !line.is_empty()) {
        let fields: Vec<_> = line.split(|b| *b == b' ').collect();
        if fields.len() < 10 || !fields.contains(&b"-".as_slice()) {
            return Err(cause(WorkdirManagementReason::CleanupMountCheckUnavailable));
        }
        let mut path = Vec::new();
        let mut i = 0;
        while i < fields[4].len() {
            if fields[4][i] == b'\\' {
                let digits = fields[4]
                    .get(i + 1..i + 4)
                    .ok_or_else(|| cause(WorkdirManagementReason::CleanupMountCheckUnavailable))?;
                if !digits.iter().all(|b| (b'0'..=b'7').contains(b)) {
                    return Err(cause(WorkdirManagementReason::CleanupMountCheckUnavailable));
                }
                let value = (digits[0] - b'0') as u16 * 64
                    + (digits[1] - b'0') as u16 * 8
                    + (digits[2] - b'0') as u16;
                path.push(
                    u8::try_from(value).map_err(|_| {
                        cause(WorkdirManagementReason::CleanupMountCheckUnavailable)
                    })?,
                );
                i += 4;
            } else {
                path.push(fields[4][i]);
                i += 1;
            }
        }
        let mount = PathBuf::from(std::ffi::OsString::from_vec(path));
        if !mount.is_absolute() {
            return Err(cause(WorkdirManagementReason::CleanupMountCheckUnavailable));
        }
        if mount.starts_with(&root) {
            return Err(cause(WorkdirManagementReason::CleanupMountPresent));
        }
    }
    Ok(())
}

#[cfg(target_os = "linux")]
mod linux {
    use super::*;
    use std::ffi::{CString, OsStr};
    use std::os::fd::{AsRawFd, FromRawFd};
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::{FileTypeExt, MetadataExt};

    #[repr(C)]
    struct OpenHow {
        flags: u64,
        mode: u64,
        resolve: u64,
    }

    fn open(parent: &fs::File, name: &OsStr, flags: i32) -> io::Result<fs::File> {
        let name = CString::new(name.as_bytes())
            .map_err(|_| io::Error::from_raw_os_error(libc::EINVAL))?;
        // NO_XDEV catches bind mounts too (st_dev comparisons do not).
        // NO_SYMLINKS + O_PATH|O_NOFOLLOW allows reading a final symlink
        // descriptor, but never following it to another directory.
        let how = OpenHow {
            // openat2 rejects O_NONBLOCK with O_PATH (unlike legacy open).
            // Other opens remain nonblocking so raced-in FIFOs cannot hang.
            flags: (flags
                | libc::O_CLOEXEC
                | libc::O_NOFOLLOW
                | if flags & libc::O_PATH == 0 {
                    libc::O_NONBLOCK
                } else {
                    0
                }) as u64,
            mode: if flags & libc::O_CREAT != 0 { 0o600 } else { 0 },
            resolve: 0x01 | 0x04 | 0x08,
        }; // NO_XDEV | NO_SYMLINKS | BENEATH
        // SAFETY: stable NUL-terminated name, valid descriptor and OpenHow ABI.
        let fd = unsafe {
            libc::syscall(
                libc::SYS_openat2,
                parent.as_raw_fd(),
                name.as_ptr(),
                &how,
                std::mem::size_of::<OpenHow>(),
            )
        };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: syscall returned a newly owned descriptor.
        Ok(unsafe { fs::File::from_raw_fd(fd as i32) })
    }

    pub(super) fn open_directory(parent: &fs::File, name: &OsStr) -> io::Result<fs::File> {
        open(parent, name, libc::O_RDONLY | libc::O_DIRECTORY)
    }

    pub(super) type Identity = (u64, u64);

    fn fd_path(dir: &fs::File) -> PathBuf {
        PathBuf::from(format!("/proc/self/fd/{}", dir.as_raw_fd()))
    }

    pub(super) fn contains_only(dir: &fs::File, allowed: &[&OsStr]) -> io::Result<bool> {
        for entry in fs::read_dir(fd_path(dir))? {
            if !allowed.contains(&entry?.file_name().as_os_str()) {
                return Ok(false);
            }
        }
        Ok(true)
    }

    fn identity(metadata: &fs::Metadata) -> Identity {
        (metadata.dev(), metadata.ino())
    }

    fn changed() -> io::Error {
        io::Error::from_raw_os_error(libc::EAGAIN)
    }

    pub(super) fn inspect(dir: &fs::File, name: &OsStr) -> io::Result<fs::Metadata> {
        open(dir, name, libc::O_PATH)?.metadata()
    }

    pub(super) fn check_parent_removal_access(parent: &fs::File) -> io::Result<()> {
        // SAFETY: the owned descriptor and fixed NUL-terminated name are valid.
        let result = unsafe {
            libc::faccessat(
                parent.as_raw_fd(),
                c".".as_ptr(),
                libc::W_OK | libc::X_OK,
                libc::AT_EACCESS,
            )
        };
        if result == 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    }

    pub(super) fn incomplete_standalone_git(git: &fs::File) -> io::Result<bool> {
        // Do not generalize any Git error (e.g. unreadable configuration or
        // object corruption) to permission. These are required entries of the
        // standalone clone Runtime created, not linked-worktree metadata.
        match inspect(git, OsStr::new("commondir")) {
            Ok(_) => return Ok(false),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        let mut missing = false;
        for (name, directory) in [("HEAD", false), ("objects", true), ("refs", true)] {
            match inspect(git, OsStr::new(name)) {
                Ok(m) if if directory { m.is_dir() } else { m.is_file() } => {}
                Ok(_) => return Ok(false),
                Err(e) if e.kind() == io::ErrorKind::NotFound => missing = true,
                Err(e) => return Err(e),
            }
        }
        Ok(missing)
    }

    pub(super) fn erase_git_head(git: &fs::File) -> io::Result<()> {
        let name = OsStr::new("HEAD");
        match inspect(git, name) {
            Ok(m) if m.is_file() => {
                add_owner_removal_permissions(git)?;
                let live = inspect(git, name)?;
                if identity(&m) != identity(&live) || !live.is_file() {
                    return Err(changed());
                }
                unlink(git, name, false)
            }
            Ok(_) => Err(changed()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e),
        }
    }

    pub(super) fn verify_directory(
        parent: &fs::File,
        name: &OsStr,
        dir: &fs::File,
    ) -> io::Result<()> {
        let live = inspect(parent, name)?;
        if !live.is_dir() || identity(&live) != identity(&dir.metadata()?) {
            return Err(changed());
        }
        Ok(())
    }

    pub(super) fn unlink_directory(
        parent: &fs::File,
        name: &OsStr,
        dir: &fs::File,
    ) -> io::Result<()> {
        verify_directory(parent, name, dir)?;
        unlink(parent, name, true)
    }

    fn add_owner_removal_permissions(dir: &fs::File) -> io::Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let metadata = dir.metadata()?;
        // SAFETY: geteuid takes no arguments and accesses no supplied memory.
        if metadata.uid() == unsafe { libc::geteuid() } {
            let current = metadata.mode() & 0o7777;
            let needed = current | libc::S_IWUSR | libc::S_IXUSR;
            if needed != current {
                // Only change the already-open, mount-checked directory; never
                // chmod a leaf, a link destination, or a foreign-owned directory.
                dir.set_permissions(fs::Permissions::from_mode(needed))?;
            }
        }
        Ok(())
    }

    pub(super) fn erase_children(
        dir: &fs::File,
        except: Option<&OsStr>,
        depth: usize,
    ) -> io::Result<()> {
        // Bound stack use, not tree size. Consume a directory stream one entry at a time.
        if depth > 256 {
            return Err(io::Error::from_raw_os_error(libc::EFBIG));
        }
        let mut writable = false;
        for entry in fs::read_dir(fd_path(dir))? {
            let name = entry?.file_name();
            if except == Some(name.as_os_str()) {
                continue;
            }
            if !writable {
                add_owner_removal_permissions(dir)?;
                writable = true;
            }
            let observed = inspect(dir, &name)?;
            let kind = observed.file_type();
            if kind.is_dir() {
                let child = open_directory(dir, &name)?;
                if identity(&observed) != identity(&child.metadata()?) {
                    return Err(changed());
                }
                erase_children(&child, None, depth + 1)?;
                unlink_directory(dir, &name, &child)?;
            } else if kind.is_file() || kind.is_symlink() || kind.is_fifo() || kind.is_socket() {
                // Unlink leaf names without following links or opening bodies or IPC endpoints.
                let live = inspect(dir, &name)?;
                if identity(&observed) != identity(&live)
                    || observed.ctime() != live.ctime()
                    || observed.ctime_nsec() != live.ctime_nsec()
                {
                    return Err(changed());
                }
                unlink(dir, &name, false)?;
            } else {
                return Err(io::Error::from_raw_os_error(libc::EBUSY));
            }
        }
        Ok(())
    }

    pub(super) fn read_record(
        dir: &fs::File,
    ) -> io::Result<(WorkingDirectoryMaterializationRecord, Identity)> {
        const LIMIT: u64 = 1024 * 1024;
        let name = OsStr::new(MATERIALIZATION_RECORD);
        let observed = inspect(dir, name)?;
        if !observed.is_file() || observed.len() > LIMIT {
            return Err(io::Error::from(io::ErrorKind::InvalidData));
        }
        let file = open(dir, name, libc::O_RDONLY)?;
        if identity(&file.metadata()?) != identity(&observed) {
            return Err(changed());
        }
        let mut raw = Vec::new();
        file.take(LIMIT + 1).read_to_end(&mut raw)?;
        if raw.len() as u64 > LIMIT {
            return Err(io::Error::from(io::ErrorKind::InvalidData));
        }
        let record = serde_json::from_slice(&raw)
            .map_err(|_| io::Error::from(io::ErrorKind::InvalidData))?;
        Ok((record, identity(&observed)))
    }

    fn verify_record(dir: &fs::File, expected: Identity) -> io::Result<()> {
        let live = inspect(dir, OsStr::new(MATERIALIZATION_RECORD))?;
        if !live.is_file() || identity(&live) != expected {
            return Err(changed());
        }
        Ok(())
    }

    pub(super) fn replace_record(
        dir: &fs::File,
        record: &WorkingDirectoryMaterializationRecord,
        expected: Identity,
    ) -> io::Result<Identity> {
        // Same atomic replacement pattern as ordinary materialization normalization.
        let path = fd_path(dir).join(MATERIALIZATION_RECORD);
        let temporary = path.with_extension(format!("migration-{}.tmp", uuid::Uuid::now_v7()));
        let mut file = open(
            dir,
            temporary.file_name().unwrap(),
            libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL,
        )?;
        let result = (|| {
            let raw = serde_json::to_vec_pretty(record)
                .map_err(|_| io::Error::from(io::ErrorKind::InvalidData))?;
            file.write_all(&raw)?;
            file.sync_all()?;
            verify_record(dir, expected)?;
            fs::rename(&temporary, &path)?;
            dir.sync_all()?;
            Ok(identity(&file.metadata()?))
        })();
        if result.is_err() {
            let _ = fs::remove_file(&temporary);
        }
        result
    }

    pub(super) fn restore_pending_record(
        parent: &fs::File,
        name: &OsStr,
        tree: &fs::File,
        record: &WorkingDirectoryMaterializationRecord,
    ) -> io::Result<()> {
        let raw = serde_json::to_vec_pretty(record)
            .map_err(|_| io::Error::from(io::ErrorKind::InvalidData))?;
        verify_directory(parent, name, tree)?;
        let mut file = open(
            tree,
            OsStr::new(MATERIALIZATION_RECORD),
            libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL,
        )?;
        file.write_all(&raw)?;
        file.sync_all()?;
        tree.sync_all()
    }

    pub(super) fn unlink_record(dir: &fs::File, expected: Identity) -> io::Result<()> {
        verify_record(dir, expected)?;
        unlink(dir, OsStr::new(MATERIALIZATION_RECORD), false)
    }

    pub(super) fn prepare_known_directory(dir: &fs::File) -> io::Result<()> {
        add_owner_removal_permissions(dir)
    }

    pub(super) fn discard_legacy_files(parent: &fs::File, id: &str) -> io::Result<()> {
        let directory = match open_directory(parent, OsStr::new(".cleanup-authority")) {
            Ok(directory) => directory,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error),
        };
        let metadata = directory.metadata()?;
        // SAFETY: geteuid takes no arguments and accesses no supplied memory.
        if metadata.uid() != unsafe { libc::geteuid() } || metadata.mode() & 0o022 != 0 {
            return Err(io::Error::from_raw_os_error(libc::EPERM));
        }
        let final_name = format!("{id}.json");
        let temp_prefix = format!(".{id}-");
        let mut failure = None;
        let mut discarded = false;
        for entry in fs::read_dir(fd_path(&directory))? {
            let name = entry?.file_name();
            let matches_target = name == final_name.as_str()
                || name.to_str().is_some_and(|name| {
                    name.strip_prefix(&temp_prefix)
                        .and_then(|rest| rest.strip_suffix(".tmp"))
                        .and_then(|raw| {
                            uuid::Uuid::parse_str(raw)
                                .ok()
                                .filter(|uuid| uuid.to_string() == raw)
                        })
                        .is_some_and(|uuid| uuid.get_version_num() == 7)
                });
            if !matches_target {
                continue;
            }
            let result = (|| {
                // O_PATH never reads record bodies. An unexpected directory is not a record.
                if inspect(&directory, &name)?.is_dir() {
                    return Err(io::Error::from_raw_os_error(libc::EISDIR));
                }
                unlink(&directory, &name, false)
            })();
            match result {
                Ok(()) => discarded = true,
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => failure = Some(error),
            }
        }
        if discarded {
            directory.sync_all()?;
        }
        failure.map_or(Ok(()), Err)
    }
    pub(super) fn unlink(dir: &fs::File, name: &OsStr, directory: bool) -> io::Result<()> {
        #[cfg(test)]
        fail_unlink::check(name)?;
        let name = CString::new(name.as_bytes())
            .map_err(|_| io::Error::from_raw_os_error(libc::EINVAL))?;
        // SAFETY: valid descriptor and NUL-terminated single entry name.
        let result = unsafe {
            libc::unlinkat(
                dir.as_raw_fd(),
                name.as_ptr(),
                if directory { libc::AT_REMOVEDIR } else { 0 },
            )
        };
        if result < 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    }

    // Read-only kernel proof: use existing mounts, never mount/unmount anything.
    // Linux /proc and openat2 are production prerequisites. Also exercise every
    // accessible same-device mount when present (e.g. a read-only store bind).
    #[test]
    fn kernel_no_xdev_rejects_existing_cross_device_and_same_device_mounts() {
        let root = fs::File::open("/").unwrap();
        let proc_error = open_directory(&root, OsStr::new("proc")).unwrap_err();
        assert_eq!(proc_error.raw_os_error(), Some(libc::EXDEV));
        let root_device = root.metadata().unwrap().dev();
        let mounts = fs::read_to_string("/proc/self/mountinfo").unwrap();
        let mut same_device = 0;
        for line in mounts.lines() {
            let mount = line.split(' ').nth(4).unwrap();
            if mount == "/" || mount.contains('\\') {
                continue;
            }
            let Ok(metadata) = fs::metadata(mount) else {
                continue;
            };
            if metadata.is_dir() && metadata.dev() == root_device {
                let error =
                    open_directory(&root, OsStr::new(mount.trim_start_matches('/'))).unwrap_err();
                assert_eq!(error.raw_os_error(), Some(libc::EXDEV), "{mount}: {error}");
                same_device += 1;
            }
        }
        eprintln!(
            "NO_XDEV kernel: /proc rejected; {same_device} existing same-device mounts rejected"
        );
    }
}

#[cfg(all(test, target_os = "linux"))]
mod fail_unlink {
    use super::*;
    use std::cell::Cell;
    use std::ffi::OsStr;

    #[derive(Clone, Copy)]
    pub(super) enum Fault {
        After(usize),
        Name(&'static str),
    }

    thread_local! {
        static FAULT: Cell<Option<Fault>> = const { Cell::new(None) };
    }

    pub(super) fn check(name: &OsStr) -> io::Result<()> {
        FAULT.with(|fault| match fault.get() {
            Some(Fault::After(0)) => Err(io::Error::from_raw_os_error(libc::EACCES)),
            Some(Fault::Name(stop)) if name == stop => {
                Err(io::Error::from_raw_os_error(libc::EACCES))
            }
            Some(Fault::After(remaining)) => {
                fault.set(Some(Fault::After(remaining - 1)));
                Ok(())
            }
            _ => Ok(()),
        })
    }

    pub(super) fn with_fault<T>(fault: Fault, action: impl FnOnce() -> T) -> T {
        struct Reset;
        impl Drop for Reset {
            fn drop(&mut self) {
                FAULT.with(|slot| slot.set(None));
            }
        }
        FAULT.with(|slot| assert!(slot.replace(Some(fault)).is_none()));
        let _reset = Reset;
        action()
    }
}

#[cfg(all(test, target_os = "linux"))]
pub(super) mod tests;
