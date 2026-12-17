//! `cargo test -p yoi --test prune`: exercise CLI routing, exit status and
//! output against temporary filesystem stores, never a running Host.

use std::path::Path;
use std::time::Duration;
#[cfg(unix)]
use std::time::SystemTime;

use session_store::{
    FsStore, Store, new_segment_id, new_session_id, retention::SessionRetentionPin,
};
#[cfg(unix)]
use session_store::{FsWorkerStore, WorkerMetadata, WorkerMetadataStore};
use tokio::process::Command;

async fn prune(root: &Path, args: &[&str], exit: i32) -> String {
    let output = tokio::time::timeout(
        Duration::from_secs(15),
        Command::new(env!("CARGO_BIN_EXE_yoi"))
            .kill_on_drop(true)
            .current_dir(root)
            .env_clear()
            .env("HOME", root)
            .env("YOI_HOME", root)
            .env("TOKIO_WORKER_THREADS", "1")
            .args(args)
            .output(),
    )
    .await
    .expect("prune timeout")
    .unwrap();
    assert_eq!(output.status.code(), Some(exit));
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(!stdout.contains(root.to_str().unwrap()));
    assert!(!stdout.contains("private-marker"));
    assert!(output.stderr.is_empty());
    stdout
}

#[tokio::test]
async fn pinned_session_stops_prune_without_losing_prior_deletion() {
    let tmp = tempfile::tempdir().unwrap();
    let store = FsStore::new(tmp.path().join("sessions")).unwrap();
    let segment = new_segment_id();
    for _ in 0..3 {
        store
            .create_segment(new_session_id(), segment, &[])
            .unwrap();
    }
    let [a, b, c] = store.list_sessions().unwrap().try_into().unwrap();
    store
        .pin_session(b, SessionRetentionPin(uuid::Uuid::new_v4()))
        .unwrap();
    let report = prune(
        tmp.path(),
        &["session", "prune", "--unreferenced", "--force"],
        1,
    )
    .await;
    assert_eq!(store.list_sessions().unwrap(), [b, c]);
    assert!(report.contains(&format!("deleted: {a} ")));
    assert!(report.contains(&format!("delete_failed: {b} ")));
    assert!(report.contains(&format!("not_started: {c} ")));
    assert!(report.contains("deleted=1"));
    assert!(report.contains("not_started=1"));
    assert!(report.contains("read-only"));
}

#[cfg(unix)]
fn workers(root: &Path, names: &[&str]) -> FsWorkerStore {
    let store = FsWorkerStore::new(root.join("workers")).unwrap();
    for name in names {
        store.write(&WorkerMetadata::new(*name, None)).unwrap();
        std::fs::File::open(root.join("workers").join(name).join("metadata.json"))
            .unwrap()
            .set_modified(SystemTime::UNIX_EPOCH)
            .unwrap();
    }
    store
}

#[cfg(unix)]
const FORCE: &[&str] = &["worker", "prune", "--older-than", "1s", "--force"];

#[cfg(unix)]
#[tokio::test]
async fn unreadable_worker_stops_prune_and_escapes_target() {
    let tmp = tempfile::tempdir().unwrap();
    let bad = "b\ndeleted: forged";
    let store = workers(tmp.path(), &["a", bad, "c"]);
    std::fs::write(
        tmp.path().join("workers").join(bad).join("metadata.json"),
        b"private-marker",
    )
    .unwrap();
    let report = prune(tmp.path(), FORCE, 1).await;
    assert_eq!(store.list_names().unwrap(), [bad, "c"]);
    assert!(report.contains("deleted: a "));
    assert!(report.contains(r"check_failed: b\ndeleted: forged "));
    assert!(report.contains("not_started: c "));
    assert!(report.contains("deleted=1"));
    assert!(report.contains("not_started=1"));
    assert!(report.contains("read-only"));
}

#[cfg(unix)]
#[tokio::test]
async fn worker_prune_dry_run_overrides_force_and_success_removes_only_metadata() {
    for dry_run in [true, false] {
        let tmp = tempfile::tempdir().unwrap();
        let store = workers(tmp.path(), &["a", "b"]);
        let sessions = FsStore::new(tmp.path().join("sessions")).unwrap();
        let id = new_session_id();
        sessions.create_segment(id, new_segment_id(), &[]).unwrap();
        let mut args = FORCE.to_vec();
        if dry_run {
            args.push("--dry-run");
        }
        let report = prune(tmp.path(), &args, 0).await;
        if dry_run {
            assert!(report.contains("deleted=0 would_delete=2"));
            assert_eq!(store.list_names().unwrap(), ["a", "b"]);
        } else {
            assert!(report.contains("deleted=2 would_delete=0"));
            assert!(store.list_names().unwrap().is_empty());
        }
        assert_eq!(sessions.list_sessions().unwrap(), [id]);
    }
}

#[cfg(unix)]
#[tokio::test]
async fn uncertain_liveness_refuses_only_that_worker() {
    let tmp = tempfile::tempdir().unwrap();
    let store = workers(tmp.path(), &["a", "b", "c"]);
    std::fs::create_dir(tmp.path().join("run")).unwrap();
    std::fs::write(tmp.path().join("run/b"), b"private-marker").unwrap();
    let report = prune(tmp.path(), FORCE, 1).await;
    assert_eq!(store.list_names().unwrap(), ["b"]);
    assert!(report.contains("refused: b (worker liveness is uncertain)"));
    assert!(report.contains("deleted: c "));
    assert!(report.contains("deleted=2"));
    assert!(report.contains("refused=1"));
    assert!(report.contains("read-only"));
}
