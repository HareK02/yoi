//! Real managed catalog scans contending with an independent native writer.
//! No Runtime/transport is replaced or claimed: binding lookup and JTI storage
//! exercise the production async DB executor and the catalog connection.
use std::time::{Duration, Instant};
use yoi_workspace_server::db_executor::DbExecutor;
use yoi_workspace_server::store::{ControlPlaneStore, SqliteWorkspaceStore};
use yoi_workspace_server::{Error, Result};

fn scan_round(store: &SqliteWorkspaceStore) -> Vec<Result<usize>> {
    vec![
        store
            .list_pending_job_notifications("w", 100)
            .map(|v| v.len()),
        store.lifecycle_scan_targets("w", 100).map(|v| v.len()),
        store.pending_worker_lifecycle("w", 100).map(|v| v.len()),
        store
            .list_pending_ticket_worker_notifications("w", 100)
            .map(|v| v.len()),
    ]
}

fn is_busy(result: &Result<usize>) -> bool {
    matches!(result, Err(Error::Sqlite(error)) if error.sqlite_error_code() == Some(rusqlite::ErrorCode::DatabaseBusy))
}

// Explicit finite contention measurement, not a wall-clock CI gate. Run the same
// measurement on both product versions; the external writer stays reserved until
// all four scan attempts finish. Offered binding lookups have fixed 2ms spacing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "finite before/after contention measurement; prints latency distribution"]
async fn notification_scan_contention_measurement() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("server.db");
    let store = SqliteWorkspaceStore::open(&path)
        .unwrap()
        .with_db_executor(DbExecutor::new(Default::default()).unwrap());
    let writer = rusqlite::Connection::open(&path).unwrap();
    writer.execute_batch("BEGIN IMMEDIATE").unwrap();
    let scanner = store.clone();
    let (started, entered) = tokio::sync::oneshot::channel();
    let scan = std::thread::spawn(move || {
        started.send(()).unwrap();
        let start = Instant::now();
        let results = scan_round(&scanner);
        (start.elapsed(), results)
    });
    entered.await.unwrap();
    let mut reads = Vec::new();
    let start = Instant::now();
    for _ in 0..64 {
        let store = store.clone();
        reads.push(tokio::spawn(async move {
            let start = Instant::now();
            let result =
                ControlPlaneStore::get_workspace_runtime_binding(&store, "w", "runtime").await;
            (start.elapsed(), result)
        }));
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    let (scan_elapsed, results) = tokio::task::spawn_blocking(move || scan.join().unwrap())
        .await
        .unwrap();
    assert_eq!(results.iter().filter(|r| is_busy(r)).count(), 4);
    writer.execute_batch("ROLLBACK").unwrap();
    let mut latency = Vec::new();
    let mut rejected = 0;
    for read in reads {
        let (elapsed, result) = read.await.unwrap();
        match result {
            Ok(None) => latency.push(elapsed.as_secs_f64() * 1000.0),
            Err(Error::DbCapacityExceeded) => rejected += 1,
            other => panic!("unexpected lookup outcome: {other:?}"),
        }
    }
    latency.sort_by(f64::total_cmp);
    let percentile = |p: usize| latency[(latency.len() - 1) * p / 100];
    println!(
        "scan_contention scans=4 scan_ms={:.3} offered=64 ok={} rejected={} ok_p50_ms={:.3} ok_p95_ms={:.3} ok_max_ms={:.3} wall_ms={:.3}",
        scan_elapsed.as_secs_f64() * 1000.0,
        latency.len(),
        rejected,
        percentile(50),
        percentile(95),
        latency.last().unwrap(),
        start.elapsed().as_secs_f64() * 1000.0
    );
    assert!(
        ControlPlaneStore::consume_worker_mutation_source_jti(
            &store, "w", "runtime", "jti", 100, 1, "now"
        )
        .await
        .unwrap()
    );
    assert!(
        !ControlPlaneStore::consume_worker_mutation_source_jti(
            &store, "w", "runtime", "jti", 100, 1, "now"
        )
        .await
        .unwrap()
    );
    store.db_executor().drain().await.unwrap();
}
