//! Real SQLite/Store trust transitions exercise the transaction-local binding fence.
//! Signature verification and caller wiring remain in the signed owner connection tests.
use super::require_authenticated_runtime_binding;
use crate::SqliteWorkspaceStore;
use crate::store::{WorkspaceRuntimeAuthenticationMode, WorkspaceRuntimeBinding};
use server_api::{PluginHostErrorCode, ServerRuntimeSource};
use worker_runtime::auth::RuntimeIdentityMaterial;

const WORKSPACE: &str = "binding-fence-workspace";
const RUNTIME: &str = "binding-fence-runtime";

struct Fixture {
    store: SqliteWorkspaceStore,
    _directory: tempfile::TempDir,
}

impl Fixture {
    fn new() -> Self {
        let directory = tempfile::tempdir().unwrap();
        let store =
            SqliteWorkspaceStore::open_api_fixture(&directory.path().join("host.db")).unwrap();
        store.with_conn(|conn| {
            conn.execute_batch(
                "INSERT INTO accounts(account_id,kind,handle,display_name,created_at,updated_at)
                 VALUES ('binding-fence-owner','user','owner','Owner','1','1');
                 INSERT INTO workspaces(workspace_id,owner_account_id,display_name,state,created_at,updated_at)
                 VALUES ('binding-fence-workspace','binding-fence-owner','Fence','active','1','1'),
                        ('other-workspace','binding-fence-owner','Other','active','1','1');",
            )?;
            Ok(())
        }).unwrap();
        let identity = RuntimeIdentityMaterial::generate(RUNTIME).unwrap();
        store
            .upsert_workspace_runtime_binding(
                WorkspaceRuntimeBinding {
                    workspace_id: WORKSPACE.into(),
                    runtime_id: RUNTIME.into(),
                    display_name: "Binding fence".into(),
                    base_url: "http://127.0.0.1:1".into(),
                    public_key: identity.public_key,
                    public_key_fingerprint: String::new(),
                    binding_id: String::new(),
                    authentication_mode: WorkspaceRuntimeAuthenticationMode::WorkspaceIdentity,
                    created_at: "1".into(),
                    updated_at: "1".into(),
                    revoked_at: None,
                },
                false,
            )
            .unwrap();
        Self {
            store,
            _directory: directory,
        }
    }

    fn binding(&self) -> WorkspaceRuntimeBinding {
        self.store
            .get_workspace_runtime_binding(WORKSPACE, RUNTIME)
            .unwrap()
            .unwrap()
    }

    fn source(&self) -> ServerRuntimeSource {
        let binding = self.binding();
        ServerRuntimeSource {
            runtime_id: binding.runtime_id,
            authentication_binding_id: binding.binding_id,
            worker_id: Some("caller-worker".into()),
        }
    }

    fn check(&self, workspace: &str, source: Option<&ServerRuntimeSource>) -> crate::Result<()> {
        self.store.with_immediate_transaction(|tx| {
            require_authenticated_runtime_binding(tx, workspace, source)
        })
    }

    fn denied(&self, workspace: &str, source: Option<&ServerRuntimeSource>) {
        let error = self.check(workspace, source).unwrap_err();
        assert_eq!(
            crate::plugin_host::map_error(error).code,
            PluginHostErrorCode::Denied
        );
    }

    fn revoke(&self) {
        assert!(
            self.store
                .revoke_workspace_runtime_binding(WORKSPACE, RUNTIME, "2")
                .unwrap()
        );
    }
}

#[test]
fn binding_fence_requires_the_exact_active_workspace_runtime_source() {
    let f = Fixture::new();
    let current = f.source();
    f.check(WORKSPACE, Some(&current)).unwrap();
    f.denied(WORKSPACE, None);
    f.denied("other-workspace", Some(&current));
    f.denied("absent-workspace", Some(&current));
    f.denied(
        WORKSPACE,
        Some(&ServerRuntimeSource {
            runtime_id: "other-runtime".into(),
            ..current.clone()
        }),
    );
    f.denied(
        WORKSPACE,
        Some(&ServerRuntimeSource {
            authentication_binding_id: "unrecorded-binding".into(),
            ..current.clone()
        }),
    );
    // Worker ownership is checked by the caller, not by this Runtime binding fence.
    f.check(
        WORKSPACE,
        Some(&ServerRuntimeSource {
            worker_id: None,
            ..current.clone()
        }),
    )
    .unwrap();
    f.revoke();
    f.denied(WORKSPACE, Some(&current));
    // Revoke changes binding_id too: use the revoked row's exact new ID to
    // distinguish the active-state predicate from an incidental ID mismatch.
    f.denied(WORKSPACE, Some(&f.source()));
}

#[derive(Clone, Copy)]
enum Replacement {
    Key,
    Reactivation,
    SameKeyAba,
}

fn replacement_rejects_authenticated_predecessors(replacement: Replacement) {
    let f = Fixture::new();
    let original = f.binding();
    let previous = f.source();
    f.check(WORKSPACE, Some(&previous)).unwrap();
    let mut next = original.clone();
    let mut predecessors = vec![previous];
    match replacement {
        Replacement::Key => {
            next.public_key = RuntimeIdentityMaterial::generate(RUNTIME)
                .unwrap()
                .public_key;
            next.public_key_fingerprint.clear();
        }
        Replacement::Reactivation => {
            f.revoke();
            f.denied(WORKSPACE, Some(&f.source()));
        }
        Replacement::SameKeyAba => {
            next.display_name.push_str("-replacement");
            f.store
                .upsert_workspace_runtime_binding(next, true)
                .unwrap();
            let intermediate = f.source();
            f.check(WORKSPACE, Some(&intermediate)).unwrap();
            predecessors.push(intermediate);
            next = original.clone();
        }
    }
    f.store
        .upsert_workspace_runtime_binding(next.clone(), true)
        .unwrap();
    let current = f.source();
    let saved = f.binding();
    assert!(saved.revoked_at.is_none());
    assert_eq!(saved.public_key, next.public_key);
    assert_eq!(saved.display_name, original.display_name);
    if matches!(replacement, Replacement::Key) {
        assert_ne!(saved.public_key, original.public_key);
    } else {
        assert_eq!(saved.public_key, original.public_key);
    }
    for old in predecessors {
        assert_ne!(
            old.authentication_binding_id,
            current.authentication_binding_id
        );
        f.denied(WORKSPACE, Some(&old));
    }
    f.check(WORKSPACE, Some(&current)).unwrap();
    f.revoke();
    f.denied(WORKSPACE, Some(&current));
    f.denied(WORKSPACE, Some(&f.source()));
}

#[test]
fn binding_fence_rejects_old_key_binding_but_accepts_rotated_current_binding() {
    replacement_rejects_authenticated_predecessors(Replacement::Key);
}

#[test]
fn binding_fence_rejects_pre_revocation_binding_after_same_key_reactivation() {
    replacement_rejects_authenticated_predecessors(Replacement::Reactivation);
}

#[test]
fn binding_fence_rejects_both_predecessors_after_same_key_metadata_aba() {
    replacement_rejects_authenticated_predecessors(Replacement::SameKeyAba);
}
