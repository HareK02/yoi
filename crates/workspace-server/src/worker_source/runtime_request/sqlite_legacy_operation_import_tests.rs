use super::*;
use worker_runtime::identity::RuntimeWorkerRef;

#[tokio::test]
#[ignore = "requires the pinned PostgreSQL 17 distribution; run via nix shell .#postgresql-test"]
async fn legacy_restore_preserves_tuples_and_fences_without_a_runtime_owner() {
    let (_dir, archive) = archive(
        "INSERT INTO worker_restore_intents VALUES
         ('workspace','external','retired-worker','internal','awaiting','pinned',0),
         ('workspace','external','retired-worker','internal','historical','original',1),
         ('workspace','external','another-worker','other','historical','original',1);",
    );
    let mut fixture = pg_fixture::PgFixture::start().await;
    let config = fixture.config();
    PostgresCatalog::import_synthetic_sqlite_workspace(&archive, endpoint(&config))
        .await
        .unwrap();
    PostgresCatalog::verify_synthetic_sqlite_workspace(&archive, endpoint(&config))
        .await
        .unwrap();
    fixture.restart().await;
    let catalog = PostgresCatalog::open(endpoint(&config), OpenCatalog::Existing)
        .await
        .unwrap();
    for (workspace, runtime, worker, request_id, token, expected) in [
        (
            "workspace",
            "external",
            "retired-worker",
            "awaiting",
            "pinned",
            Some(true),
        ),
        (
            "workspace",
            "external",
            "retired-worker",
            "awaiting",
            "changed",
            None,
        ),
        (
            "workspace",
            "external",
            "retired-worker",
            "new-request",
            "changed",
            Some(true),
        ),
        (
            "workspace",
            "external",
            "another-worker",
            "historical",
            "original",
            Some(true),
        ),
        (
            "workspace",
            "external",
            "another-worker",
            "new-request",
            "changed",
            Some(false),
        ),
        (
            "also-rehearsal",
            "external",
            "retired-worker",
            "awaiting",
            "pinned",
            Some(false),
        ),
        (
            "workspace",
            "other-runtime",
            "retired-worker",
            "awaiting",
            "pinned",
            Some(false),
        ),
    ] {
        let worker = RuntimeWorkerRef::new(runtime, worker);
        let result = catalog
            .account_restore_requires_legacy_reconciliation(
                workspace,
                &worker,
                &server_api::WorkerRestoreRequest {
                    request_id: request_id.into(),
                    expected_observation_token: token.into(),
                },
            )
            .await;
        match expected {
            Some(fenced) => assert_eq!(result.unwrap(), fenced, "{worker:?}/{request_id}"),
            None => assert!(matches!(result, Err(Error::RestoreObservationConflict))),
        }
    }
    drop(catalog);
    fixture.stop();
}
