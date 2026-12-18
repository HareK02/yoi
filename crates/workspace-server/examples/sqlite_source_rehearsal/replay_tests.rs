use super::{copy, fixture, read_snapshot};
use yoi_workspace_server::{
    ControlPlaneStore, SqliteWorkspaceStore,
    store::{
        WorkspaceRuntimeAuthenticationMode, WorkspaceRuntimeBinding,
        WorkspaceRuntimeBindingMutation,
    },
};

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
            .consume_worker_mutation_source_jti("ws", "runtime", "prior", 200, 100, "t1")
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
    let saved: (i64, String) = read_snapshot(&before)
        .unwrap()
        .query_row(
            "SELECT expires_at,consumed_at FROM worker_mutation_source_proof_jtis
         WHERE workspace_id='ws' AND runtime_id='runtime' AND jti='prior'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(saved, (200, "t1".into()));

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
