use super::{compare, copy, fixture, read_snapshot};
use rusqlite::OptionalExtension;
use std::path::Path;
use yoi_workspace_server::{
    ControlPlaneStore, SqliteWorkspaceStore,
    store::{
        WorkspaceRuntimeAuthenticationMode, WorkspaceRuntimeBinding,
        WorkspaceRuntimeBindingMutation,
    },
};

const COPIED_EXPIRY: u64 = 200;

fn receipt(path: &Path, jti: &str) -> Option<(u64, String)> {
    read_snapshot(path)
        .unwrap()
        .query_row(
            "SELECT expires_at,consumed_at FROM worker_mutation_source_proof_jtis
             WHERE workspace_id='ws' AND runtime_id='runtime' AND jti=?1",
            [jti],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .unwrap()
}

#[tokio::test]
async fn sqlite_jti_survives_copy_and_cleanup_at_equality_or_earlier() {
    let (dir, db, writer) = fixture();
    drop(writer);
    let store = SqliteWorkspaceStore::open(&db).unwrap();
    assert!(
        store
            .consume_worker_mutation_source_jti("ws", "runtime", "prior", COPIED_EXPIRY, 100, "t1")
            .await
            .unwrap()
    );

    let archive = dir.path().join("archive.db");
    let restored = dir.path().join("restored.db");
    copy(&db, &archive).unwrap();
    copy(&archive, &restored).unwrap();
    compare(&db, &restored).unwrap();
    let saved = Some((COPIED_EXPIRY, "t1".into()));
    assert_eq!(receipt(&restored, "prior"), saved);

    // Keep the copies read-only; an archive comparison does not authorize
    // adoption. Only distinct storage markers drive cleanup on the source.
    // Never re-submit the prior JTI or present a signed request in this test.
    for (marker, now, retains_prior) in [
        ("at-expiry", COPIED_EXPIRY, true),
        ("earlier-sample", COPIED_EXPIRY - 1, true),
        ("later-sample", COPIED_EXPIRY + 1, false),
    ] {
        assert!(
            store
                .consume_worker_mutation_source_jti(
                    "ws",
                    "other-runtime",
                    marker,
                    300,
                    now,
                    "control"
                )
                .await
                .unwrap()
        );
        assert_eq!(
            receipt(&db, "prior"),
            if retains_prior { saved.clone() } else { None },
            "{marker}"
        );
    }
    assert_eq!(receipt(&archive, "prior"), saved);
    assert_eq!(receipt(&restored, "prior"), saved);
}

#[test]
fn unknown_or_insufficient_clock_evidence_keeps_the_rehearsal_fenced() {
    // Test-only time evidence for the README's Runtime request/mixed-family
    // contract, not a production admission gate. Assume all non-clock
    // conditions are established and expiry cleanup is the only receipt loss.
    let floor = |sample: u64, skew: Option<u64>, rollback: Option<u64>| {
        sample.checked_sub(skew?)?.checked_sub(rollback?)
    };
    let time_evidence_suffices = |missing_expiry_bound: Option<u64>,
                                  verifier_floor: Option<u64>,
                                  cleanup_ceiling: Option<u64>| {
        verifier_floor.is_some_and(|floor| {
            missing_expiry_bound.is_some_and(|bound| floor > bound)
                && (floor > COPIED_EXPIRY
                    || cleanup_ceiling.is_some_and(|ceiling| ceiling <= COPIED_EXPIRY))
        })
    };
    let maintained_201 = floor(201, Some(0), Some(0));
    let skewed_to_200 = floor(201, Some(1), Some(0));
    let rolled_back_to_200 = floor(201, Some(0), Some(1));
    assert_eq!(skewed_to_200, Some(200));
    assert_eq!(rolled_back_to_200, Some(200));
    for (case, bound, verifier_floor, cleanup_ceiling, expected) in [
        (
            "maintained past expiry",
            Some(200),
            maintained_201,
            None,
            true,
        ),
        (
            "equality from skew",
            Some(200),
            skewed_to_200,
            Some(200),
            false,
        ),
        (
            "equality from rollback",
            Some(200),
            rolled_back_to_200,
            Some(200),
            false,
        ),
        (
            "unknown rollback bound",
            Some(200),
            floor(201, Some(0), None),
            Some(200),
            false,
        ),
        (
            "unknown proof bound despite elapsed time",
            None,
            floor(10_000, Some(0), Some(0)),
            None,
            false,
        ),
        // All missing-at-backup proofs are expired, but the retained receipt
        // expires at 200. Compare proven retention with faster/unknown cleanup.
        (
            "cleanup bounded at equality",
            Some(199),
            skewed_to_200,
            Some(200),
            true,
        ),
        (
            "cleanup ahead of verifier",
            Some(199),
            skewed_to_200,
            Some(201),
            false,
        ),
        (
            "cleanup bound unknown",
            Some(199),
            skewed_to_200,
            None,
            false,
        ),
    ] {
        assert_eq!(
            time_evidence_suffices(bound, verifier_floor, cleanup_ceiling),
            expected,
            "{case}"
        );
    }
}

#[tokio::test]
async fn a_verified_archive_can_lack_a_consumed_jti_after_rebinding() {
    let (dir, db, writer) = fixture();
    drop(writer);
    let store = SqliteWorkspaceStore::open(&db).unwrap();
    // Public-key-shaped fixture bytes only: no private key, signature, request,
    // effective grant, or assertion about end-to-end authorization.
    let binding = |key_byte| WorkspaceRuntimeBinding {
        workspace_id: "ws".into(),
        runtime_id: "runtime".into(),
        display_name: "Synthetic Runtime".into(),
        base_url: "https://runtime.invalid".into(),
        public_key: worker_runtime::auth::encode_public_key(&[key_byte; 32]),
        public_key_fingerprint: String::new(),
        binding_id: String::new(),
        authentication_mode: WorkspaceRuntimeAuthenticationMode::WorkspaceIdentity,
        created_at: "t0".into(),
        updated_at: "t0".into(),
        revoked_at: None,
    };
    let (_, created) = store
        .put_workspace_runtime_binding_key(binding(1), None, "owner")
        .unwrap();
    assert!(
        store
            .consume_worker_mutation_source_jti("ws", "runtime", "prior", COPIED_EXPIRY, 100, "t1")
            .await
            .unwrap()
    );
    let (_, revoked) = store
        .revoke_workspace_runtime_binding_key("ws", "runtime", &created.binding_id, "owner", "t2")
        .unwrap();
    assert!(revoked.revoked_at.is_some());
    let (action, reactivated) = store
        .put_workspace_runtime_binding_key(binding(1), Some(&revoked.binding_id), "owner")
        .unwrap();
    assert_eq!(action, WorkspaceRuntimeBindingMutation::Reactivated);
    assert_ne!(reactivated.binding_id, created.binding_id);
    assert_eq!(
        reactivated.public_key_fingerprint,
        created.public_key_fingerprint
    );
    // A different simulated consumption at the exact expiry does not prune
    // the old record. Revoke/reactivate did not erase it either.
    assert!(
        store
            .consume_worker_mutation_source_jti("ws", "other-runtime", "control", 300, 200, "t3")
            .await
            .unwrap()
    );
    let before = dir.path().join("before-removal.db");
    copy(&db, &before).unwrap();
    assert_eq!(
        receipt(&before, "prior"),
        Some((COPIED_EXPIRY, "t1".into()))
    );

    store
        .reserve_runtime_removal(
            "ws",
            "runtime",
            "fixture-removal",
            "fixture-fingerprint",
            &reactivated.binding_id,
            "fixture-config-digest",
        )
        .unwrap();
    assert!(
        store
            .commit_runtime_binding_removal("fixture-removal")
            .unwrap()
            .binding_removed
    );
    store
        .complete_runtime_removal("fixture-removal", false)
        .unwrap();
    assert!(
        store
            .list_workspace_runtime_binding_audit("ws", "runtime", 20)
            .unwrap()
            .is_empty()
    );
    let (action, registered) = store
        .put_workspace_runtime_binding_key(binding(1), None, "owner")
        .unwrap();
    assert_eq!(action, WorkspaceRuntimeBindingMutation::Created);
    assert_ne!(registered.binding_id, reactivated.binding_id);
    assert_eq!(
        registered.public_key_fingerprint,
        created.public_key_fingerprint
    );
    assert!(registered.revoked_at.is_none());
    drop(store);

    let archive = dir.path().join("after-removal.db");
    let restored = dir.path().join("after-restore.db");
    copy(&db, &archive).unwrap();
    copy(&archive, &restored).unwrap();
    let restored = read_snapshot(&restored).unwrap();
    let remaining: Vec<(String, String, i64)> = restored.prepare(
        "SELECT runtime_id,jti,expires_at FROM worker_mutation_source_proof_jtis ORDER BY runtime_id,jti",
    ).unwrap().query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?))).unwrap()
        .collect::<rusqlite::Result<_>>().unwrap();
    assert_eq!(
        remaining,
        vec![("other-runtime".into(), "control".into(), 300)]
    );
}
