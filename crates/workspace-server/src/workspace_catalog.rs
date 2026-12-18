//! Workspace creation and replay without requiring a Repository.
//!
//! Workspace identity is independent of Git Repositories and Workdirs. Omitting the initial
//! Repository means no asset, not Git initialization or an inferred substitute. Supplied objects
//! undergo normal validation; invalid input is not omission. The owner is the Account supplied
//! by the authentication adapter.
//!
//! Normalized requests and owners produce fingerprints. After signing material reservation and
//! preparation, the store bootstrap transaction commits Workspace, optional Repository, initial
//! settings, signing identity, and creation receipt. Different input under the same operation key
//! conflicts. Replaying material preparation retains the reserved Workspace/key identities.
//!
//! Replay returns current Workspace/settings, not creation snapshots. With an initial Repository,
//! it returns the asset currently registered under the original key, or None after deletion/rename,
//! without reregistration or initialization. Requests originally omitting Repository replay as
//! None even if assets were added later.

use std::sync::Arc;

use sha2::{Digest, Sha256};
use uuid::Uuid;

pub use server_api::{InitialRepositoryIntent, WorkspaceCreateRequest};
use server_api::{RepositoryObservedStatus, RepositorySource};

use crate::repository_source::{parse_repository_source, repository_source_fingerprint};
use crate::store::{
    ControlPlaneStore, RepositoryRecord, WorkspaceBootstrapRecord, WorkspaceRecord,
    WorkspaceSigningIdentityActivation,
};
use crate::workspace_signing_identity::{
    WorkspaceSigningIdentityService, WorkspaceSigningMaterialStore,
};
use crate::{Error, Result};

const MAX_DISPLAY_NAME_BYTES: usize = 200;
const MAX_OPERATION_KEY_BYTES: usize = 200;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceCreateResult {
    pub workspace: WorkspaceRecord,
    pub repository: Option<RepositoryRecord>,
    pub request_fingerprint: String,
    pub replayed: bool,
}

#[derive(Clone)]
pub struct WorkspaceCatalogService {
    store: Arc<dyn ControlPlaneStore>,
    signing_identities: WorkspaceSigningIdentityService,
}

impl WorkspaceCatalogService {
    pub fn new(
        store: Arc<dyn ControlPlaneStore>,
        signing_materials: Arc<dyn WorkspaceSigningMaterialStore>,
    ) -> Self {
        Self {
            signing_identities: WorkspaceSigningIdentityService::new(
                store.clone(),
                signing_materials,
            ),
            store,
        }
    }

    pub fn is_empty(&self) -> Result<bool> {
        Ok(self.store.list_workspaces()?.is_empty())
    }

    pub fn list(&self, account_id: &str, limit: usize) -> Result<Vec<WorkspaceRecord>> {
        let limit = limit.clamp(1, 200);
        let mut visible = Vec::new();
        for workspace in self.store.list_workspaces()? {
            if self
                .store
                .workspace_account_has_access(&workspace.workspace_id, account_id)?
            {
                visible.push(workspace);
                if visible.len() == limit {
                    break;
                }
            }
        }
        Ok(visible)
    }

    pub fn create(
        &self,
        request: WorkspaceCreateRequest,
        owner_account_id: String,
    ) -> Result<WorkspaceCreateResult> {
        self.create_internal(request, owner_account_id, None)
    }

    fn create_internal(
        &self,
        request: WorkspaceCreateRequest,
        owner_account_id: String,
        requested_workspace_id: Option<String>,
    ) -> Result<WorkspaceCreateResult> {
        let owner = self.store.get_account(&owner_account_id)?.ok_or_else(|| {
            Error::InvalidInput(
                "Workspace owner must reference an existing user account".to_string(),
            )
        })?;
        if owner.kind != "user" {
            return Err(Error::InvalidInput(
                "Workspace owner must be a user account".to_string(),
            ));
        }
        let intent = WorkspaceCreateIntent::new(request, owner_account_id, requested_workspace_id)?;
        let (signing_identity, reservation_key) =
            self.signing_identities.prepare_workspace_creation(
                &intent.operation_key,
                &intent.fingerprint,
                &intent.proposed_workspace_id,
                &intent.owner_account_id,
            )?;
        let bootstrap = intent.into_bootstrap(&signing_identity);
        let result = self.store.create_workspace_bootstrap(
            &bootstrap,
            &signing_identity,
            &reservation_key,
        )?;
        Ok(WorkspaceCreateResult {
            workspace: result.workspace,
            repository: result.repository,
            request_fingerprint: bootstrap.request_fingerprint,
            replayed: result.replayed,
        })
    }
}

pub(crate) struct WorkspaceCreateIntent {
    pub(crate) operation_key: String,
    pub(crate) fingerprint: String,
    pub(crate) proposed_workspace_id: String,
    pub(crate) owner_account_id: String,
    display_name: String,
    repository_intent: Option<(String, RepositorySource, String)>,
}

impl WorkspaceCreateIntent {
    pub(crate) fn new(
        request: WorkspaceCreateRequest,
        owner_account_id: String,
        requested_workspace_id: Option<String>,
    ) -> Result<Self> {
        let operation_key = normalize_required(
            "operation_key",
            request.operation_key,
            MAX_OPERATION_KEY_BYTES,
        )?;
        let display_name =
            normalize_required("display_name", request.display_name, MAX_DISPLAY_NAME_BYTES)?;
        let repository_intent = request
            .repository
            .map(|repository| {
                let source = validate_repository_source(&repository.uri)?;
                server_api::validate_repository_key(&repository.repository_key).map_err(
                    |error| Error::InvalidInput(format!("invalid Repository key: {error}")),
                )?;
                let default_ref = repository
                    .default_ref
                    .as_deref()
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                    .unwrap_or("HEAD")
                    .to_string();
                Ok::<_, Error>((repository.repository_key, source, default_ref))
            })
            .transpose()?;
        let requested_workspace_id = requested_workspace_id
            .map(|value| {
                Uuid::parse_str(value.trim())
                    .map(|id| id.to_string())
                    .map_err(|_| Error::InvalidInput("workspace_id must be a UUID".to_string()))
            })
            .transpose()?;
        let proposed_workspace_id = requested_workspace_id
            .clone()
            .unwrap_or_else(|| Uuid::now_v7().to_string());
        let fingerprint = workspace_create_fingerprint(
            requested_workspace_id.as_deref(),
            &display_name,
            Some(&owner_account_id),
            repository_intent.as_ref().map(|(key, source, selector)| {
                (key.as_str(), source.uri.as_str(), selector.as_str())
            }),
        );
        Ok(Self {
            operation_key,
            fingerprint,
            proposed_workspace_id,
            owner_account_id,
            display_name,
            repository_intent,
        })
    }

    pub(crate) fn into_bootstrap(
        self,
        signing: &WorkspaceSigningIdentityActivation,
    ) -> WorkspaceBootstrapRecord {
        let Self {
            operation_key,
            fingerprint,
            owner_account_id,
            display_name,
            repository_intent,
            ..
        } = self;
        let workspace_id = signing.workspace_id.clone();
        // Workspace and signing identity become visible together. Use one
        // initial timestamp so the signing update cannot predate its creation.
        let now = &signing.provisioned_at;
        WorkspaceBootstrapRecord {
            operation_key,
            request_fingerprint: fingerprint,
            workspace: WorkspaceRecord {
                workspace_id: workspace_id.clone(),
                owner_account_id,
                display_name,
                state: "active".to_string(),
                created_at: now.clone(),
                updated_at: now.clone(),
            },
            repository: repository_intent.map(
                |(repository_key, repository_source, default_ref)| RepositoryRecord {
                    workspace_id,
                    repository_id: Uuid::now_v7().to_string(),
                    repository_key,
                    kind: "git".to_string(),
                    provider: Some("git".to_string()),
                    source: repository_source.clone(),
                    default_ref: Some(default_ref),
                    source_fingerprint: repository_source_fingerprint(&repository_source),
                    observed_status: RepositoryObservedStatus::Unverified,
                    observed_at: None,
                    created_at: now.clone(),
                    updated_at: now.clone(),
                },
            ),
        }
    }
}

fn normalize_required(field: &str, value: String, max_bytes: usize) -> Result<String> {
    let value = value.trim();
    if value.is_empty() || value.len() > max_bytes {
        return Err(Error::InvalidInput(format!(
            "{field} must be between 1 and {max_bytes} bytes"
        )));
    }
    Ok(value.to_string())
}

fn validate_repository_source(uri: &str) -> Result<RepositorySource> {
    parse_repository_source(uri)
}

fn workspace_create_fingerprint(
    requested_workspace_id: Option<&str>,
    display_name: &str,
    owner_account_id: Option<&str>,
    repository: Option<(&str, &str, &str)>,
) -> String {
    let payload = serde_json::json!({
        "requested_workspace_id": requested_workspace_id,
        "display_name": display_name,
        "owner_account_id": owner_account_id,
        // Preserve repository-present fingerprint bytes for persisted create receipts.
        "repository": repository.map(|(key, uri, selector)| serde_json::json!({
            "repository_key": key,
            "uri": uri,
            "default_ref": selector,
            "kind": "git",
        }))
    });
    let mut hasher = Sha256::new();
    hasher.update(serde_json::to_vec(&payload).expect("workspace fingerprint serializes"));
    let digest = hasher.finalize();
    let encoded = digest
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    format!("sha256:{encoded}")
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};

    use super::*;
    use crate::store::{AccountRecord, SqliteWorkspaceStore};
    use crate::workspace_signing_identity::{
        InMemoryWorkspaceSigningMaterialStore, WorkspaceSigningMaterialStore,
        WorkspaceSigningPrivateMaterial, identity_error,
    };
    use chrono::{SecondsFormat, Utc};
    use server_api::RepositorySourceKind;

    struct FailFirstMaterialWrite {
        inner: Arc<InMemoryWorkspaceSigningMaterialStore>,
        fail: AtomicBool,
    }

    impl WorkspaceSigningMaterialStore for FailFirstMaterialWrite {
        fn load(&self, material_ref: &str) -> Result<Option<WorkspaceSigningPrivateMaterial>> {
            self.inner.load(material_ref)
        }

        fn put_if_absent(
            &self,
            material_ref: &str,
            material: &WorkspaceSigningPrivateMaterial,
        ) -> Result<WorkspaceSigningPrivateMaterial> {
            if self.fail.swap(false, Ordering::SeqCst) {
                return Err(identity_error(
                    "workspace_signing_identity_material_io_failed",
                    "injected private material write failure",
                ));
            }
            self.inner.put_if_absent(material_ref, material)
        }

        fn delete(&self, material_ref: &str) -> Result<()> {
            self.inner.delete(material_ref)
        }
    }

    fn git_repository() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join(".git")).unwrap();
        dir
    }

    fn owner_account(store: &SqliteWorkspaceStore) -> String {
        let account_id = Uuid::now_v7().to_string();
        let now = Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true);
        store
            .upsert_account(&AccountRecord {
                account_id: account_id.clone(),
                kind: "user".to_string(),
                handle: format!("owner-{}", &account_id[..8]),
                display_name: "Workspace Owner".to_string(),
                created_at: now.clone(),
                updated_at: now,
            })
            .unwrap();
        account_id
    }

    #[tokio::test]
    async fn create_is_atomic_and_exact_retries_converge() {
        let store = Arc::new(SqliteWorkspaceStore::in_memory_fixture().unwrap());
        let service = WorkspaceCatalogService::new(
            store.clone(),
            Arc::new(
                crate::workspace_signing_identity::InMemoryWorkspaceSigningMaterialStore::default(),
            ),
        );
        let repository = git_repository();
        let request = WorkspaceCreateRequest {
            operation_key: "request-1".to_string(),
            display_name: "Workspace A".to_string(),
            repository: Some(InitialRepositoryIntent {
                uri: repository.path().display().to_string(),
                repository_key: "platform".to_string(),
                default_ref: None,
            }),
        };

        let owner_account_id = owner_account(store.as_ref());
        let created = service
            .create(request.clone(), owner_account_id.clone())
            .unwrap();
        let replayed = service.create(request, owner_account_id).unwrap();

        assert!(!created.replayed);
        assert!(replayed.replayed);
        assert_eq!(
            created.workspace.workspace_id,
            replayed.workspace.workspace_id
        );
        assert_eq!(store.list_workspaces().unwrap().len(), 1);
        let signing_identity = store
            .get_workspace_signing_identity(&created.workspace.workspace_id)
            .unwrap()
            .expect("new Workspace signing identity");
        assert_eq!(signing_identity.state, "active");
        assert_eq!(signing_identity.algorithm, "ed25519");
        assert!(signing_identity.public_key.is_some());
        assert!(signing_identity.public_key_fingerprint.is_some());
        let repositories = store
            .list_repositories(&created.workspace.workspace_id)
            .unwrap();
        assert_eq!(repositories.len(), 1);
        assert_eq!(repositories[0].repository_key, "platform");
        assert!(
            store
                .load_workspace_config(&created.workspace.workspace_id)
                .unwrap()
                .is_some()
        );
    }

    #[test]
    fn create_rejects_noncanonical_repository_keys_without_persisting_a_workspace() {
        let store = Arc::new(SqliteWorkspaceStore::in_memory_fixture().unwrap());
        let service = WorkspaceCatalogService::new(
            store.clone(),
            Arc::new(
                crate::workspace_signing_identity::InMemoryWorkspaceSigningMaterialStore::default(),
            ),
        );
        let repository = git_repository();
        let owner_account_id = owner_account(store.as_ref());

        for (operation_key, repository_key) in [
            ("blank-repository-key", "   "),
            ("spaced-repository-key", " platform "),
        ] {
            let request = WorkspaceCreateRequest {
                operation_key: operation_key.to_string(),
                display_name: "Workspace A".to_string(),
                repository: Some(InitialRepositoryIntent {
                    uri: repository.path().display().to_string(),
                    repository_key: repository_key.to_string(),
                    default_ref: None,
                }),
            };

            let error = service
                .create(request, owner_account_id.clone())
                .unwrap_err()
                .to_string();

            assert!(error.contains("invalid Repository key"), "{error}");
            assert!(store.list_workspaces().unwrap().is_empty());
        }
    }

    #[tokio::test]
    async fn create_recovers_same_reserved_identity_after_material_write_failure() {
        for with_repository in [false, true] {
            let temp = tempfile::tempdir().unwrap();
            let database_path = temp.path().join("server.db");
            let store = Arc::new(SqliteWorkspaceStore::open_for_test(&database_path).unwrap());
            let owner_account_id = owner_account(store.as_ref());
            let materials = Arc::new(InMemoryWorkspaceSigningMaterialStore::default());
            let service = WorkspaceCatalogService::new(
                store.clone(),
                Arc::new(FailFirstMaterialWrite {
                    inner: materials.clone(),
                    fail: AtomicBool::new(true),
                }),
            );
            let repository = git_repository();
            let request = WorkspaceCreateRequest {
                operation_key: "material-failure".to_string(),
                display_name: "Workspace A".to_string(),
                repository: with_repository.then(|| InitialRepositoryIntent {
                    uri: repository.path().display().to_string(),
                    repository_key: "main".to_string(),
                    default_ref: None,
                }),
            };

            assert!(
                service
                    .create(request.clone(), owner_account_id.clone())
                    .is_err()
            );
            assert!(store.list_workspaces().unwrap().is_empty());
            let reserved_key = store
            .with_conn(|conn| {
                conn.query_row(
                    "SELECT key_id FROM workspace_signing_identity_provisioning_operations WHERE operation_key = 'workspace-create:material-failure' AND state = 'pending'",
                    [],
                    |row| row.get::<_, String>(0),
                )
                .map_err(Error::from)
            })
            .unwrap();

            drop(service);
            drop(store);
            let store = Arc::new(SqliteWorkspaceStore::open_for_test(&database_path).unwrap());
            let restarted = WorkspaceCatalogService::new(store.clone(), materials);
            let created = restarted.create(request, owner_account_id).unwrap();
            let identity = store
                .get_workspace_signing_identity(&created.workspace.workspace_id)
                .unwrap()
                .unwrap();
            assert_eq!(identity.key_id, reserved_key);
            assert_eq!(store.list_workspaces().unwrap().len(), 1);
        }
    }

    #[tokio::test]
    async fn create_rolls_back_db_state_and_recovers_published_identity_after_restart() {
        for with_repository in [false, true] {
            let temp = tempfile::tempdir().unwrap();
            let database_path = temp.path().join("server.db");
            let store = Arc::new(SqliteWorkspaceStore::open_for_test(&database_path).unwrap());
            let owner_account_id = owner_account(store.as_ref());
            let materials = Arc::new(InMemoryWorkspaceSigningMaterialStore::default());
            let service = WorkspaceCatalogService::new(store.clone(), materials.clone());
            let repository = git_repository();
            let request = WorkspaceCreateRequest {
                operation_key: "db-failure".to_string(),
                display_name: "Workspace A".to_string(),
                repository: with_repository.then(|| InitialRepositoryIntent {
                    uri: repository.path().display().to_string(),
                    repository_key: "main".to_string(),
                    default_ref: None,
                }),
            };
            store
                .with_conn(|conn| {
                    conn.execute_batch(
                        r#"CREATE TRIGGER fail_workspace_create_identity_audit
                       BEFORE INSERT ON workspace_signing_identity_audit
                       BEGIN SELECT RAISE(ABORT, 'injected audit failure'); END;"#,
                    )?;
                    Ok(())
                })
                .unwrap();

            assert!(
                service
                    .create(request.clone(), owner_account_id.clone())
                    .is_err()
            );
            assert!(store.list_workspaces().unwrap().is_empty());
            let (reserved_key, material_ref) = store
            .with_conn(|conn| {
                conn.query_row(
                    "SELECT key_id, private_material_ref FROM workspace_signing_identity_provisioning_operations WHERE operation_key = 'workspace-create:db-failure' AND state = 'pending'",
                    [],
                    |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
                )
                .map_err(Error::from)
            })
            .unwrap();
            assert!(materials.load(&material_ref).unwrap().is_some());
            store
                .with_conn(|conn| {
                    conn.execute_batch("DROP TRIGGER fail_workspace_create_identity_audit;")?;
                    Ok(())
                })
                .unwrap();

            drop(service);
            drop(store);
            let store = Arc::new(SqliteWorkspaceStore::open_for_test(&database_path).unwrap());
            let restarted = WorkspaceCatalogService::new(store.clone(), materials);
            let created = restarted.create(request, owner_account_id).unwrap();
            let identity = store
                .get_workspace_signing_identity(&created.workspace.workspace_id)
                .unwrap()
                .unwrap();
            assert_eq!(identity.key_id, reserved_key);
            assert_eq!(identity.state, "active");
        }
    }

    #[tokio::test]
    async fn idempotency_key_reuse_with_different_payload_is_rejected() {
        let store = Arc::new(SqliteWorkspaceStore::in_memory_fixture().unwrap());
        let owner_account_id = owner_account(store.as_ref());
        let service = WorkspaceCatalogService::new(
            store,
            Arc::new(
                crate::workspace_signing_identity::InMemoryWorkspaceSigningMaterialStore::default(),
            ),
        );
        let repository = git_repository();
        let mut request = WorkspaceCreateRequest {
            operation_key: "request-1".to_string(),
            display_name: "Workspace A".to_string(),
            repository: Some(InitialRepositoryIntent {
                uri: repository.path().display().to_string(),
                repository_key: "main".to_string(),
                default_ref: None,
            }),
        };
        service
            .create(request.clone(), owner_account_id.clone())
            .unwrap();
        request.display_name = "Workspace B".to_string();

        let error = service
            .create(request, owner_account_id)
            .unwrap_err()
            .to_string();
        assert!(error.contains("different input"), "{error}");
    }

    #[test]
    fn repository_free_create_initializes_authority_and_concurrent_retries_converge() {
        let store = Arc::new(SqliteWorkspaceStore::in_memory_fixture().unwrap());
        let owner = owner_account(store.as_ref());
        let service = WorkspaceCatalogService::new(
            store.clone(),
            Arc::new(InMemoryWorkspaceSigningMaterialStore::default()),
        );
        let request = WorkspaceCreateRequest {
            operation_key: "empty-concurrent".to_string(),
            display_name: "No repositories".to_string(),
            repository: None,
        };
        let barrier = Arc::new(std::sync::Barrier::new(4));
        let handles = (0..4)
            .map(|_| {
                let (service, request, owner, barrier) = (
                    service.clone(),
                    request.clone(),
                    owner.clone(),
                    barrier.clone(),
                );
                std::thread::spawn(move || {
                    barrier.wait();
                    service.create(request, owner).unwrap()
                })
            })
            .collect::<Vec<_>>();
        let results = handles
            .into_iter()
            .map(|handle| handle.join().unwrap())
            .collect::<Vec<_>>();
        let id = &results[0].workspace.workspace_id;
        assert_eq!(results.iter().filter(|result| !result.replayed).count(), 1);
        assert!(
            results
                .iter()
                .all(|result| &result.workspace.workspace_id == id && result.repository.is_none())
        );
        assert_eq!(store.list_workspaces().unwrap().len(), 1);
        assert!(store.list_repositories(id).unwrap().is_empty());
        assert!(store.load_workspace_config(id).unwrap().is_some());
        let identity = store.get_workspace_signing_identity(id).unwrap().unwrap();
        assert_eq!(identity.state, "active");
        assert_eq!(identity.created_at, results[0].workspace.created_at);
        assert_eq!(identity.updated_at, identity.created_at);
        assert_eq!(
            identity.provisioned_at.as_deref(),
            Some(identity.created_at.as_str())
        );
        let counters = store.with_conn(|conn| {
            let mut query = conn.prepare("SELECT resource_kind, next_sequence FROM workspace_resource_key_counters WHERE workspace_id = ?1 ORDER BY resource_kind")?;
            Ok(query.query_map([id], |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?)))?.collect::<std::result::Result<Vec<_>, _>>()?)
        }).unwrap();
        assert_eq!(counters, vec![("ticket".into(), 1), ("worker".into(), 1)]);
        let mut different = request.clone();
        different.repository = Some(InitialRepositoryIntent {
            repository_key: "main".into(),
            uri: "/runtime/repo".into(),
            default_ref: None,
        });
        assert!(
            service
                .create(different, owner.clone())
                .unwrap_err()
                .to_string()
                .contains("different input")
        );
        assert!(service.create(request, "missing-owner".into()).is_err());
        assert!(store.list_repositories(id).unwrap().is_empty());
    }

    #[test]
    fn replay_reads_current_repository_at_initial_key_and_never_recreates_it() {
        let store = Arc::new(SqliteWorkspaceStore::in_memory_fixture().unwrap());
        let owner = owner_account(store.as_ref());
        let service = WorkspaceCatalogService::new(
            store.clone(),
            Arc::new(InMemoryWorkspaceSigningMaterialStore::default()),
        );
        let request = WorkspaceCreateRequest {
            operation_key: "current-repository".into(),
            display_name: "Workspace".into(),
            repository: Some(InitialRepositoryIntent {
                repository_key: "main".into(),
                uri: "/runtime/original".into(),
                default_ref: None,
            }),
        };
        let created = service.create(request.clone(), owner.clone()).unwrap();
        let mut repository = created.repository.unwrap();
        repository.source = validate_repository_source("https://example.test/changed.git").unwrap();
        repository.source_fingerprint = repository_source_fingerprint(&repository.source);
        store.with_conn(|conn| {
            conn.execute("UPDATE repositories SET source_kind = ?1, source_uri = ?2, source_fingerprint = ?3 WHERE workspace_id = ?4 AND repository_key = 'main'",
                rusqlite::params![repository.source.kind.as_str(), repository.source.uri, repository.source_fingerprint, repository.workspace_id])?;
            Ok(())
        }).unwrap();
        assert_eq!(
            service
                .create(request.clone(), owner.clone())
                .unwrap()
                .repository,
            Some(repository)
        );
        store
            .with_conn(|conn| {
                conn.execute(
                    "DELETE FROM repositories WHERE workspace_id = ?1",
                    [&created.workspace.workspace_id],
                )?;
                Ok(())
            })
            .unwrap();
        let replay = service.create(request, owner).unwrap();
        assert!(replay.replayed);
        assert!(replay.repository.is_none());
        assert!(
            store
                .list_repositories(&replay.workspace.workspace_id)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn persisted_repository_free_receipt_replays_after_catalog_reopen() {
        let temp = tempfile::tempdir().unwrap();
        let database = temp.path().join("server.db");
        let materials = Arc::new(InMemoryWorkspaceSigningMaterialStore::default());
        let request = WorkspaceCreateRequest {
            operation_key: "persist-empty".into(),
            display_name: "Workspace".into(),
            repository: None,
        };
        let (owner, created) = {
            let store = Arc::new(SqliteWorkspaceStore::open_for_test(&database).unwrap());
            let owner = owner_account(store.as_ref());
            let service = WorkspaceCatalogService::new(store, materials.clone());
            let created = service.create(request.clone(), owner.clone()).unwrap();
            (owner, created)
        };
        let store = Arc::new(SqliteWorkspaceStore::open_for_test(&database).unwrap());
        let reopened = WorkspaceCatalogService::new(store.clone(), materials);
        let replay = reopened.create(request, owner).unwrap();
        assert_eq!(replay.workspace, created.workspace);
        assert!(replay.replayed);
        assert!(replay.repository.is_none());
        assert!(
            store
                .list_repositories(&replay.workspace.workspace_id)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn repository_present_fingerprint_preserves_saved_receipt_contract() {
        let legacy_payload = serde_json::json!({
            "requested_workspace_id": null, "display_name": "Workspace", "owner_account_id": "owner",
            "repository": {"repository_key": "main", "uri": "/runtime/repo", "default_ref": "HEAD", "kind": "git"}
        });
        let legacy_digest = Sha256::digest(serde_json::to_vec(&legacy_payload).unwrap());
        let legacy = format!(
            "sha256:{}",
            legacy_digest
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect::<String>()
        );
        assert_eq!(
            workspace_create_fingerprint(
                None,
                "Workspace",
                Some("owner"),
                Some(("main", "/runtime/repo", "HEAD"))
            ),
            legacy
        );
        assert_ne!(
            workspace_create_fingerprint(None, "Workspace", Some("owner"), None),
            legacy
        );
    }

    #[test]
    fn repository_intent_accepts_unavailable_local_sources_without_server_io() {
        let remote = validate_repository_source("https://example.test/repo.git").unwrap();
        assert_eq!(remote.kind, RepositorySourceKind::Https);

        let local = validate_repository_source("/runtime-only/missing/repository").unwrap();
        assert_eq!(local.kind, RepositorySourceKind::LocalPath);
        assert_eq!(local.uri, "/runtime-only/missing/repository");

        let file = validate_repository_source("file:///runtime-only/missing/repository").unwrap();
        assert_eq!(file.kind, RepositorySourceKind::File);

        assert!(validate_repository_source("relative/repository").is_err());
    }

    #[test]
    fn create_rejects_non_user_account_owners() {
        let store = Arc::new(SqliteWorkspaceStore::in_memory_fixture().unwrap());
        store
            .upsert_account(&AccountRecord {
                account_id: "organization-owner".to_string(),
                kind: "organization".to_string(),
                handle: "organization-owner".to_string(),
                display_name: "Organization Owner".to_string(),
                created_at: "2026-07-03T00:00:00Z".to_string(),
                updated_at: "2026-07-03T00:00:00Z".to_string(),
            })
            .unwrap();
        let service = WorkspaceCatalogService::new(
            store,
            Arc::new(
                crate::workspace_signing_identity::InMemoryWorkspaceSigningMaterialStore::default(),
            ),
        );
        let repository = git_repository();
        let error = service
            .create(
                WorkspaceCreateRequest {
                    operation_key: "organization-owner-create".to_string(),
                    display_name: "Organization Workspace".to_string(),
                    repository: Some(InitialRepositoryIntent {
                        uri: repository.path().display().to_string(),
                        repository_key: "main".to_string(),
                        default_ref: None,
                    }),
                },
                "organization-owner".to_string(),
            )
            .unwrap_err()
            .to_string();
        assert!(error.contains("must be a user account"), "{error}");
    }

    #[test]
    fn catalog_list_is_scoped_to_the_required_owner_account() {
        let store = Arc::new(SqliteWorkspaceStore::in_memory_fixture().unwrap());
        let owner_a = owner_account(store.as_ref());
        let owner_b = "account-owner-b".to_string();
        store
            .upsert_account(&AccountRecord {
                account_id: owner_b.clone(),
                kind: "user".to_string(),
                handle: "owner-b".to_string(),
                display_name: "Owner B".to_string(),
                created_at: "2026-07-03T00:00:00Z".to_string(),
                updated_at: "2026-07-03T00:00:00Z".to_string(),
            })
            .unwrap();
        let service = WorkspaceCatalogService::new(
            store,
            Arc::new(
                crate::workspace_signing_identity::InMemoryWorkspaceSigningMaterialStore::default(),
            ),
        );
        let repository_a = git_repository();
        let repository_b = git_repository();
        let created_a = service
            .create(
                WorkspaceCreateRequest {
                    operation_key: "owner-a-create".to_string(),
                    display_name: "Owner A Workspace".to_string(),
                    repository: Some(InitialRepositoryIntent {
                        uri: repository_a.path().display().to_string(),
                        repository_key: "main".to_string(),
                        default_ref: None,
                    }),
                },
                owner_a.clone(),
            )
            .unwrap();
        service
            .create(
                WorkspaceCreateRequest {
                    operation_key: "owner-b-create".to_string(),
                    display_name: "Owner B Workspace".to_string(),
                    repository: Some(InitialRepositoryIntent {
                        uri: repository_b.path().display().to_string(),
                        repository_key: "main".to_string(),
                        default_ref: None,
                    }),
                },
                owner_b.clone(),
            )
            .unwrap();

        let owner_a_workspaces = service.list(&owner_a, 100).unwrap();
        assert_eq!(owner_a_workspaces.len(), 1);
        assert_eq!(
            owner_a_workspaces[0].workspace_id,
            created_a.workspace.workspace_id
        );
        assert_eq!(owner_a_workspaces[0].owner_account_id, owner_a);
        assert!(
            service
                .list(&owner_b, 100)
                .unwrap()
                .into_iter()
                .all(|workspace| workspace.owner_account_id == owner_b)
        );
    }

    #[test]
    fn remote_repository_creation_persists_typed_source_without_auth_metadata() {
        let store = Arc::new(SqliteWorkspaceStore::in_memory_fixture().unwrap());
        let owner_account_id = owner_account(store.as_ref());
        let service = WorkspaceCatalogService::new(
            store.clone(),
            Arc::new(
                crate::workspace_signing_identity::InMemoryWorkspaceSigningMaterialStore::default(),
            ),
        );
        let result = service
            .create(
                WorkspaceCreateRequest {
                    operation_key: "remote-create".to_string(),
                    display_name: "Remote Workspace".to_string(),
                    repository: Some(InitialRepositoryIntent {
                        uri: "ssh://git@example.test/org/repository.git".to_string(),
                        repository_key: "remote".to_string(),
                        default_ref: Some("main".to_string()),
                    }),
                },
                owner_account_id,
            )
            .unwrap();

        let persisted = store
            .get_repository(
                &result.workspace.workspace_id,
                &result.repository.as_ref().unwrap().repository_id,
            )
            .unwrap()
            .unwrap();
        assert_eq!(persisted.source.kind, RepositorySourceKind::Ssh);
        assert!(persisted.source_fingerprint.starts_with("sha256:"));
        assert_eq!(
            persisted.observed_status,
            RepositoryObservedStatus::Unverified
        );
        let json = serde_json::to_value(&persisted).unwrap();
        assert!(json.get("source").is_some());
        assert!(json.get("auth_ref_kind").is_none());
        assert!(json.get("auth_ref_key").is_none());
    }
}
