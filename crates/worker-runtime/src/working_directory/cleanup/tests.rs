use super::super::tests::{create_clean_repo, request};
use super::*;
use fail_unlink::{Fault, with_fault};
use std::os::unix::fs::{PermissionsExt, symlink};
use std::process::Command;

fn fixture() -> (
    tempfile::TempDir,
    RuntimeGitMaterializer,
    WorkingDirectoryBinding,
) {
    let repo = create_clean_repo();
    let runtime = tempfile::tempdir().unwrap();
    let materializer = RuntimeGitMaterializer::new(runtime.path());
    let binding = materializer.create(&request(repo.path())).unwrap();
    (runtime, materializer, binding)
}

fn interrupted(materializer: &RuntimeGitMaterializer, id: &str, fault: Fault) {
    let result = with_fault(fault, || materializer.cleanup_working_directory(id));
    assert_eq!(
        result.unwrap_err().code,
        "working_directory_cleanup_permission_denied"
    );
}

pub(crate) fn fail_once(materializer: &RuntimeGitMaterializer, id: &str) {
    interrupted(materializer, id, Fault::After(0));
}

fn git_status(root: &Path) -> Vec<u8> {
    let result = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["status", "--porcelain"])
        .output()
        .unwrap();
    assert!(result.status.success(), "{:?}", result);
    result.stdout
}

fn set_mode(path: &Path, mode: u32) {
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
}

fn mode(path: &Path) -> u32 {
    fs::metadata(path).unwrap().permissions().mode() & 0o7777
}

fn readonly_output(root: &Path, mode: u32, count: usize) {
    let target = root.join("target");
    fs::create_dir(&target).unwrap();
    for index in 0..count {
        let directory = target.join(index.to_string());
        fs::create_dir(&directory).unwrap();
        fs::write(directory.join("not-opened"), b"generated").unwrap();
        set_mode(&directory, mode);
        assert_eq!(super::tests::mode(&directory), mode);
    }
    // The first fixture genuinely requires permission repair from an ordinary UID.
    // Root can unlink regardless of these bits, so only assert the kernel denial
    // when tests run unprivileged; success and mode/target invariants still apply.
    if unsafe { libc::geteuid() } != 0 {
        assert_eq!(
            fs::remove_file(target.join("0/not-opened"))
                .unwrap_err()
                .kind(),
            io::ErrorKind::PermissionDenied
        );
    }
    set_mode(&target, mode);
}

fn outside_link(root: &Path) -> tempfile::TempDir {
    let outside = tempfile::tempdir().unwrap();
    let external = outside.path().join("external");
    fs::create_dir(&external).unwrap();
    fs::write(external.join("keep"), "outside").unwrap();
    set_mode(&external, 0o500);
    symlink(external, root.join("target/external-link")).unwrap();
    outside
}

fn assert_outside_unchanged(outside: &tempfile::TempDir) {
    let external = outside.path().join("external");
    assert_eq!(mode(&external), 0o500);
    assert_eq!(fs::read(external.join("keep")).unwrap(), b"outside");
    set_mode(&external, 0o700); // Only fixture teardown.
}

#[test]
fn ordinary_removal_repairs_owned_readonly_generated_directories_at_scale() {
    let (runtime, materializer, binding) = fixture();
    let id = &binding.working_directory.id;
    fs::write(binding.root.join(".git/info/exclude"), "/target/\n").unwrap();
    readonly_output(&binding.root, 0o555, 2_876);
    set_mode(&binding.root.join("target"), 0o755);
    let external = outside_link(&binding.root);
    set_mode(&binding.root.join("target"), 0o555);
    assert!(git_status(&binding.root).is_empty());
    assert_eq!(
        materializer
            .cleanup_working_directory(id)
            .unwrap()
            .summary
            .status,
        WorkingDirectoryStatusKind::NotFound
    );
    assert!(!binding.working_directory_root.exists());
    assert!(!runtime.path().join(".cleanup-authority").exists());
    assert_outside_unchanged(&external);
}

#[test]
fn old_gitless_partial_requires_new_explicit_discard_and_repairs_both_modes() {
    for (permissions, count, has_old_record) in [(0o555, 2_876, true), (0o500, 2, false)] {
        let (runtime, materializer, binding) = fixture();
        let id = &binding.working_directory.id;
        fail_once(&materializer, id);
        fs::remove_dir_all(binding.root.join(".git")).unwrap();
        fs::remove_file(binding.root.join("README.md")).unwrap();
        readonly_output(&binding.root, permissions, count);
        set_mode(&binding.root.join("target"), 0o700);
        let external = outside_link(&binding.root);
        set_mode(&binding.root.join("target"), permissions);
        let legacy = runtime.path().join(".cleanup-authority");
        let old = legacy.join(format!("{id}.json"));
        if has_old_record {
            fs::create_dir(&legacy).unwrap();
            fs::write(&old, b"not a record").unwrap();
        }
        drop(materializer);
        let materializer = RuntimeGitMaterializer::new(runtime.path());
        let status = materializer.working_directory_status(id).unwrap();
        assert_eq!(
            status.summary.status,
            WorkingDirectoryStatusKind::CleanupPending
        );
        assert_eq!(status.summary.cleanliness.as_deref(), Some("unknown"));
        assert_eq!(
            materializer.cleanup_working_directory(id).unwrap_err().code,
            "working_directory_cleanup_changes_unknown"
        );
        assert!(binding.root.join("target/0/not-opened").exists());
        assert_eq!(mode(&binding.root.join("target/0")), permissions);
        assert!(!old.exists());
        assert_eq!(
            materializer
                .discard_partial_working_directory(id)
                .unwrap()
                .summary
                .status,
            WorkingDirectoryStatusKind::NotFound
        );
        assert!(!binding.working_directory_root.exists());
        assert_outside_unchanged(&external);
    }
}

#[test]
fn tracked_deletion_is_dirty_on_retry_even_after_explicit_confirmation() {
    let (runtime, materializer, binding) = fixture();
    let id = &binding.working_directory.id;
    // Payload is one tracked file. The next attempted unlink is inside .git, so
    // its denial leaves a real clean-to-dirty transition and intact Git metadata.
    interrupted(&materializer, id, Fault::After(1));
    assert_eq!(git_status(&binding.root), b" D README.md\n");
    assert!(binding.root.join(".git/HEAD").is_file());
    assert!(!runtime.path().join(".cleanup-authority").exists());
    drop(materializer);
    let restarted = RuntimeGitMaterializer::new(runtime.path());
    for result in [
        restarted.cleanup_working_directory(id),
        restarted.discard_partial_working_directory(id),
    ] {
        assert_eq!(
            result.unwrap_err().code,
            "working_directory_cleanup_changes_present"
        );
    }
    assert!(binding.root.join(".git/HEAD").is_file());
    let status = Command::new("git")
        .arg("-C")
        .arg(&binding.root)
        .args(["restore", "README.md"])
        .status()
        .unwrap();
    assert!(status.success());
    restarted.cleanup_working_directory(id).unwrap();
    assert!(!binding.working_directory_root.exists());
}

#[test]
fn failure_after_git_removal_can_retry_empty_checkout_but_not_new_content() {
    let (runtime, materializer, binding) = fixture();
    let id = &binding.working_directory.id;
    interrupted(&materializer, id, Fault::Name(CHECKOUT_DIR));
    assert_eq!(fs::read_dir(&binding.root).unwrap().count(), 0);
    let late = binding.root.join("new-work");
    fs::write(&late, "preserve").unwrap();
    drop(materializer);
    let restarted = RuntimeGitMaterializer::new(runtime.path());
    assert_eq!(
        restarted.cleanup_working_directory(id).unwrap_err().code,
        "working_directory_cleanup_changes_unknown"
    );
    assert_eq!(fs::read(&late).unwrap(), b"preserve");
    fs::remove_file(late).unwrap();
    restarted.cleanup_working_directory(id).unwrap();
    assert!(!binding.working_directory_root.exists());
}

#[test]
fn ordinary_retry_does_not_discard_new_untracked_or_ignored_work() {
    let (runtime, materializer, binding) = fixture();
    let id = &binding.working_directory.id;
    fs::write(binding.root.join(".git/info/exclude"), "result\n").unwrap();
    fail_once(&materializer, id);
    fs::write(binding.root.join("new-file"), "untracked").unwrap();
    fs::write(binding.root.join("result"), "ignored").unwrap();
    drop(materializer);
    let restarted = RuntimeGitMaterializer::new(runtime.path());
    assert_eq!(
        restarted
            .discard_partial_working_directory(id)
            .unwrap_err()
            .code,
        "working_directory_cleanup_changes_present"
    );
    fs::remove_file(binding.root.join("new-file")).unwrap();
    assert_eq!(
        restarted.cleanup_working_directory(id).unwrap_err().code,
        "working_directory_cleanup_changes_unknown"
    );
    assert_eq!(fs::read(binding.root.join("result")).unwrap(), b"ignored");
    restarted.discard_partial_working_directory(id).unwrap();
    assert!(!binding.working_directory_root.exists());
}

#[test]
fn legacy_cleanup_unlinks_only_this_ids_old_files_without_reading_bodies() {
    use std::os::fd::{AsRawFd, FromRawFd};
    use std::os::unix::ffi::OsStrExt;
    let (runtime, materializer, binding) = fixture();
    let id = &binding.working_directory.id;
    let legacy = runtime.path().join(".cleanup-authority");
    fs::create_dir(&legacy).unwrap();
    let old = legacy.join(format!("{id}.json"));
    // Sparse and deliberately malformed, larger than the removed 128 MiB limit.
    fs::File::create(&old)
        .unwrap()
        .set_len(129 * 1024 * 1024)
        .unwrap();
    let tmp = legacy.join(format!(".{id}-{}.tmp", uuid::Uuid::now_v7()));
    let other = legacy.join(format!(".{id}-other-{}.tmp", uuid::Uuid::now_v7()));
    fs::write(&tmp, "malformed").unwrap();
    fs::write(&other, "other Workdir").unwrap();
    fs::write(legacy.join("other.json"), "other Workdir").unwrap();
    // SAFETY: obtain a new nonblocking owned inotify descriptor for the fixture.
    let fd = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
    assert!(fd >= 0);
    let mut events = unsafe { fs::File::from_raw_fd(fd) };
    for file in [&old, &tmp] {
        let file = std::ffi::CString::new(file.as_os_str().as_bytes()).unwrap();
        // SAFETY: valid descriptor and NUL-terminated path.
        assert!(
            unsafe {
                libc::inotify_add_watch(
                    events.as_raw_fd(),
                    file.as_ptr(),
                    libc::IN_OPEN | libc::IN_ACCESS,
                )
            } >= 0
        );
    }
    materializer.cleanup_working_directory(id).unwrap();
    let mut raw = [0u8; 1024];
    // Unlink removes the watches (IN_IGNORED, with no filename). No open/read event.
    let count = events.read(&mut raw).unwrap();
    assert_eq!(count, 32);
    for event in raw[..count].chunks_exact(16) {
        assert_eq!(
            u32::from_ne_bytes(event[4..8].try_into().unwrap()),
            libc::IN_IGNORED
        );
    }
    assert!(!old.exists() && !tmp.exists());
    assert_eq!(fs::read(other).unwrap(), b"other Workdir");
    assert!(legacy.join("other.json").exists());
}

#[test]
fn unsafe_legacy_location_does_not_veto_removal_or_touch_external_files() {
    let (runtime, materializer, binding) = fixture();
    let id = &binding.working_directory.id;
    let outside = tempfile::tempdir().unwrap();
    let old = outside.path().join(format!("{id}.json"));
    fs::write(&old, "outside").unwrap();
    symlink(outside.path(), runtime.path().join(".cleanup-authority")).unwrap();
    materializer.cleanup_working_directory(id).unwrap();
    assert_eq!(fs::read(old).unwrap(), b"outside");
}

#[test]
fn explicit_partial_discard_still_requires_current_ownership_and_no_live_use() {
    let (_runtime, materializer, binding) = fixture();
    let id = &binding.working_directory.id;
    let resources = binding.session_resources().unwrap();
    assert_eq!(
        materializer
            .discard_partial_working_directory(id)
            .unwrap_err()
            .code,
        "working_directory_cleanup_resource_busy"
    );
    drop(resources);
    fail_once(&materializer, id);
    fs::remove_file(binding.working_directory_root.join(MATERIALIZATION_RECORD)).unwrap();
    assert_eq!(
        materializer
            .discard_partial_working_directory(id)
            .unwrap_err()
            .code,
        "working_directory_cleanup_ownership_unknown"
    );
    assert!(binding.root.join("README.md").exists());
}

#[test]
fn missing_mount_inspection_stops_ordinary_and_explicit_paths() {
    let (_runtime, materializer, binding) = fixture();
    for discard in [false, true] {
        let error = remove_with_mount_info(
            &materializer,
            &binding.working_directory.id,
            discard,
            || Ok(b"invalid".to_vec()),
        )
        .unwrap_err();
        assert_eq!(
            error.code,
            "working_directory_cleanup_mount_check_unavailable"
        );
        assert!(binding.root.join("README.md").exists());
    }
}
#[test]
fn mountinfo_decodes_escaped_paths_and_uses_component_boundaries() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("work dir");
    fs::create_dir(&root).unwrap();
    let escaped = root.to_string_lossy().replace(' ', "\\040");
    let raw = format!("1 0 8:1 / {escaped}/mount rw - ext4 /dev/root rw\n");
    assert_eq!(
        check_mounts(&root, raw.as_bytes()).unwrap_err().code,
        "working_directory_cleanup_mount_present"
    );
    let sibling = format!("1 0 8:1 / {escaped}-other/mount rw - ext4 /dev/root rw\n");
    check_mounts(&root, sibling.as_bytes()).unwrap();
}

#[test]
fn symlinks_are_unlinked_without_traversing_external_content() {
    let (_runtime, materializer, binding) = fixture();
    let external = tempfile::tempdir().unwrap();
    fs::write(external.path().join("keep.txt"), b"keep").unwrap();
    fs::write(binding.root.join(".git/info/exclude"), "link\n").unwrap();
    std::os::unix::fs::symlink(external.path(), binding.root.join("link")).unwrap();
    materializer
        .cleanup_working_directory(&binding.working_directory.id)
        .unwrap();
    assert_eq!(fs::read(external.path().join("keep.txt")).unwrap(), b"keep");
}

#[test]
fn record_identity_mismatch_and_symlink_roots_never_grant_removal_authority() {
    let (runtime, materializer, mut binding) = fixture();
    binding
        .working_directory
        .cleanup_target
        .working_directory_id = "other".to_string();
    materializer.write_record(&binding).unwrap();
    let error = materializer
        .cleanup_working_directory(&binding.working_directory.id)
        .unwrap_err();
    assert_eq!(error.code, "working_directory_cleanup_ownership_unknown");
    fs::rename(
        &binding.working_directory_root,
        runtime.path().join("original"),
    )
    .unwrap();
    std::os::unix::fs::symlink(
        runtime.path().join("original"),
        &binding.working_directory_root,
    )
    .unwrap();
    assert!(
        materializer
            .cleanup_working_directory(&binding.working_directory.id)
            .is_err()
    );
    assert!(runtime.path().join("original/checkout/README.md").exists());
}

#[test]
fn permission_repair_without_content_changes_allows_normal_retry() {
    use std::os::unix::fs::PermissionsExt;
    let (_runtime, materializer, binding) = fixture();
    fail_once(&materializer, &binding.working_directory.id);
    fs::set_permissions(
        binding.root.join("README.md"),
        fs::Permissions::from_mode(0o600),
    )
    .unwrap();
    materializer
        .cleanup_working_directory(&binding.working_directory.id)
        .unwrap();
    assert!(!binding.working_directory_root.exists());
}

#[test]
fn cleanup_os_error_is_logged_privately_with_workdir_and_action_correlation() {
    #[derive(Clone)]
    struct Capture(Arc<Mutex<Vec<u8>>>);
    impl io::Write for Capture {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    let output = Arc::new(Mutex::new(Vec::new()));
    let writer = Capture(output.clone());
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .without_time()
        .with_writer(move || writer.clone())
        .finish();
    let public = tracing::subscriber::with_default(subscriber, || {
        // Other parallel cleanup tests can register this callsite while no
        // subscriber is installed on their thread. Refresh its interest for
        // this thread-local capture; never install a process-global logger.
        tracing::callsite::rebuild_interest_cache();
        os_failure(
            "workdir-correlated",
            "unlink_checkout",
            io::Error::from_raw_os_error(libc::EACCES),
        )
    });
    let log = String::from_utf8(output.lock().unwrap().clone()).unwrap();
    assert!(
        log.contains("workdir-correlated") && log.contains("unlink_checkout"),
        "{log}"
    );
    assert!(log.contains("raw_os_error=Some(13)"), "{log}");
    assert!(!public.message.contains("os error"));
}

#[test]
fn authoritative_absence_is_distinct_from_os_failure_and_unknown_changes() {
    let runtime = tempfile::tempdir().unwrap();
    let materializer = RuntimeGitMaterializer::new(runtime.path());
    assert_eq!(
        materializer
            .cleanup_working_directory("absent")
            .unwrap_err()
            .code,
        "working_directory_not_found"
    );
    for (errno, code) in [
        (libc::EACCES, "permission_denied"),
        (libc::EBUSY, "resource_busy"),
        (libc::ENOSPC, "storage_unavailable"),
        (libc::EXDEV, "mount_present"),
        (libc::ENOSYS, "mount_check_unavailable"),
    ] {
        let error = os_failure(
            "workdir-test",
            "unlink",
            io::Error::from_raw_os_error(errno),
        );
        assert_eq!(error.code, format!("working_directory_cleanup_{code}"));
        assert!(error.message.len() < 512);
        assert!(!error.message.contains("/"));
    }
}

#[test]
fn actual_work_use_clears_pending_before_effects_but_observation_does_not() {
    let (runtime, materializer, binding) = fixture();
    let id = &binding.working_directory.id;
    // This operation factory predates the failed delete, so it must not trust
    // the old Active snapshot when it next acquires a use lease.
    let passive = binding.operation_resources();
    fail_once(&materializer, id);
    assert_eq!(
        materializer.list_working_directories().unwrap()[0]
            .summary
            .status,
        WorkingDirectoryStatusKind::CleanupPending
    );
    materializer
        .preflight_bind_working_directory(id, None)
        .unwrap();
    let observation = materializer
        .bind_working_directory_for_observation(id)
        .unwrap();
    drop(observation);
    assert_eq!(
        materializer
            .working_directory_status(id)
            .unwrap()
            .summary
            .status,
        WorkingDirectoryStatusKind::CleanupPending
    );
    let lease = passive.acquire().unwrap();
    assert_eq!(
        materializer
            .working_directory_status(id)
            .unwrap()
            .summary
            .status,
        WorkingDirectoryStatusKind::Active
    );
    fs::write(binding.root.join("new-work"), "new work after reattachment").unwrap();
    drop(lease);
    fs::remove_dir_all(binding.root.join(".git")).unwrap();
    drop(materializer);
    let restarted = RuntimeGitMaterializer::new(runtime.path());
    assert_eq!(
        restarted
            .discard_partial_working_directory(id)
            .unwrap_err()
            .code,
        "working_directory_cleanup_changes_unknown"
    );
    assert_eq!(
        fs::read(binding.root.join("new-work")).unwrap(),
        b"new work after reattachment"
    );
}

#[test]
fn owned_ipc_entries_are_unlinked_without_opening_fifo_or_connecting_socket() {
    use std::os::fd::AsRawFd;
    use std::os::unix::ffi::OsStrExt;
    let (_runtime, materializer, binding) = fixture();
    let id = &binding.working_directory.id;
    fs::write(binding.root.join(".git/info/exclude"), "target/\n").unwrap();
    let target = binding.root.join("target");
    fs::create_dir(&target).unwrap();
    let fifo = std::ffi::CString::new(target.join("ready.fifo").as_os_str().as_bytes()).unwrap();
    // SAFETY: only the NUL-terminated fixture path is passed to mkfifo.
    assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
    // sockaddr_un has a fixed length, even when the isolated checkout path is long.
    let dir = fs::File::open(&target).unwrap();
    let listener = std::os::unix::net::UnixListener::bind(format!(
        "/proc/self/fd/{}/service.sock",
        dir.as_raw_fd()
    ))
    .unwrap();
    listener.set_nonblocking(true).unwrap();
    materializer.cleanup_working_directory(id).unwrap();
    assert_eq!(
        listener.accept().unwrap_err().kind(),
        io::ErrorKind::WouldBlock
    );
    assert!(!target.exists());
}

#[test]
fn partial_git_teardown_needs_explicit_discard_if_head_was_removed() {
    let (runtime, materializer, binding) = fixture();
    let id = &binding.working_directory.id;
    interrupted(&materializer, id, Fault::After(1));
    fs::remove_file(binding.root.join(".git/HEAD")).unwrap();
    drop(materializer);
    let restarted = RuntimeGitMaterializer::new(runtime.path());
    assert_eq!(
        restarted.cleanup_working_directory(id).unwrap_err().code,
        "working_directory_cleanup_changes_unknown"
    );
    assert!(binding.root.join(".git/objects").is_dir());
    restarted.discard_partial_working_directory(id).unwrap();
    assert!(!binding.working_directory_root.exists());
}

#[test]
fn fresh_git_teardown_removes_head_before_other_unlinks_and_can_retry() {
    let (runtime, materializer, binding) = fixture();
    let id = &binding.working_directory.id;
    fs::write(binding.root.join(".git/teardown-stop"), "fixture").unwrap();
    interrupted(&materializer, id, Fault::Name("teardown-stop"));
    assert!(!binding.root.join("README.md").exists());
    assert!(!binding.root.join(".git/HEAD").exists());
    assert!(binding.root.join(".git/teardown-stop").is_file());
    drop(materializer);
    let restarted = RuntimeGitMaterializer::new(runtime.path());
    assert_eq!(
        restarted.cleanup_working_directory(id).unwrap_err().code,
        "working_directory_cleanup_changes_unknown"
    );
    restarted.discard_partial_working_directory(id).unwrap();
    assert!(!binding.working_directory_root.exists());
}

#[test]
fn older_git_teardown_with_head_but_missing_objects_or_refs_can_explicitly_retry() {
    for missing in ["objects", "refs"] {
        let (runtime, materializer, binding) = fixture();
        let id = &binding.working_directory.id;
        fail_once(&materializer, id);
        fs::remove_file(binding.root.join("README.md")).unwrap();
        fs::remove_dir_all(binding.root.join(".git").join(missing)).unwrap();
        assert!(binding.root.join(".git/HEAD").is_file());
        drop(materializer);
        let restarted = RuntimeGitMaterializer::new(runtime.path());
        assert_eq!(
            restarted.cleanup_working_directory(id).unwrap_err().code,
            "working_directory_cleanup_changes_unknown"
        );
        assert!(binding.root.join(".git/HEAD").is_file());
        restarted.discard_partial_working_directory(id).unwrap();
        assert!(!binding.working_directory_root.exists());
    }
}

#[test]
fn rmdir_refusal_restores_only_the_existing_workdir_management_record_for_retry() {
    const ID: &str = "fixture-final-rmdir";
    let repo = create_clean_repo();
    let runtime = tempfile::tempdir().unwrap();
    let materializer = RuntimeGitMaterializer::new(runtime.path());
    let mut request = request(repo.path());
    request.backend_workdir_id = Some(ID.into());
    let binding = materializer.create(&request).unwrap();
    let materialization = binding.working_directory_root.join(MATERIALIZATION_RECORD);
    interrupted(&materializer, ID, Fault::Name(ID));
    assert!(materialization.is_file());
    assert_eq!(
        fs::read_dir(&binding.working_directory_root)
            .unwrap()
            .count(),
        1
    );
    assert!(!runtime.path().join(".cleanup-authority").exists());
    drop(materializer);
    let restarted = RuntimeGitMaterializer::new(runtime.path());
    assert_eq!(
        restarted
            .working_directory_status(ID)
            .unwrap()
            .summary
            .status,
        WorkingDirectoryStatusKind::CleanupPending
    );
    restarted.cleanup_working_directory(ID).unwrap();
    assert!(!binding.working_directory_root.exists());
    // Never infer a now-missing identity from any directory with the same name.
    fs::create_dir(&binding.working_directory_root).unwrap();
    assert_eq!(
        restarted
            .discard_partial_working_directory(ID)
            .unwrap_err()
            .code,
        "working_directory_cleanup_ownership_unknown"
    );
    assert!(binding.working_directory_root.is_dir());
}

#[test]
fn readonly_shared_parent_is_not_modified_or_stripped_of_workdir_evidence() {
    let (runtime, materializer, binding) = fixture();
    let id = &binding.working_directory.id;
    let materialization = binding.working_directory_root.join(MATERIALIZATION_RECORD);
    let original = fs::read(&materialization).unwrap();
    if unsafe { libc::geteuid() } != 0 {
        set_mode(runtime.path(), 0o555);
        let result = materializer.cleanup_working_directory(id);
        assert_eq!(mode(runtime.path()), 0o555);
        set_mode(runtime.path(), 0o755);
        assert_eq!(
            result.unwrap_err().code,
            "working_directory_cleanup_permission_denied"
        );
        assert!(binding.root.join("README.md").exists());
        assert_eq!(fs::read(materialization).unwrap(), original);
    }
    drop(materializer);
    RuntimeGitMaterializer::new(runtime.path())
        .cleanup_working_directory(id)
        .unwrap();
    assert!(!binding.working_directory_root.exists());
}
