//! Offline conversion of a sealed Workspace catalog archive. This does not
//! adopt native stores, attach a Runtime, or authorize Server cutover.

use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
    time::Duration,
};

use rusqlite::{Connection, OptionalExtension, types::ValueRef};
use server_api::authorization::{CoreWorkerExecutionGrant, CoreWorkerGrantSource};
use tokio_postgres::{Transaction, types::ToSql};
use worker_runtime::{
    catalog::ProfileSelector, config_bundle::ConfigBundle, fs_store::FencedLifecycleReceiptSource,
    identity::RuntimeWorkerRef,
};

use super::{
    CatalogEndpoint, PostgresCatalog, PostgresProofStore, check_catalog,
    sqlite_admin_import::{
        initialize_import, open_archive, reject, require_supported_inventory_with_lifecycle,
    },
    unavailable,
};
use crate::{
    Result,
    hosts::EMBEDDED_RUNTIME_ID,
    store::{validate_imported_worker_initialization, worker_resource_id},
    ticket_related_worker_source::RelatedWorkerAddSource,
};

#[path = "sqlite_implementation_result_validation.rs"]
mod implementation_results;
#[path = "sqlite_mr_import.rs"]
mod mr_import;
#[path = "sqlite_subject_import.rs"]
mod subject_import;
#[path = "sqlite_ticket_history_validation.rs"]
mod ticket_history;
#[path = "sqlite_ticket_notification_validation.rs"]
mod ticket_notifications;
#[path = "sqlite_ticket_receipt_validation.rs"]
mod ticket_receipts;

#[path = "sqlite_backend_job_import.rs"]
mod job_import;

#[path = "sqlite_launch_config_grant_import.rs"]
mod launch_config_grants;

#[path = "sqlite_legacy_recording_integrity.rs"]
mod legacy_recording_integrity;
#[path = "sqlite_remaining_import.rs"]
mod remaining;

#[path = "sqlite_device_login_import.rs"]
mod device_login;

const DRIVE_GRANTS: &str = "workspace_drive_grants";
const TICKET_RAW_FRONTMATTER: &str = "typed_ticket_raw_frontmatter";
const LEGACY_WORKFLOW: &str = "typed_ticket_legacy_workflow_snapshot";
const OUTBOX: &str = "typed_ticket_service_outbox";
const NOTIFICATION_SOURCE: &str = "notification_sources";
const USER_NOTIFICATIONS: &str = "user_notifications";
const USER_NOTIFICATION_CHANGES: &str = "user_notification_changes";
const USER_NOTIFICATION_SEQUENCE: &str = "yoi_catalog.user_notifications_id_seq";
const USER_NOTIFICATION_CHANGE_SEQUENCE: &str =
    "yoi_catalog.user_notification_changes_sequence_seq";
const NOTIFICATION_SEQUENCE: &str = "yoi_catalog.notification_sources_sequence_seq";
const OUTBOX_SEQUENCE: &str = "yoi_catalog.typed_ticket_service_outbox_sequence_seq";

/// Inputs for the offline product command; serving uses the same catalog configuration.
pub struct SqliteImport<'a> {
    pub path: &'a Path,
    pub sealed_archive: bool,
    pub verify_only: bool,
    pub drive_root: Option<&'a Path>,
    pub signing_material_dir: &'a Path,
}

impl PostgresCatalog {
    /// Capture a stopped input, use the established conversion, then reconcile
    /// on an independent read-only PG connection before reporting success.
    pub async fn migrate_sqlite_for_serve(
        input: SqliteImport<'_>,
        endpoint: CatalogEndpoint<'_>,
    ) -> Result<()> {
        use super::{super::PgDatabaseIdentity, Handoff};
        use crate::sqlite_import_files::SealedCopy;
        let host = match input.drive_root {
            Some(_) if input.sealed_archive => {
                return Err(reject(
                    "drive_data_root requires --source with the retained original inode",
                ));
            }
            Some(root) => {
                let host = super::HostFeaturePlacement::new(root.into())?;
                let lease = host
                    .storage
                    .try_lock_host_catalog_transfer()
                    .map_err(|error| {
                        reject(format!(
                            "cannot lock the stopped Host catalog for transfer: {error}"
                        ))
                    })?;
                host.verify_physical_directories()?;
                let prior = Handoff::read(&host)?;
                if prior.is_some() && !input.verify_only {
                    return Err(reject(
                        "this Host placement already has a transfer; do not rerun the import, use --verify-only for the exact destination",
                    ));
                }
                let owner = SealedCopy::capture(
                    &super::feature_storage_root(root).join(".owner.sqlite"),
                    false,
                )?;
                Some((host, owner, lease, prior))
            }
            None => None,
        };
        let source = SealedCopy::capture(input.path, input.sealed_archive)?;
        if let Some((host, owner, _, prior)) = &host {
            host.verify_retained_import_source(&source, owner)?;
            if input.verify_only {
                let saved = prior
                    .as_ref()
                    .ok_or_else(|| reject("no saved Host transfer to verify"))?;
                saved.allow_verification(&Handoff::prepare(
                    host,
                    endpoint,
                    source.device_inode(),
                    saved.physical_database(),
                )?)?;
            }
        }
        let mut native = host
            .as_ref()
            .map(|(host, owner, ..)| subject_import::CapturedSubjects::new(&host.storage, owner));
        let archived = Snapshot::read_snapshot(
            source.path(),
            &[],
            input.drive_root,
            if input.sealed_archive {
                LifecycleImport::Archive
            } else {
                LifecycleImport::StoppedSource
            },
            native.as_mut(),
        )?;
        if !input.sealed_archive {
            validate_signing_material(source.path(), input.signing_material_dir)?;
        }
        let placement = host.as_ref().map(|(host, ..)| host.binding());
        let recheck = || -> Result<()> {
            source.recheck()?;
            if let Some(native) = &native {
                native.recheck()?;
            }
            if let Some((host, owner, ..)) = &host {
                owner.recheck()?;
                host.verify_retained_import_source(&source, owner)?;
            }
            Ok(())
        };
        recheck()?;
        let imported_handoff = if input.verify_only {
            None
        } else {
            archived
                .import_checked(
                    endpoint,
                    async |tx| {
                        if let Some(binding) = &placement {
                            super::super::drive::bind_verified_placement(tx, binding).await?;
                        }
                        Ok(())
                    },
                    async |tx| {
                        let handoff = if let Some((host, ..)) = &host {
                            // Obtain the identity from the same live transaction
                            // that is about to commit, never from settings or
                            // a separately opened connection.
                            let database = PgDatabaseIdentity::observe(tx).await?;
                            Some(Handoff::prepare(host, endpoint, source.device_inode(), database)?)
                        } else {
                            None
                        };
                        recheck()?;
                        if let (Some((host, ..)), Some(handoff)) = (&host, &handoff) {
                            handoff.reserve(host)?;
                        }
                        Ok(handoff)
                    },
                )
                .await.map_err(|error| {
                    if let Some((host, ..)) = &host && !matches!(Handoff::read(host), Ok(None)) {
                        return reject(format!("PostgreSQL import outcome requires reconciliation; keep both Servers stopped and do not rerun import: {error}"));
                    }
                    error
                })?
        };
        let handoff = host
            .as_ref()
            .and_then(|(_, _, _, prior)| prior.as_ref())
            .or(imported_handoff.as_ref());
        let verified = archived
            .verify_readonly(
                endpoint,
                placement.as_ref(),
                handoff.map(Handoff::physical_database),
            )
            .await
            .and_then(|()| recheck())
            .and_then(|()| {
                if let Some((host, _owner, _lease, prior)) = host {
                    // Keep the lease until after publication (including recovery).
                    prior
                        .or(imported_handoff)
                        .ok_or_else(|| reject("no validated Host transfer to finalize"))?
                        .finish(&host)?;
                }
                Ok(())
            });
        if input.verify_only {
            verified
        } else {
            verified.map_err(|error| reject(format!("PostgreSQL import committed, but independent verification did not pass; do not rerun import or start serving: {error}")))
        }
    }
}

fn validate_signing_material(archive: &Path, directory: &Path) -> Result<()> {
    use crate::{
        store::WorkspaceSigningIdentityRecord,
        workspace_signing_identity::{FsWorkspaceSigningMaterialStore, validated_signing_key},
    };
    let conn = open_archive(archive)?;
    let mut statement = conn.prepare("SELECT workspace_id,key_id,algorithm,public_key,public_key_fingerprint,private_material_ref,state,created_at,provisioned_at,updated_at FROM workspace_signing_identities")?;
    let rows = statement.query_map([], |r| {
        Ok(WorkspaceSigningIdentityRecord {
            workspace_id: r.get(0)?,
            key_id: r.get(1)?,
            algorithm: r.get(2)?,
            public_key: r.get(3)?,
            public_key_fingerprint: r.get(4)?,
            private_material_ref: r.get(5)?,
            state: r.get(6)?,
            created_at: r.get(7)?,
            provisioned_at: r.get(8)?,
            updated_at: r.get(9)?,
        })
    })?;
    let materials = FsWorkspaceSigningMaterialStore::new(directory.into());
    for identity in rows {
        validated_signing_key(&materials, &identity?).map_err(|_| reject("source Workspace signing materials are missing or do not match signing_material_dir; no key is copied or regenerated"))?;
    }
    Ok(())
}

impl PostgresCatalog {
    /// Import a sealed archive into an owned, empty, private-socket PG
    /// database. The caller must exclude **all** writers, retain the archive and
    /// arrange the separate Workspace signing-material store before admission.
    /// Worker rows are retained evidence, not authorization, startup or an
    /// instruction to complete/replay a launch. The inventory gate still
    /// refuses archives with unsupported state, including nonempty lifecycle
    /// scan offers or lifecycle notification sources on this standard path.
    /// Does not adopt native storage or authorize cutover. Reconcile rather than
    /// retrying an unacknowledged COMMIT.
    pub async fn import_sqlite_archive(
        archive: &Path,
        endpoint: CatalogEndpoint<'_>,
    ) -> Result<()> {
        Snapshot::read(archive)?
            .import(endpoint, async |_| Ok(()))
            .await
    }

    /// Offline synthetic rehearsal with externally fenced original Runtime
    /// stores. The caller must keep the old Host offline. No network or live
    /// notification dispatch is enabled, and an ambiguous case aborts before PG.
    #[cfg(all(feature = "test-support", feature = "postgres-catalog-validation"))]
    pub async fn import_synthetic_sqlite_workspace_with_lifecycle(
        archive: &Path,
        endpoint: CatalogEndpoint<'_>,
        original_runtimes: &[FencedLifecycleReceiptSource],
    ) -> Result<()> {
        let expected = Snapshot::read_with_lifecycle(archive, &[], None, Some(original_runtimes))?;
        expected.import(endpoint, async |_| Ok(())).await
    }

    /// Reconcile the same fenced originals on a fresh connection after reopen.
    #[cfg(all(feature = "test-support", feature = "postgres-catalog-validation"))]
    pub async fn verify_synthetic_sqlite_workspace_with_lifecycle(
        archive: &Path,
        endpoint: CatalogEndpoint<'_>,
        original_runtimes: &[FencedLifecycleReceiptSource],
    ) -> Result<()> {
        let expected = Snapshot::read_with_lifecycle(archive, &[], None, Some(original_runtimes))?;
        let id = endpoint.catalog_id.to_string();
        let store = import_store(endpoint)?;
        store
            .0
            .transact(async |tx| {
                tx.batch_execute("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ, READ ONLY")
                    .await
                    .map_err(unavailable)?;
                expected.reconcile(tx, &id).await
            })
            .await
    }

    /// Compare the archive with the committed catalog on a fresh read-only
    /// connection, before any product request is admitted. In addition to the
    /// rows this checks the next Ticket and notification IDs without consuming them.
    pub async fn verify_sqlite_archive(
        archive: &Path,
        endpoint: CatalogEndpoint<'_>,
    ) -> Result<()> {
        verify_workspace_with_placement(archive, endpoint, None, None, &[], None).await
    }

    /// Import the Subject slice with the original, already-owned native stores.
    /// Supply the actual Workspace-scoped stores from the fenced synthetic Host,
    /// not replacements. Keep them and all writers offline through comparison;
    /// retain the same physical FeatureStorage for the later rehearsal. This
    /// neither moves that storage nor records a placement/authority grant.
    #[cfg(all(feature = "test-support", feature = "postgres-catalog-validation"))]
    pub async fn import_synthetic_sqlite_workspace_with_subjects(
        archive: &Path,
        endpoint: CatalogEndpoint<'_>,
        data_root: &Path,
        native_subjects: &[subjektiv::SubjektivStore],
    ) -> Result<()> {
        subject_import::verify_placement(data_root, archive, native_subjects)?;
        Snapshot::read_with_subjects_and_placement(archive, native_subjects, Some(data_root))?
            .import(endpoint, async |_| Ok(()))
            .await
    }

    /// Recheck native evidence and reconcile from a fresh connection before
    /// binding the same Host's existing FeatureStorage. Park the stopped old
    /// catalog before the PG Server is admitted; never open both Servers.
    #[cfg(all(feature = "test-support", feature = "postgres-catalog-validation"))]
    pub async fn verify_synthetic_sqlite_workspace_with_subjects(
        archive: &Path,
        endpoint: CatalogEndpoint<'_>,
        data_root: &Path,
        native_subjects: &[subjektiv::SubjektivStore],
    ) -> Result<()> {
        let placement = subject_import::verify_placement(data_root, archive, native_subjects)?;
        verify_workspace_with_placement(
            archive,
            endpoint,
            Some(placement),
            Some(data_root),
            native_subjects,
            None,
        )
        .await
    }

    /// Import one sealed synthetic snapshot using both the verified original
    /// Host placement (including original Workspace-scoped Subject stores) and
    /// fenced original Runtime receipt sources. Keep the old Host and all
    /// writers offline through verification. This does not bind placement,
    /// move native storage, replay a notification, or authorize cutover.
    #[cfg(all(feature = "test-support", feature = "postgres-catalog-validation"))]
    pub async fn import_synthetic_sqlite_workspace_with_subjects_and_lifecycle(
        archive: &Path,
        endpoint: CatalogEndpoint<'_>,
        data_root: &Path,
        native_subjects: &[subjektiv::SubjektivStore],
        original_runtimes: &[FencedLifecycleReceiptSource],
    ) -> Result<()> {
        subject_import::verify_placement(data_root, archive, native_subjects)?;
        Snapshot::read_with_lifecycle(
            archive,
            native_subjects,
            Some(data_root),
            Some(original_runtimes),
        )?
        .import(endpoint, async |_| Ok(()))
        .await
    }

    /// Recheck the same synthetic archive and both kinds of native evidence
    /// on a fresh verification run. Bind the verified Host placement only in
    /// the transaction that successfully compares the entire mapped catalog.
    #[cfg(all(feature = "test-support", feature = "postgres-catalog-validation"))]
    pub async fn verify_synthetic_sqlite_workspace_with_subjects_and_lifecycle(
        archive: &Path,
        endpoint: CatalogEndpoint<'_>,
        data_root: &Path,
        native_subjects: &[subjektiv::SubjektivStore],
        original_runtimes: &[FencedLifecycleReceiptSource],
    ) -> Result<()> {
        let placement = subject_import::verify_placement(data_root, archive, native_subjects)?;
        verify_workspace_with_placement(
            archive,
            endpoint,
            Some(placement),
            Some(data_root),
            native_subjects,
            Some(original_runtimes),
        )
        .await
    }

    /// Reconcile the same offline archive and bind the existing Host's physical
    /// lock root. Keep the original catalog stopped at its original path until
    /// verification commits; park it before admitting any PG product requests.
    /// This works even if the old Host never provisioned a Drive. This is
    /// synthetic rehearsal support, not a cutover API; exclude all other writers.
    #[cfg(all(feature = "test-support", feature = "postgres-catalog-validation"))]
    pub async fn verify_synthetic_sqlite_workspace_with_drive(
        archive: &Path,
        endpoint: CatalogEndpoint<'_>,
        data_root: &Path,
    ) -> Result<()> {
        let placement =
            super::super::drive::DrivePlacement::verify_cutover_source(data_root.into(), archive)?;
        verify_workspace_with_placement(
            archive,
            endpoint,
            Some(placement),
            Some(data_root),
            &[],
            None,
        )
        .await
    }
}

async fn verify_workspace_with_placement(
    archive: &Path,
    endpoint: CatalogEndpoint<'_>,
    placement: Option<super::super::drive::Placement>,
    data_root: Option<&Path>,
    native_subjects: &[subjektiv::SubjektivStore],
    original_runtimes: Option<&[FencedLifecycleReceiptSource]>,
) -> Result<()> {
    let expected =
        Snapshot::read_with_lifecycle(archive, native_subjects, data_root, original_runtimes)?;
    let id = endpoint.catalog_id.to_string();
    let store = import_store(endpoint)?;
    store
        .0
        .transact(async |tx| {
            let mode = if placement.is_some() {
                "SET TRANSACTION ISOLATION LEVEL REPEATABLE READ"
            } else {
                "SET TRANSACTION ISOLATION LEVEL REPEATABLE READ, READ ONLY"
            };
            tx.batch_execute(mode).await.map_err(unavailable)?;
            expected.validate_ticket_read_shapes(tx).await?;
            expected.reconcile(tx, &id).await?;
            if let Some(binding) = &placement {
                super::super::drive::bind_verified_placement(tx, binding).await?;
            }
            Ok(())
        })
        .await
}

fn import_store(endpoint: CatalogEndpoint<'_>) -> Result<PostgresProofStore> {
    PostgresProofStore::new(endpoint.connection_config()?, 1, Duration::from_secs(8))
}

#[derive(Clone, Copy)]
enum Kind {
    Text,
    Bytes,
    NullableBytes,
    Utf8Bytes,
    Int,
    Int16,
    Int32,
    NullableInt32,
    Flag,
    Bool,
    ReviewCapability,
}

#[derive(Clone, Copy)]
enum Source {
    Table(&'static str),
    TableWithRowid(&'static str, &'static str),
    WorkspaceIdentityBindings,
    LegacyJobKeys,
    ProjectionDiagnosticWatermark,
    Empty,
}

struct Table {
    name: &'static str,
    source: Source,
    columns: &'static [(&'static str, Kind)],
}

macro_rules! table {
    ($name:ident: $($col:ident $kind:ident),+ $(,)?) => {
        table!($name, Source::Table(stringify!($name)); $($col $kind),+)
    };
    ($name:ident, $source:expr; $($col:ident $kind:ident),+ $(,)?) => {
        Table { name: stringify!($name), source: $source, columns: &[$((stringify!($col), Kind::$kind)),+] }
    };
}

#[path = "sqlite_configuration_import.rs"]
mod configuration;
#[path = "sqlite_external_workdir_import.rs"]
mod external_workdir;
#[path = "sqlite_feature_create_import.rs"]
mod feature_create;
#[path = "sqlite_flow_source_import.rs"]
mod flow_sources;
#[path = "sqlite_legacy_job_recovery.rs"]
mod job_recovery_history;
#[path = "sqlite_legacy_asset_import.rs"]
mod legacy_assets;
#[path = "sqlite_legacy_operation_import.rs"]
mod legacy_operations;
#[path = "sqlite_worker_lifecycle_import.rs"]
mod lifecycle_notifications;
#[path = "sqlite_legacy_notification_history.rs"]
mod notification_history;
#[path = "sqlite_passkey_import.rs"]
mod passkey;
#[path = "sqlite_plugin_data_import.rs"]
mod plugin_data;
#[path = "sqlite_removal_receipt_import.rs"]
mod removal_receipts;
#[path = "sqlite_repository_access_import.rs"]
mod repository_access;
#[path = "sqlite_runtime_enrollment_import.rs"]
mod runtime_enrollment;
#[path = "sqlite_plugin_service_import.rs"]
mod service_import;
#[path = "sqlite_subject_deletion_import.rs"]
mod subject_deletion;
#[path = "sqlite_worker_runtime_diagnostic_import.rs"]
mod worker_runtime_diagnostics;

// Dependency order. Every column must have a lossless mapping; no SELECT *,
// default substitution, filtering by state/expiry, or skipping unknown rows.
const TABLES: &[Table] = &[
    table!(accounts: account_id Text, kind Text, handle Text, display_name Text, created_at Text, updated_at Text),
    table!(users: user_id Text, account_id Text, handle Text, display_name Text, created_at Text, updated_at Text),
    table!(browser_sessions: session_id Text, token_hash Text, user_id Text, created_at Text, expires_at Text, revoked_at Text),
    table!(passkey_credentials: credential_id Text, user_id Text, public_key_cose Text, transports_json Text, sign_count Int, created_at Text, last_used_at Text),
    table!(passkey_metadata: credential_id Text, key_reference Text, normal_login_verified_at Text),
    table!(user_activations: user_id Text, issuance_id Text, code_hash Text, expires_at Text, failed_attempts Int32),
    table!(workspace_deletion_operations: operation_id Text, request_fingerprint Text, workspace_id Text, workspace_display_name Text, workspace_updated_at Text, owner_account_id Text, actor_account_id Text, state Text, resource_counts_json Text, child_operation_ids_json Text, blockers_json Text, failure_category Text, created_at Text, updated_at Text, completed_at Text),
    table!(hosting_administrators: user_id Text, created_at Text),
    table!(api_tokens: token_id Text, token_hash Text, user_id Text, label Text, created_at Text, expires_at Text, revoked_at Text, last_used_at Text),
    table!(workspaces: workspace_id Text, display_name Text, state Text, created_at Text, updated_at Text, owner_account_id Text),
    table!(audit_events: workspace_id Text, audit_event_id Text, created_at Text, actor_kind Text, actor_key Text, actor_display Text, actor_source_kind Text, actor_source_key Text, action Text, target_kind Text, target_id Text, outcome Text, request_id Text, summary Text, sqlite_imported Bool),
    // Copy immutable versions before their current pointers. Do not seed
    // defaults or regenerate IDs, digests or timestamps for imported Workspaces.
    table!(workspace_worker_retention_policy_snapshots: workspace_id Text, policy_id Text, policy_digest Text, session_disposition Text, metadata_disposition Text, archive_retention_kind Text, archive_retention_seconds Int, diagnostics_disposition Text, diagnostics_retention_seconds Int, created_at Text),
    table!(workspace_worker_retention_policies: workspace_id Text, policy_id Text, policy_digest Text, updated_at Text),
    // Retained authority facts, not a registration, grant, or Runtime startup.
    table!(workspace_runtime_bindings: workspace_id Text, runtime_id Text, display_name Text, base_url Text, public_key Text, public_key_fingerprint Text, binding_id Text, authentication_mode Text, created_at Text, updated_at Text, revoked_at Text),
    table!(legacy_workspace_runtime_bindings, Source::WorkspaceIdentityBindings; workspace_id Text, runtime_id Text, reauthorized Bool),
    table!(workspace_runtime_binding_audit: workspace_id Text, runtime_id Text, actor_account_id Text, action Text, old_fingerprint Text, new_fingerprint Text, binding_id Text, at Text),
    // No join or expiry filter: a consumed proof can outlive the binding.
    table!(worker_mutation_source_proof_jtis: workspace_id Text, runtime_id Text, jti Text, expires_at Int, consumed_at Text),
    table!(workspace_members: workspace_id Text, account_id Text, membership_key Text),
    table!(workspace_membership_changes: workspace_id Text, last_operation_key Text),
    table!(workspace_membership_operations: workspace_id Text, operation_key Text, actor_account_id Text, request_json Text, receipt_json Text, created_at Text),
    table!(workspace_create_operations: operation_key Text, request_fingerprint Text, workspace_id Text, created_at Text),
    table!(workspace_signing_identities: workspace_id Text, key_id Text, algorithm Text, public_key Text, public_key_fingerprint Text, private_material_ref Text, state Text, created_at Text, provisioned_at Text, updated_at Text),
    table!(workspace_signing_identity_provisioning_operations: operation_key Text, request_fingerprint Text, operation_kind Text, workspace_id Text, key_id Text, private_material_ref Text, actor_account_id Text, state Text, created_at Text, completed_at Text),
    table!(workspace_signing_identity_audit: event_id Text, workspace_id Text, key_id Text, action Text, public_key_fingerprint Text, actor_account_id Text, created_at Text),
    table!(repositories: workspace_id Text, repository_id Text, repository_key Text, kind Text, provider Text, uri Text, default_ref Text, created_at Text, updated_at Text, source_kind Text, source_uri Text, source_fingerprint Text, observed_status Text, observed_at Text),
    table!(workspace_config_trees: workspace_id Text, content_digest Text, schema_version Int, entrypoints_json Text, decodal_version Text, import_policy_version Int, toolchain_fingerprint Text, projection_digest Text, updated_at Text, schema_bundle_json Text),
    table!(workspace_config_entries: workspace_id Text, path Text, content_type Text, content Text, content_digest Text),
    table!(workspace_config_tree_history: workspace_id Text, content_digest Text, toolchain_fingerprint Text, projection_digest Text, manifest_json Text, created_at Text, schema_bundle_json Text),
    table!(workspace_configuration_policies: workspace_id Text, subject_id Text, policy_json Text),
    table!(subject_permission_operations: workspace_id Text, operation_id Text, subject_id Text, account_id Text, request_json Text, result_json Text),
    table!(subject_permission_enrollments: workspace_id Text, subject_id Text, source_json Text),
    table!(subject_permission_tombstones: workspace_id Text, subject_id Text, change_id Text),
    table!(subjektiv_memory_settings: workspace_id Text, language Text, created_at Text, updated_at Text),
    table!(workspace_resource_key_counters: workspace_id Text, resource_kind Text, next_sequence Int),
    table!(workspace_resource_keys: workspace_id Text, resource_kind Text, resource_id Text, sequence Int, resource_key Text, allocated_at Text),
    table!(worker_registry: workspace_id Text, runtime_id Text, worker_id Text, display_name Text, profile Text, retention_state Text, transcript_ref Text, session_ref Text, summary_ref Text, diagnostics_ref Text, created_at Text, updated_at Text),
    // Keep both revoked and unrevoked audit rows verbatim. No Worker or
    // Subject authority can be derived from their presence or access bits.
    table!(workspace_drive_grants: workspace_id Text, grant_id Int, runtime_id Text, worker_id Text, access Text, revoked Bool, created_by Text, created_at Text, revoked_by Text, revoked_at Text),
    table!(worker_create_reservations: workspace_id Text, allocation_key Text, worker_id Text, runtime_id Text, create_fingerprint Text, state Text, created_at Text, updated_at Text, request_fingerprint Text, initialization_binding Text, subjektiv_memory_language Text, singleton_key Text, singleton_generation Int, startup_failure_json Text, feature_initialization_json Text),
    table!(subject_create_recoveries: workspace_id Text, runtime_id Text, worker_id Text, singleton_key Text, singleton_generation Int, operation_id Text, create_fingerprint Text, completed Flag),
    table!(subject_worker_releases: workspace_id Text, runtime_id Text, worker_id Text, singleton_key Text, singleton_generation Int, binding_id Text, operation_id Text, proof Text, completed Flag, cancelled Flag, recording_json Text),
    table!(worker_singleton_owners: workspace_id Text, singleton_key Text, runtime_id Text, worker_id Text, generation Int, created_at Text, updated_at Text),
    table!(worker_launch_policies: workspace_id Text, policy_id Text, authorization_key Text, state Text, policy_json Text, last_operation_key Text),
    table!(worker_launch_policy_history: workspace_id Text, policy_id Text, operation_key Text, authorization_key Text, policy_json Text),
    table!(worker_launch_policy_operations: workspace_id Text, operation_key Text, actor_account_id Text, request_json Text, receipt_json Text),
    table!(core_worker_execution_grants: workspace_id Text, grant_id Text, creation_operation_id Text, runtime_id Text, worker_id Text, grant_json Text, policy_id Text, policy_authorization_key Text, revoked Flag),
    table!(core_worker_grant_revocations: workspace_id Text, operation_key Text, actor_account_id Text, grant_id Text),
    table!(legacy_core_worker_launch_bindings, Source::Table("core_worker_launch_bindings"); workspace_id Text, operation_id Text, caller_fingerprint Text, runtime_id Text, worker_id Text, config_bundle_json Text),
    // No SQLite row represents a native launch, not even a created Worker.
    table!(core_worker_launch_bindings, Source::Empty; workspace_id Text, operation_id Text),
    table!(worker_control_grants: grant_id Text, workspace_id Text, controller_runtime_id Text, controller_worker_id Text, subject_runtime_id Text, subject_worker_id Text, relation Text, origin Text, permissions_json Text, operation_id Text, created_at Text, revoked_at Text, continuation_key Text, continuation_side Text, continuation_connection_json Text),
    table!(plugin_installations: workspace_id Text, installation_id Text, alias Text, package_id Text, last_operation Text, uninstalled Bool),
    table!(plugin_artifacts: workspace_id Text, installation_id Text, artifact_digest Text, package_digest Text, version Text, artifact_size Int, metadata_json Text, revoked Bool, revocation_reason Text),
    // Expired uploads are still inputs to exact install/add replay. Historical
    // receipt bytes are copied, not regenerated from the current installation.
    table!(plugin_uploads: workspace_id Text, upload_id Text, actor Text, expires_at Int, artifact_digest Text, artifact_size Int, metadata_json Text),
    table!(plugin_operations: workspace_id Text, operation_id Text, actor Text, kind Text, operation_key Text, fingerprint Text, result_json Text),
    table!(plugin_references: workspace_id Text, kind Text, owner Text, installation_id Text, artifact_digest Text),
    table!(plugin_execution_plans: workspace_id Text, plan_id Text, actor Text, operation_key Text, fingerprint Text, plan_json Text, pin_state Text),
    table!(plugin_invocations: workspace_id Text, invocation_id Text, plan_id Text, plan_fingerprint Text, installation_id Text, runtime_id Text, worker_id Text, execution_json Text, consumer_key Text, consumer_json Text, created_at_ms Int, expires_at_ms Int, cancelled Bool, expired Bool),
    table!(plugin_effect_receipts: workspace_id Text, invocation_id Text, effect_key Text, fingerprint Text, admitted_at_ms Int, state Text, response_status NullableInt32, response_headers Text, response_body NullableBytes, error_json Text),
    table!(worker_plugin_launches: workspace_id Text, worker_id Text, runtime_id Text, plan_id Text),
    table!(worker_registry_projection_removals: workspace_id Text, runtime_id Text, worker_id Text),
    table!(workspace_config_grants: workspace_id Text, grant_id Text, runtime_id Text, worker_id Text, workdir_id Text, access Text, revoked Flag, created_by Text, created_at Text),
    table!(workdir_registry: workspace_id Text, workdir_id Text, display_name Text, source_kind Text, runtime_id Text, repository_id Text, external_grant_id Text, creation_selector Text, creation_ref Text, materialization_status Text, cleanliness Text, created_at Text, updated_at Text, current_selector Text, current_ref Text, creation_tree Text, current_tree Text, observed_at_epoch_seconds Int, workspace_config_grant_id Text),
    table!(workdir_create_operations: workspace_id Text, operation_id Text, request_fingerprint Text, repository_id Text, selector Text, requested_runtime_id Text, resolved_runtime_id Text, config_projection_digest Text, working_directory_id Text, state Text, failure Text, created_at Text, updated_at Text, source_kind Text, source_uri Text, source_fingerprint Text, credential_id Text, credential_fingerprint Text, host_trust_id Text, host_trust_fingerprint Text, repository_access_mode Text),
    table!(workdir_create_credential_candidates: workspace_id Text, operation_id Text, ordinal Int, role Text, credential_id Text, credential_fingerprint Text),
    table!(workdir_removal_operations: workspace_id Text, operation_id Text, request_fingerprint Text, workdir_id Text, runtime_id Text, repository_id Text, materialization_fingerprint Text, source_actor Text, reason Text, state Text, attempt_id Text, retryable Bool, disposition Text, failure_category Text, attempt_owner_pid Int, attempt_owner_start_marker Int, created_at Text, updated_at Text, completed_at Text, operation_origin Text),
    table!(worker_workdir_links: workspace_id Text, runtime_id Text, worker_id Text, workdir_id Text, alias Text, linked_at Text, unlinked_at Text, connection_id Text, capabilities Text),
    table!(worker_workdir_attachment_reservations: workspace_id Text, workdir_id Text, reservation_id Text, reserved_at Text),
    table!(managed_worker_workdir_operations: workspace_id Text, operation_id Text, source_namespace Text, request_json Text, runtime_request_json Text, state_json Text),
    table!(legacy_worker_registry_observations, Source::Table("worker_registry_observations"); workspace_id Text, runtime_id Text, worker_id Text, availability Text, worker_json Text, observed_at Text),
    table!(legacy_worker_removal_operations, Source::Table("worker_removal_operations"); operation_id Text, plan_id Text, input_fingerprint Text, workspace_id Text, runtime_id Text, worker_id Text, worker_updated_at Text, policy_id Text, policy_digest Text, session_disposition Text, metadata_disposition Text, archive_retention_kind Text, archive_retention_seconds Int, diagnostics_disposition Text, diagnostics_retention_seconds Int, archive_id Text, blockers_json Text, state Text, reason Text, failure_category Text, created_at Text, updated_at Text, journal_removal_json Text),
    table!(legacy_worker_retention_audit_events, Source::Table("worker_retention_audit_events"); event_id Text, operation_id Text, workspace_id Text, event_kind Text, detail Text, created_at Text),
    table!(legacy_worker_session_archives, Source::Table("worker_session_archives"); archive_id Text, workspace_id Text, runtime_id Text, worker_id Text, session_id Text, checksum_sha256 Text, content_bytes Int, policy_id Text, policy_digest Text, operation_id Text, committed_at Text, expires_at Text),
    table!(legacy_worker_diagnostics_archives, Source::Table("worker_diagnostics_archives"); operation_id Text, workspace_id Text, runtime_id Text, worker_id Text, policy_id Text, policy_digest Text, committed_at Text, expires_at Text),
    table!(legacy_worker_tombstones, Source::Table("worker_tombstones"); workspace_id Text, runtime_id Text, worker_id Text, display_name Text, profile Text, worker_created_at Text, removed_at Text, archive_id Text, policy_id Text, policy_digest Text, operation_id Text),
    table!(legacy_worker_session_archive_observe_grants, Source::Table("worker_session_archive_observe_grants"); workspace_id Text, archive_id Text, controller_runtime_id Text, controller_worker_id Text, subject_runtime_id Text, subject_worker_id Text, source_grant_id Text, granted_at Text, revoked_at Text),
    table!(worker_removal_operations, Source::Empty; operation_id Text),
    table!(worker_retention_audit_events, Source::Empty; event_id Text),
    table!(worker_session_archives, Source::Empty; archive_id Text),
    table!(worker_diagnostics_archives, Source::Empty; operation_id Text),
    table!(worker_tombstones, Source::Empty; operation_id Text),
    table!(typed_tickets: workspace_id Text, ticket_id Text, slug Text, title Text, status Text, kind Text, priority Text, created_by Text, created_at Text, updated_at Text, readiness Text, workflow_state Text, workflow_state_explicit Bool, queued_by Text, queued_at Text, resolution Text, meta_raw_json Text),
    table!(workspace_tags: workspace_id Text, tag_id Text, name Text, normalized_name Text, last_operation_key Text, deleted Bool),
    table!(typed_ticket_tags: workspace_id Text, ticket_id Text, tag_id Text),
    table!(typed_ticket_parent_links: workspace_id Text, ticket_id Text, parent_ticket_id Text, last_operation_key Text),
    table!(typed_ticket_relations: workspace_id Text, ticket_id Text, kind Text, target Text, note Text, author Text, at Text),
    table!(typed_ticket_targets: workspace_id Text, ticket_id Text, ordinal Int, repository_key Text, ref_selector Text, access Text),
    table!(typed_ticket_labels: workspace_id Text, ticket_id Text, ordinal Int, label Text),
    table!(typed_ticket_risk_flags: workspace_id Text, ticket_id Text, ordinal Int, risk_flag Text),
    table!(typed_ticket_events: workspace_id Text, ticket_id Text, event_index Int, event_ref Text, kind Text, author Text, at Text, status Text, from_state Text, to_state Text, reason Text, state_field Text, heading Text, body Text, edited_at Text, edited_by Text, archived Bool),
    table!(typed_ticket_event_attributes: workspace_id Text, ticket_id Text, event_index Int, key Text, value Text),
    // Preserve historical targets and edit facts alongside their events. In
    // particular, source_event_ref is nullable and is not a body snapshot.
    table!(typed_ticket_event_references: workspace_id Text, ticket_id Text, event_index Int, ordinal Int, kind Text, target Text),
    table!(typed_ticket_content_changes: change_id Text, workspace_id Text, ticket_id Text, kind Text, actor Text, at Text, title_changed Bool, body_changed Bool, targets_changed Bool, source_event_ref Text),
    table!(typed_ticket_case_metadata: workspace_id Text, ticket_id Text, closure_operation_key Text),
    table!(typed_ticket_case_history: workspace_id Text, ticket_id Text, ordinal Int, operation_key Text, request_fingerprint Text, judgment_json Text),
    // These are retained facts, not current workflow authority or capabilities.
    table!(ticket_objective_origins: workspace_id Text, objective_id Text, ticket_id Text, resource_key Text, state Text, created_at Text, updated_at Text),
    table!(typed_ticket_legacy_workflow_snapshot: workspace_id Text, ticket_id Text, snapshot_json Text),
    table!(typed_ticket_artifacts: workspace_id Text, ticket_id Text, relative_path Text, content Bytes),
    table!(typed_ticket_related_workers: workspace_id Text, record_id Text, ticket_id Text, runtime_id Text, worker_id Text, actor Text, at Text, provenance_json Text, operation_key Text, input_json Text, source_context_json Text),
    // Local prerequisite for the v15 rehearsal. When composing with T-1094 #46,
    // use one mapping for these three canonical Ticket/MR tables.
    table!(merge_request_thread_events: workspace_id Text, merge_request_id Text, event_id Text, sequence Int, kind Text, payload_json Text, operation_id Text, created_at Text),
    table!(merge_requests: workspace_id Text, merge_request_id Text, repository_id Text, selector_from Text, selector_to Text, created_at Text, updated_at Text, lifecycle Text),
    table!(merge_request_ticket_relations: workspace_id Text, merge_request_id Text, ticket_id Text, relation_kind Text, created_at Text),
    table!(merge_request_reviewer_child_sessions: workspace_id Text, child_session_id Text, parent_runtime_id Text, parent_worker_id Text, reviewer_profile Text, registered_at Text, status Text),
    table!(merge_request_review_grants: workspace_id Text, merge_request_id Text, request_event_id Text, subject_ref Text, reviewer_runtime_id Text, reviewer_worker_id Text, capability_token ReviewCapability, issued_at Text, consumed_at Text, revoked_at Text, status Text),
    table!(merge_request_publications, Source::TableWithRowid(mr_import::PUBLICATIONS, "legacy_rowid"); workspace_id Text, operation_id Text, merge_request_id Text, repository_id Text, target Text, approval_event_id Text, confirmed Flag, payload_json Text, legacy_rowid Int),
    table!(merge_request_source_observations: sequence Int, workspace_id Text, merge_request_id Text, subject_ref Text, previous_subject_ref Text, observed_at Text),
    table!(ticket_implementation_results: workspace_id Text, ticket_id Text, operation_key Text, result_id Text, runtime_id Text, worker_id Text, request_json Text, created_at Text),
    table!(backend_jobs: workspace_id Text, job_id Text, purpose Text, input_digest Text, input_ref Text, resource_key Text, request_json Text, intent_fingerprint Text, input_disposition Text, state Text, current_attempt Int, result_json Text, result_digest Text, failure_category Text, failure_detail Text, failure_cause Text, created_at Text, updated_at Text, completed_at Text),
    table!(backend_job_attempts: workspace_id Text, job_id Text, attempt_id Text, attempt Int, input_digest Text, state Text, runtime_id Text, worker_id Text, runtime_run_id Text, dispatched_at Text, deadline_at Text, result_json Text, result_digest Text, failure_category Text, failure_detail Text, failure_cause Text, worker_cleanup_state Text, worker_cleanup_failure_category Text, worker_cleanup_failure_detail Text, worker_cleanup_failure_cause Text, worker_cleanup_updated_at Text, worker_cleanup_completed_at Text, result_application_disposition Text, result_application_recorded_at Text, allocation_precluded_at Text, created_at Text, updated_at Text, completed_at Text),
    table!(backend_job_execution_fences: workspace_id Text, job_id Text, attempt_id Text, owner_json Text, history_json Text, controller_json Text, host_json Text, recorded_at Text),
    table!(backend_job_result_handling: workspace_id Text, job_id Text, attempt_id Text, state Text, detail Text, updated_at Text),
    table!(backend_job_recording_inputs: workspace_id Text, job_id Text, scope_json Text, scope_digest Text, chunk_count Int32, total_bytes Int32, current_child_job_id Text),
    table!(backend_job_recording_chunks: workspace_id Text, job_id Text, chunk_index Int32, capture_json Text, capture_digest Text),
    table!(backend_job_recording_children: workspace_id Text, host_job_id Text, child_job_id Text),
    table!(legacy_backend_job_history, Source::LegacyJobKeys; workspace_id Text, job_id Text),
    table!(notification_sources: sequence Int, workspace_id Text, ticket_id Text, input_event_id Text, role Text, mr_owner_operation_id Text, kind Text, actor Text, event_index Int, facts_json Text),
    table!(notification_decisions: source_sequence Int, workspace_id Text, delivery_id Text, disposition Text, reason Text, purpose Text, last_offered Int),
    table!(user_notifications: id Int, workspace_id Text, account_id Text, source_domain Text, source_event_id Text, target_json Text, at Text, read_at Text),
    table!(user_notification_changes: sequence Int, notification_id Int, workspace_id Text, account_id Text),
    table!(typed_ticket_service_outbox: sequence Int, event_id Text, workspace_id Text, ticket_id Text, event_type Text, occurred_at Text, domain_event_ref Text, content_digest Text, correlation_id Text, causation_id Text),
];

fn imported_tables() -> impl Iterator<Item = &'static Table> {
    TABLES
        .iter()
        .chain(passkey::TABLES)
        .chain(flow_sources::TABLES)
        .chain(job_recovery_history::TABLES)
        .chain(notification_history::TABLES)
        .chain(runtime_enrollment::TABLES)
        .chain(plugin_data::TABLES)
        .chain(repository_access::TABLES)
        .chain(legacy_operations::TABLES)
        .chain(configuration::TABLES)
        .chain(external_workdir::TABLES)
        .chain(feature_create::TABLES)
        .chain(legacy_assets::TABLES)
        .chain(worker_runtime_diagnostics::TABLES)
        .chain(subject_deletion::TABLES)
        .chain(removal_receipts::TABLES)
}

// These receipts are independent of the live links and may describe removed
// membership or a superseded parent. Preserve the original replay input and
// result text; never regenerate a receipt from the current projection.
const TICKET_OPERATION_TABLES: &[Table] = &[
    table!(workspace_tag_operations: workspace_id Text, operation_key Text, kind Text, target_id Text, input_json Text, source_context_json Text, before_json Text, result_json Text, at Text),
    table!(typed_ticket_parent_operations: workspace_id Text, operation_key Text, ticket_id Text, input_json Text, before_json Text, result_json Text, source_context_json Text, at Text),
];

#[derive(Eq, Ord, PartialEq, PartialOrd)]
enum Cell {
    Text(Option<String>),
    Bytes(Vec<u8>),
    NullableBytes(Option<Vec<u8>>),
    Int(Option<i64>),
    Int16(i16),
    Int32(i32),
    NullableInt32(Option<i32>),
    Flag(i32),
    Bool(Option<bool>),
}

impl Cell {
    fn sql(&self) -> &(dyn ToSql + Sync) {
        match self {
            Self::Text(v) => v,
            Self::Bytes(v) => v,
            Self::NullableBytes(v) => v,
            Self::Int(v) => v,
            Self::Int16(v) => v,
            Self::Int32(v) => v,
            Self::NullableInt32(v) => v,
            Self::Flag(v) => v,
            Self::Bool(v) => v,
        }
    }
}

type Rows = Vec<Vec<Cell>>;

impl Table {
    fn column_list(&self) -> String {
        self.columns
            .iter()
            .map(|(name, _)| *name)
            .collect::<Vec<_>>()
            .join(",")
    }

    fn read(&self, conn: &Connection) -> Result<Rows> {
        let sql = match self.source {
            Source::Table(name) | Source::TableWithRowid(name, _) => {
                let mut shape = conn.prepare("SELECT name FROM pragma_table_xinfo(?1, 'main')")?;
                let actual = shape
                    .query_map([name], |r| r.get::<_, String>(0))?
                    .collect::<rusqlite::Result<BTreeSet<_>>>()?;
                let source_column = |column: &'static str| match (self.source, name, column) {
                    (_, "merge_requests", "lifecycle") => Some("state"),
                    // This provenance is assigned by the importer, not the source.
                    (_, "audit_events", "sqlite_imported") | (_, "typed_tickets", "meta_raw_json")
                    | (_, "workdir_removal_operations", "operation_origin") => None,
                    (Source::TableWithRowid(_, target), _, column) if target == column => Some("_rowid_"),
                    _ => Some(column),
                };
                let declared = self
                    .columns
                    .iter()
                    .filter_map(|(name, _)| source_column(name))
                    .filter(|column| *column != "_rowid_")
                    .chain(flow_sources::source_only_columns(name).iter().copied())
                    .collect::<BTreeSet<_>>();
                if actual.iter().map(String::as_str).collect::<BTreeSet<_>>() != declared {
                    return Err(reject(format!("unsupported SQLite columns in {name}")));
                }
                let projection = self.columns.iter().map(|(column, _)| match (name, *column) {
                    // SQLite's Host recording placeholder has no real attempt.
                    // PG identifies the same shape and deferred FK with zero.
                    ("backend_jobs", "current_attempt") => "CASE WHEN EXISTS (SELECT 1 FROM main.backend_job_recording_inputs r WHERE (r.workspace_id,r.job_id)=(main.backend_jobs.workspace_id,main.backend_jobs.job_id)) THEN 0 ELSE current_attempt END",
                    ("audit_events", "sqlite_imported") => "1",
                    ("workdir_removal_operations", "operation_origin") => "'sqlite'",
                    ("typed_tickets", "meta_raw_json") => "'{}'",
                    _ => source_column(column).expect("SQLite projection for mapped column"),
                })
                    .collect::<Vec<_>>().join(",");
                format!("SELECT {projection} FROM main.{name}")
            }
            // The old schema has no reauthorization state. Every imported
            // marker, including a revoked binding, must start quarantined.
            // Compare the explicit FALSE on both sides of the commit.
            Source::WorkspaceIdentityBindings =>
                "SELECT workspace_id,runtime_id,0 AS reauthorized FROM main.workspace_runtime_bindings
                 WHERE authentication_mode='workspace_identity'".into(),
            Source::LegacyJobKeys => "SELECT workspace_id,job_id FROM main.backend_jobs".into(),
            Source::ProjectionDiagnosticWatermark => format!(
                "SELECT 1,seq FROM main.sqlite_sequence WHERE name='{}'",
                worker_runtime_diagnostics::PROJECTION_DIAGNOSTICS
            ),
            Source::Empty => return Ok(Vec::new()),
        };
        let mut raw_metadata = (self.name == "typed_tickets")
            .then(|| read_ticket_raw_metadata(conn))
            .transpose()?;
        let mut statement = conn.prepare(&sql)?;
        let mut query = statement.query([])?;
        let mut rows = Vec::new();
        while let Some(row) = query.next()? {
            let cells = self
                .columns
                .iter()
                .enumerate()
                .map(|(i, (column, kind))| {
                    let invalid = || {
                        reject(format!(
                            "unrepresentable SQLite value in {}.{column}",
                            self.name
                        ))
                    };
                    if let ("meta_raw_json", Some(raw_metadata)) = (*column, &mut raw_metadata) {
                        let key = (row.get("workspace_id")?, row.get("ticket_id")?);
                        let raw = raw_metadata.remove(&key).unwrap_or_default();
                        return Ok(Cell::Text(Some(
                            serde_json::to_string(&raw).map_err(|_| invalid())?,
                        )));
                    }
                    Ok(match (kind, row.get_ref(i)?) {
                        (Kind::Text, ValueRef::Text(bytes)) if !bytes.contains(&0) => {
                            Cell::Text(Some(
                                std::str::from_utf8(bytes)
                                    .map_err(|_| invalid())?
                                    .to_owned(),
                            ))
                        }
                        (Kind::ReviewCapability, ValueRef::Text(bytes)) => {
                            // SQLite retained the token itself; the PG reader uses
                            // the product hash for both live and terminal grants.
                            let token = std::str::from_utf8(bytes).map_err(|_| invalid())?;
                            Cell::Text(Some(crate::auth::token_hash(token)))
                        }
                        (Kind::Bytes, ValueRef::Blob(bytes)) => Cell::Bytes(bytes.to_vec()),
                        (Kind::NullableBytes, ValueRef::Blob(bytes)) => {
                            Cell::NullableBytes(Some(bytes.to_vec()))
                        }
                        (Kind::NullableBytes, ValueRef::Null) => Cell::NullableBytes(None),
                        (Kind::Utf8Bytes, ValueRef::Text(bytes)) => {
                            std::str::from_utf8(bytes).map_err(|_| invalid())?;
                            Cell::Bytes(bytes.to_vec())
                        }
                        (Kind::Text, ValueRef::Null) => Cell::Text(None),
                        (Kind::Int, ValueRef::Integer(n)) => Cell::Int(Some(n)),
                        (Kind::Int, ValueRef::Null) => Cell::Int(None),
                        (Kind::Int16, ValueRef::Integer(n)) => {
                            Cell::Int16(i16::try_from(n).map_err(|_| invalid())?)
                        }
                        (Kind::Int32, ValueRef::Integer(n)) => {
                            Cell::Int32(i32::try_from(n).map_err(|_| invalid())?)
                        }
                        (Kind::NullableInt32, ValueRef::Integer(n)) => {
                            Cell::NullableInt32(Some(i32::try_from(n).map_err(|_| invalid())?))
                        }
                        (Kind::NullableInt32, ValueRef::Null) => Cell::NullableInt32(None),
                        (Kind::Flag, ValueRef::Integer(n @ (0 | 1))) => Cell::Flag(n as i32),
                        (Kind::Bool, ValueRef::Integer(n @ (0 | 1))) => Cell::Bool(Some(n == 1)),
                        (Kind::Bool, ValueRef::Null) => Cell::Bool(None),
                        _ => return Err(invalid()),
                    })
                })
                .collect::<Result<_>>()?;
            rows.push(cells);
        }
        if raw_metadata.is_some_and(|remaining| !remaining.is_empty()) {
            return Err(reject("SQLite raw metadata references a missing Ticket"));
        }
        rows.sort_unstable();
        Ok(rows)
    }

    async fn insert(&self, tx: &Transaction<'_>, rows: &Rows) -> Result<()> {
        if rows.is_empty() {
            return Ok(());
        }
        let placeholders = (1..=self.columns.len())
            .map(|i| format!("${i}"))
            .collect::<Vec<_>>()
            .join(",");
        let identity = if matches!(
            self.name,
            OUTBOX
                | service_import::RELEASED_PROOFS
                | NOTIFICATION_SOURCE
                | USER_NOTIFICATIONS
                | USER_NOTIFICATION_CHANGES
                | mr_import::SOURCE_OBSERVATIONS
                | "legacy_notification_failures"
                | "legacy_notification_source_preparation_failures"
        ) {
            " OVERRIDING SYSTEM VALUE"
        } else {
            ""
        };
        let stmt = tx
            .prepare(&format!(
                "INSERT INTO yoi_catalog.{} ({}){identity} VALUES ({placeholders})",
                self.name,
                self.column_list()
            ))
            .await
            .map_err(unavailable)?;
        for row in rows {
            let args = row.iter().map(Cell::sql).collect::<Vec<_>>();
            tx.execute(&stmt, &args).await.map_err(unavailable)?;
        }
        Ok(())
    }

    async fn reconcile(&self, tx: &Transaction<'_>, expected: &Rows) -> Result<()> {
        let mut actual = Vec::new();
        for row in tx
            .query(
                &format!(
                    "SELECT {} FROM yoi_catalog.{}",
                    self.column_list(),
                    self.name
                ),
                &[],
            )
            .await
            .map_err(unavailable)?
        {
            let values = self
                .columns
                .iter()
                .enumerate()
                .map(|(i, (_, kind))| {
                    Ok(match kind {
                        Kind::Text | Kind::ReviewCapability => Cell::Text(row.try_get(i)?),
                        Kind::Bytes | Kind::Utf8Bytes => Cell::Bytes(row.try_get(i)?),
                        Kind::NullableBytes => Cell::NullableBytes(row.try_get(i)?),
                        Kind::Int => Cell::Int(row.try_get(i)?),
                        Kind::Int16 => Cell::Int16(row.try_get(i)?),
                        Kind::Int32 => Cell::Int32(row.try_get(i)?),
                        Kind::NullableInt32 => Cell::NullableInt32(row.try_get(i)?),
                        Kind::Flag => Cell::Flag(row.try_get(i)?),
                        Kind::Bool => Cell::Bool(row.try_get(i)?),
                    })
                })
                .collect::<std::result::Result<Vec<_>, tokio_postgres::Error>>()
                .map_err(unavailable)?;
            actual.push(values);
        }
        actual.sort_unstable();
        if &actual != expected {
            return Err(reject(format!(
                "PostgreSQL comparison mismatch in {}",
                self.name
            )));
        }
        Ok(())
    }
}

// Beyond the independently validated Subject Body Start aliases, limit admission
// to the ordinary bound Core Worker lifecycle. Registry and
// allocator rows never decide whether a reservation is completed: compensation
// may leave gaps and an unresolved reservation may have a registry projection.
fn validate_worker_snapshot(conn: &Connection) -> Result<()> {
    for (sql, reason) in [
        (
            "SELECT EXISTS(SELECT 1 FROM main.worker_create_reservations r
                WHERE NOT EXISTS (SELECT 1 FROM main.core_worker_launch_bindings l
                    WHERE (l.workspace_id,l.operation_id,l.runtime_id,l.worker_id) =
                          (r.workspace_id,r.allocation_key,r.runtime_id,r.worker_id))
                  AND NOT EXISTS (SELECT 1 FROM main.worker_create_operation_bindings b
                    WHERE (b.workspace_id,b.allocation_key)=(r.workspace_id,r.allocation_key)
                      AND 'manual:' || b.operation_id=r.allocation_key))",
            "unsupported SQLite Worker reservation without a matching legacy launch",
        ),
        (
            "SELECT EXISTS(SELECT 1 FROM main.core_worker_launch_bindings l
                WHERE length(l.caller_fingerprint)=0
                OR NOT EXISTS (SELECT 1 FROM main.worker_create_reservations r
                    WHERE (r.workspace_id,r.allocation_key,r.runtime_id,r.worker_id) =
                          (l.workspace_id,l.operation_id,l.runtime_id,l.worker_id))
                OR NOT EXISTS (SELECT 1 FROM main.core_worker_execution_grants g
                    WHERE (g.workspace_id,g.creation_operation_id,g.runtime_id,g.worker_id) =
                          (l.workspace_id,l.operation_id,l.runtime_id,l.worker_id))
                OR NOT EXISTS (SELECT 1 FROM main.workspace_runtime_bindings b
                    WHERE (b.workspace_id,b.runtime_id) = (l.workspace_id,l.runtime_id)))",
            "unsupported SQLite legacy launch relationship",
        ),
        (
            // Importing policy definitions does not port authorization at
            // dispatch, restore, or effect time. Never rebind even revoked
            // policy grants to account roots or lose their receipt identity.
            "SELECT EXISTS(SELECT 1 FROM main.core_worker_execution_grants g
                WHERE g.policy_id IS NOT NULL OR g.policy_authorization_key IS NOT NULL)",
            "SQLite policy-backed Core Worker grants require PostgreSQL policy-lineage authority; import would not preserve execution semantics",
        ),
        (
            "SELECT EXISTS(SELECT 1 FROM main.core_worker_execution_grants g
                WHERE NOT EXISTS (SELECT 1 FROM main.core_worker_launch_bindings l
                    WHERE (l.workspace_id,l.operation_id,l.runtime_id,l.worker_id) =
                          (g.workspace_id,g.creation_operation_id,g.runtime_id,g.worker_id)))",
            "unsupported SQLite Core Worker grant without a matching ordinary legacy launch",
        ),
        (
            // A recorded revocation cannot leave its grant active. Grants
            // may also be revoked by a lifecycle path with no such receipt.
            "SELECT EXISTS(SELECT 1 FROM main.core_worker_grant_revocations r
                JOIN main.core_worker_execution_grants g
                  ON (g.workspace_id,g.grant_id)=(r.workspace_id,r.grant_id)
                WHERE g.revoked IS NOT 1)",
            "SQLite Core Worker revocation receipt contradicts the grant state",
        ),
        (
            "SELECT EXISTS(SELECT 1 FROM main.worker_registry w
                WHERE NOT EXISTS (SELECT 1 FROM main.worker_create_reservations r
                    WHERE (r.workspace_id,r.runtime_id,r.worker_id) =
                          (w.workspace_id,w.runtime_id,w.worker_id)))",
            "unsupported SQLite Worker registry identity without a matching reservation",
        ),
        (
            "SELECT EXISTS(SELECT 1 FROM main.worker_singleton_owners s
                WHERE NOT EXISTS (SELECT 1 FROM main.worker_create_reservations r
                    WHERE (r.workspace_id,r.runtime_id,r.worker_id,r.singleton_key,r.singleton_generation) =
                          (s.workspace_id,s.runtime_id,s.worker_id,s.singleton_key,s.generation)))",
            "unsupported SQLite Worker singleton owner relationship",
        ),
        (
            // The owner pointer can advance after a removal. A nonterminal
            // reservation, however, must still fence the singleton key.
            "SELECT EXISTS(SELECT 1 FROM main.worker_create_reservations r
                WHERE r.state IN ('reserved','created')
                  AND (r.singleton_key IS NOT NULL OR r.singleton_generation IS NOT NULL)
                  AND NOT EXISTS (SELECT 1 FROM main.worker_singleton_owners s
                    WHERE (s.workspace_id,s.runtime_id,s.worker_id,s.singleton_key,s.generation) =
                          (r.workspace_id,r.runtime_id,r.worker_id,r.singleton_key,r.singleton_generation)))",
            "SQLite nonterminal Worker singleton reservation has no matching owner",
        ),
        (
            "SELECT EXISTS(SELECT 1 FROM main.worker_plugin_launches p
                WHERE p.plan_id IS NOT NULL OR NOT EXISTS (SELECT 1 FROM main.worker_create_reservations r
                    WHERE (r.workspace_id,r.runtime_id,r.worker_id) =
                          (p.workspace_id,p.runtime_id,p.worker_id)))",
            "unsupported SQLite Worker Plugin launch relationship or non-NULL plan",
        ),
        (
            // SQLite's delete trigger permits only the continued side to
            // outlive its registry endpoint; don't discard those records.
            "SELECT EXISTS(SELECT 1 FROM main.worker_control_grants g
                WHERE (g.continuation_side IS NOT 'controller' AND NOT EXISTS (SELECT 1 FROM main.worker_registry w
                    WHERE (w.workspace_id,w.runtime_id,w.worker_id) =
                          (g.workspace_id,g.controller_runtime_id,g.controller_worker_id)))
                   OR (g.continuation_side IS NOT 'recipient' AND NOT EXISTS (SELECT 1 FROM main.worker_registry w
                    WHERE (w.workspace_id,w.runtime_id,w.worker_id) =
                          (g.workspace_id,g.subject_runtime_id,g.subject_worker_id))))",
            "unsupported SQLite Worker control grant endpoint",
        ),
    ] {
        if conn.query_row(sql, [], |r| r.get::<_, bool>(0))? {
            return Err(reject(reason));
        }
    }

    let mut launches = conn.prepare(
        "SELECT g.workspace_id,g.grant_id,g.creation_operation_id,g.runtime_id,g.worker_id,
                g.grant_json,l.config_bundle_json,r.state,l.caller_fingerprint,r.request_fingerprint
           FROM main.core_worker_execution_grants g JOIN main.core_worker_launch_bindings l
             ON (l.workspace_id,l.operation_id) = (g.workspace_id,g.creation_operation_id)
           JOIN main.worker_create_reservations r
             ON (r.workspace_id,r.allocation_key) = (l.workspace_id,l.operation_id)",
    )?;
    let mut rows = launches.query([])?;
    while let Some(row) = rows.next()? {
        let grant: CoreWorkerExecutionGrant = decode_worker_json(
            &row.get::<_, String>(5)?,
            "core_worker_execution_grants.grant_json",
        )?;
        grant
            .validate()
            .map_err(|_| reject("invalid SQLite Core Worker grant"))?;
        if !matches!(&grant.source, CoreWorkerGrantSource::Account { .. })
            || grant.workspace_id != row.get::<_, String>(0)?
            || grant.grant_id != row.get::<_, String>(1)?
            || grant.creation_operation_id != row.get::<_, String>(2)?
            || grant.runtime_id != row.get::<_, String>(3)?
            || grant.worker_id != row.get::<_, String>(4)?
        {
            return Err(reject(
                "unsupported SQLite Core Worker grant provenance or identity",
            ));
        }
        let bundle: ConfigBundle = decode_worker_json(
            &row.get::<_, String>(6)?,
            "core_worker_launch_bindings.config_bundle_json",
        )?;
        let selector = if grant.profile.starts_with("builtin:") {
            ProfileSelector::Builtin(grant.profile.clone())
        } else {
            ProfileSelector::Named(grant.profile.clone())
        };
        if bundle.metadata.workspace_id != grant.workspace_id
            || bundle.metadata.digest != grant.profile_digest
            || bundle.computed_digest() != grant.profile_digest
            || !bundle.contains_profile(&selector)
        {
            return Err(reject(
                "SQLite legacy launch bundle does not match its grant",
            ));
        }

        // Historical reserved/removed rows are not eligible for a compatibility
        // response, even when they retain a key or a registry projection.
        if row.get::<_, String>(7)? == "created" {
            let worker = RuntimeWorkerRef::new(&grant.runtime_id, &grant.worker_id);
            let (registered, keyed): (bool, bool) = conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM main.worker_registry
                    WHERE workspace_id=?1 AND runtime_id=?2 AND worker_id=?3),
                        EXISTS(SELECT 1 FROM main.workspace_resource_keys
                    WHERE workspace_id=?1 AND resource_kind='worker' AND resource_id=?4)",
                rusqlite::params![
                    grant.workspace_id,
                    worker.runtime_id,
                    worker.worker_id,
                    worker_resource_id(&worker),
                ],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?;
            if !registered || !keyed {
                return Err(reject(
                    "SQLite completed Worker has no matching registration or resource key",
                ));
            }
            validate_imported_worker_initialization(conn, &grant.workspace_id, &grant.creation_operation_id)
                .map_err(|_| reject("SQLite completed Worker has missing or invalid Feature initialization evidence"))?;
            // Ordinary account creation supplied the same input fingerprint to
            // both owners; either row alone is insufficient replay evidence.
            if row.get::<_, Option<String>>(9)?.as_deref()
                != Some(row.get::<_, String>(8)?.as_str())
            {
                return Err(reject(
                    "SQLite completed Worker caller fingerprint differs from its reservation",
                ));
            }
        }
    }

    let mut controls = conn.prepare("SELECT permissions_json FROM main.worker_control_grants")?;
    let mut rows = controls.query([])?;
    while let Some(row) = rows.next()? {
        let _: Vec<String> = decode_worker_json(
            &row.get::<_, String>(0)?,
            "worker_control_grants.permissions_json",
        )?;
    }
    Ok(())
}

// Read the same plan shape as the SQLite owner. In particular, a failed or
// stale plan may have reached the Runtime, but is not a completion receipt.
fn validate_worker_removal_snapshot(conn: &Connection) -> Result<()> {
    for (sql, reason) in [
        (
            "SELECT EXISTS(SELECT 1 FROM main.worker_removal_operations r
              WHERE r.journal_removal_json IS NOT NULL OR NOT EXISTS (
                SELECT 1 FROM main.core_worker_launch_bindings l
                WHERE (l.workspace_id,l.runtime_id,l.worker_id)=(r.workspace_id,r.runtime_id,r.worker_id)))",
            "unsupported SQLite Worker removal outside the ordinary Worker lifecycle",
        ),
        (
            "SELECT EXISTS(SELECT 1 FROM main.worker_removal_operations r
              WHERE r.state='succeeded' AND (
                EXISTS (SELECT 1 FROM main.worker_registry w
                  WHERE (w.workspace_id,w.runtime_id,w.worker_id)=(r.workspace_id,r.runtime_id,r.worker_id))
                OR NOT EXISTS (SELECT 1 FROM main.worker_create_reservations s
                  WHERE (s.workspace_id,s.runtime_id,s.worker_id)=(r.workspace_id,r.runtime_id,r.worker_id)
                    AND s.state='removed')
                OR NOT EXISTS (SELECT 1 FROM main.worker_registry_projection_removals p
                  WHERE (p.workspace_id,p.runtime_id,p.worker_id)=(r.workspace_id,r.runtime_id,r.worker_id))))",
            "SQLite successful Worker removal contradicts retained registration or projection",
        ),
        (
            "SELECT EXISTS(SELECT 1 FROM main.worker_retention_audit_events e
              JOIN main.worker_removal_operations r USING (operation_id)
              WHERE e.workspace_id<>r.workspace_id)",
            "SQLite Worker removal audit references another Workspace",
        ),
        (
            "SELECT EXISTS(SELECT 1 FROM main.worker_session_archives a
              JOIN main.worker_removal_operations r USING (operation_id)
              WHERE (a.workspace_id,a.runtime_id,a.worker_id,a.policy_id,a.policy_digest)
                  <>(r.workspace_id,r.runtime_id,r.worker_id,r.policy_id,r.policy_digest)
                 OR a.archive_id IS NOT r.archive_id OR r.state<>'succeeded')",
            "SQLite Worker session archive does not match successful removal",
        ),
        (
            "SELECT EXISTS(SELECT 1 FROM main.worker_diagnostics_archives a
              JOIN main.worker_removal_operations r USING (operation_id)
              WHERE (a.workspace_id,a.runtime_id,a.worker_id,a.policy_id,a.policy_digest)
                  <>(r.workspace_id,r.runtime_id,r.worker_id,r.policy_id,r.policy_digest)
                 OR r.state<>'succeeded')",
            "SQLite Worker diagnostics archive does not match successful removal",
        ),
        (
            "SELECT EXISTS(SELECT 1 FROM main.worker_tombstones t
              JOIN main.worker_removal_operations r USING (operation_id)
              WHERE (t.workspace_id,t.runtime_id,t.worker_id,t.policy_id,t.policy_digest)
                  <>(r.workspace_id,r.runtime_id,r.worker_id,r.policy_id,r.policy_digest)
                 OR (t.archive_id IS NOT NULL AND t.archive_id IS NOT r.archive_id)
                 OR r.state<>'succeeded')",
            "SQLite Worker tombstone does not match successful removal",
        ),
        (
            "SELECT EXISTS(SELECT 1 FROM main.worker_session_archive_observe_grants g
              JOIN main.worker_session_archives a USING (archive_id)
              WHERE (g.workspace_id,g.subject_runtime_id,g.subject_worker_id)
                  <>(a.workspace_id,a.runtime_id,a.worker_id))",
            "SQLite Worker archive observation grant does not match its subject",
        ),
    ] {
        if conn.query_row(sql, [], |r| r.get::<_, bool>(0))? {
            return Err(reject(reason));
        }
    }
    let mut plans = conn.prepare("SELECT blockers_json FROM main.worker_removal_operations")?;
    let mut rows = plans.query([])?;
    while let Some(row) = rows.next()? {
        let _: Vec<crate::retention::WorkerRemovalBlocker> = decode_worker_json(
            &row.get::<_, String>(0)?,
            "worker_removal_operations.blockers_json",
        )?;
    }
    Ok(())
}

// Validate typed content without replacing the exact original JSON in the snapshot.
fn decode_worker_json<T: serde::de::DeserializeOwned>(raw: &str, column: &str) -> Result<T> {
    serde_json::from_str(raw).map_err(|_| reject(format!("invalid SQLite JSON in {column}")))
}

fn validate_related_workers(conn: &Connection) -> Result<()> {
    use ticket::{TicketRelatedWorkerAddRequest, TicketRelatedWorkerProvenance};

    let mut stmt = conn.prepare(
        "SELECT workspace_id,record_id,runtime_id,worker_id,provenance_json,operation_key,
                input_json,source_context_json,actor,ticket_id FROM main.typed_ticket_related_workers",
    )?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let workspace: String = row.get(0)?;
        let record: String = row.get(1)?;
        let invalid = |reason: &str| {
            reject(format!(
                "SQLite related Worker {workspace:?}/{record:?}: {reason}"
            ))
        };
        let provenance: TicketRelatedWorkerProvenance =
            serde_json::from_str(&row.get::<_, String>(4)?)
                .map_err(|_| invalid("invalid provenance"))?;
        let TicketRelatedWorkerProvenance::Added { operation_key } = provenance else {
            // The source schema excludes replay evidence on Historical records.
            // Their association is deliberately independent of live Workers.
            continue;
        };
        let runtime_id: String = row.get(2)?;
        let worker_id: String = row.get(3)?;
        let stored_key: Option<String> = row.get(5)?;
        let input: String = row.get(6)?;
        let source: String = row.get(7)?;
        let request: TicketRelatedWorkerAddRequest =
            serde_json::from_str(&input).map_err(|_| invalid("invalid replay input"))?;
        if stored_key.as_deref() != Some(&operation_key)
            || request.operation_key != operation_key
            || request.runtime_id != runtime_id
            || request.worker_id != worker_id
            || serde_json::to_string(&request).ok().as_deref() != Some(&input)
        {
            return Err(invalid("replay input differs from the saved association"));
        }
        // The old backend stores exactly the serialized object supplied by its
        // authenticated caller. Compare the encoding, not current authority.
        let context: serde_json::Value =
            serde_json::from_str(&source).map_err(|_| invalid("invalid source context"))?;
        if !context.as_object().is_some_and(|fields| !fields.is_empty())
            || serde_json::to_string(&context).ok().as_deref() != Some(&source)
        {
            return Err(invalid("invalid source context"));
        }
        let actor: String = row.get(8)?;
        let ticket: String = row.get(9)?;
        request
            .validate_identity(&workspace, &ticket, &actor)
            .map_err(|error| invalid(&format!("invalid replay identity: {error}")))?;
        if !related_worker_source_matches_actor(&context, &source, &actor) {
            return Err(invalid("saved source context differs from adding actor"));
        }
    }
    Ok(())
}

fn related_worker_source_matches_actor(
    context: &serde_json::Value,
    raw: &str,
    actor: &str,
) -> bool {
    // Reconstruct both products of the old Host encoder. Replay compares the
    // entire serialized context, not only the fields used in the actor label.
    let field = |key| context.get(key).and_then(serde_json::Value::as_str);
    let source = match field("kind") {
        Some("worker") => {
            field("runtime_id")
                .zip(field("worker_id"))
                .map(|(runtime_id, worker_id)| RelatedWorkerAddSource::Worker {
                    runtime_id,
                    worker_id,
                })
        }
        Some("user") => field("account_id")
            .zip(field("user_id"))
            .map(|(account_id, user_id)| RelatedWorkerAddSource::User {
                account_id,
                user_id,
            }),
        // Other Ticket backend callers can use non-Host source formats.
        _ => return !actor.starts_with("worker:") && !actor.starts_with("workspace-user:"),
    };
    source
        .and_then(|source| source.saved().ok())
        .is_some_and(|(source, expected_actor)| {
            actor == expected_actor && serde_json::to_string(&source).ok().as_deref() == Some(raw)
        })
}

fn validate_user_notifications(conn: &Connection, lifecycle_checked: bool) -> Result<()> {
    // A personal delivery is already settled only when the original Inbox row
    // exists and matches the saved Ticket facts. Do not turn an unpaired
    // delivery into a new notification, even when the recipient still exists.
    // The insert trigger records a newly allocated notification before another
    // notification can be allocated. Read changes and deletion can leave gaps.
    let mismatch: Option<String> = conn.query_row(
        "WITH matched AS (
            SELECT n.id,s.sequence
            FROM main.user_notifications n
            JOIN main.notification_sources s ON s.workspace_id=n.workspace_id AND s.input_event_id=n.source_event_id
            JOIN main.notification_decisions d ON d.source_sequence=s.sequence
            JOIN main.typed_ticket_events e ON e.workspace_id=s.workspace_id AND e.ticket_id=s.ticket_id AND e.event_index=s.event_index
            WHERE n.source_domain='ticket_user_mention' AND s.role='conversation_user'
              AND s.kind='comment' AND s.mr_owner_operation_id='' AND d.disposition IN ('deliver','suppress')
              AND json_extract(s.facts_json,'$.principal_kind')='user'
              AND json_extract(s.facts_json,'$.principal_id')=n.account_id
              AND json_extract(s.facts_json,'$.conversation.post_ref')=e.event_ref AND e.kind='comment'
              AND json_extract(n.target_json,'$.kind')='ticket_post'
              AND json_extract(n.target_json,'$.ticket_id')=s.ticket_id
              AND json_extract(n.target_json,'$.event_ref')=e.event_ref AND n.at=e.at
        ), change_history AS (
            SELECT notification_id,count(*) AS entries,min(sequence) AS first_sequence
            FROM main.user_notification_changes GROUP BY notification_id
        ), creation_order AS (
            SELECT c.first_sequence,lag(c.first_sequence) OVER (ORDER BY n.id) AS previous_first
            FROM main.user_notifications n JOIN change_history c ON c.notification_id=n.id
        )
        SELECT CASE
          WHEN EXISTS(SELECT 1 FROM main.notification_sources s
             LEFT JOIN main.notification_decisions d ON d.source_sequence=s.sequence
             WHERE s.role<>'backend_job'
               AND NOT (?1 AND s.role='worker_lifecycle') AND (d.disposition IS NULL OR (d.disposition<>'suppress' AND
                (d.disposition<>'deliver' OR s.role<>'conversation_user' OR NOT EXISTS(
                    SELECT 1 FROM matched m WHERE m.sequence=s.sequence)))))
          THEN 'unsupported unsettled SQLite Ticket notification; missing compatible saved User notification'
          WHEN EXISTS(SELECT 1 FROM main.user_notifications n
             WHERE n.id<=0 OR (SELECT count(*) FROM matched m WHERE m.id=n.id)<>1)
          THEN 'unsupported SQLite User notification source or target'
          WHEN EXISTS(SELECT 1 FROM main.user_notification_changes c JOIN main.user_notifications n ON n.id=c.notification_id
             WHERE c.sequence<=0 OR c.workspace_id<>n.workspace_id OR c.account_id<>n.account_id)
          THEN 'SQLite User notification change scope or sequence mismatch'
          WHEN EXISTS(SELECT 1 FROM main.user_notifications n
             LEFT JOIN change_history c ON c.notification_id=n.id
             WHERE COALESCE(c.entries,0) <> CASE WHEN n.read_at IS NULL THEN 1 ELSE 2 END)
          THEN 'SQLite User notification change history mismatch'
          WHEN EXISTS(SELECT 1 FROM creation_order WHERE first_sequence<=previous_first)
          THEN 'SQLite User notification creation order mismatch'
        END",
        [lifecycle_checked], |row| row.get(0),
    )?;
    mismatch.map_or(Ok(()), |reason| Err(reject(reason)))
}

type RawTicketMetadata = BTreeMap<(String, String), BTreeMap<String, String>>;

fn read_ticket_raw_metadata(conn: &Connection) -> Result<RawTicketMetadata> {
    let mut shape = conn.prepare("SELECT name FROM pragma_table_xinfo(?1, 'main')")?;
    let columns = shape
        .query_map([TICKET_RAW_FRONTMATTER], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<BTreeSet<_>>>()?;
    if columns.iter().map(String::as_str).collect::<BTreeSet<_>>()
        != BTreeSet::from(["workspace_id", "ticket_id", "key", "value"])
    {
        return Err(reject(
            "unsupported SQLite columns in typed_ticket_raw_frontmatter",
        ));
    }
    let mut statement = conn.prepare(
        "SELECT workspace_id,ticket_id,key,value FROM main.typed_ticket_raw_frontmatter",
    )?;
    let mut query = statement.query([])?;
    let mut metadata = RawTicketMetadata::new();
    while let Some(row) = query.next()? {
        let text = |column| {
            row.get::<_, String>(column).map_err(|_| {
                reject(format!(
                    "unrepresentable SQLite value in {TICKET_RAW_FRONTMATTER}.{column}"
                ))
            })
        };
        let fields = metadata
            .entry((text("workspace_id")?, text("ticket_id")?))
            .or_default();
        if fields.insert(text("key")?, text("value")?).is_some() {
            return Err(reject(
                "duplicate key in SQLite typed_ticket_raw_frontmatter",
            ));
        }
    }
    Ok(metadata)
}

struct Snapshot {
    tables: Vec<Rows>,
    lifecycle: lifecycle_notifications::Snapshot,
    device_login: device_login::Authorizations,
    ticket_operations: Vec<Rows>,
    service: service_import::ServiceState,
    outbox_next: i64,
    notification_next: i64,
    notification_failure_next: i64,
    notification_preparation_failure_next: i64,
    user_notification_next: i64,
    user_notification_change_next: i64,
    drive_grant_watermark: Option<i64>,
    mr_source_next: i64,
    external_workdir_observation_next: i64,
}

enum LifecycleImport<'a> {
    Archive,
    StoppedSource,
    WithReceipts(&'a [FencedLifecycleReceiptSource]),
}

impl Snapshot {
    fn read(path: &Path) -> Result<Self> {
        Self::read_with_subjects(path, &[])
    }

    fn read_with_subjects(
        path: &Path,
        native_subjects: &[subjektiv::SubjektivStore],
    ) -> Result<Self> {
        Self::read_with_subjects_and_placement(path, native_subjects, None)
    }

    fn read_with_subjects_and_placement(
        path: &Path,
        native_subjects: &[subjektiv::SubjektivStore],
        data_root: Option<&Path>,
    ) -> Result<Self> {
        Self::read_with_lifecycle(path, native_subjects, data_root, None)
    }

    fn read_with_lifecycle(
        path: &Path,
        native_subjects: &[subjektiv::SubjektivStore],
        data_root: Option<&Path>,
        original_runtimes: Option<&[FencedLifecycleReceiptSource]>,
    ) -> Result<Self> {
        Self::read_snapshot(
            path,
            native_subjects,
            data_root,
            match original_runtimes {
                Some(sources) => LifecycleImport::WithReceipts(sources),
                None => LifecycleImport::Archive,
            },
            None,
        )
    }

    fn read_snapshot(
        path: &Path,
        native_subjects: &[subjektiv::SubjektivStore],
        data_root: Option<&Path>,
        mode: LifecycleImport<'_>,
        captured_subjects: Option<&mut subject_import::CapturedSubjects<'_>>,
    ) -> Result<Self> {
        let conn = open_archive(path)?;
        let lifecycle_checked = !matches!(mode, LifecycleImport::Archive);
        let lifecycle = match mode {
            LifecycleImport::WithReceipts(sources) => {
                lifecycle_notifications::Snapshot::read(&conn, Some(sources))?
            }
            LifecycleImport::StoppedSource => lifecycle_notifications::Snapshot::read(&conn, None)?,
            LifecycleImport::Archive => {
                lifecycle_notifications::reject_unproven_acceptances(&conn)?;
                lifecycle_notifications::Snapshot::default()
            }
        };
        let mut mapped = imported_tables()
            .chain(TICKET_OPERATION_TABLES)
            .filter_map(|t| match t.source {
                Source::Table(name) | Source::TableWithRowid(name, _) => Some(name),
                Source::WorkspaceIdentityBindings
                | Source::LegacyJobKeys
                | Source::ProjectionDiagnosticWatermark
                | Source::Empty => None,
            })
            .collect::<Vec<_>>();
        mapped.extend([
            device_login::SOURCE,
            plugin_data::SQLITE_HOLDERS,
            TICKET_RAW_FRONTMATTER,
        ]);
        mapped.extend(service_import::TABLES.iter().map(|table| table.name));
        if lifecycle_checked {
            mapped.push("worker_lifecycle_scan_offers");
        }
        require_supported_inventory_with_lifecycle(
            &conn,
            &mapped,
            &[
                OUTBOX,
                DRIVE_GRANTS,
                NOTIFICATION_SOURCE,
                notification_history::FAILURES,
                notification_history::PREPARATION_FAILURES,
                USER_NOTIFICATIONS,
                USER_NOTIFICATION_CHANGES,
                mr_import::SOURCE_OBSERVATIONS,
                worker_runtime_diagnostics::PROJECTION_DIAGNOSTICS,
            ],
            lifecycle_checked,
        )?;
        configuration::validate(&conn)?;
        legacy_assets::validate(&conn)?;
        subject_deletion::validate(&conn)?;
        removal_receipts::validate(&conn)?;
        external_workdir::validate(&conn)?;
        flow_sources::validate(&conn)?;
        plugin_data::validate(&conn)?;
        passkey::validate(&conn)?;
        runtime_enrollment::validate(&conn)?;
        crate::repository_access::sqlite_archive::validate(&conn, data_root)?;
        for (sql, reason) in [
            (
                "SELECT NOT EXISTS (SELECT 1 FROM main.workspaces) OR NOT EXISTS (SELECT 1 FROM main.typed_tickets)",
                "expected existing SQLite Workspaces and Tickets",
            ),
            (
                "SELECT EXISTS(SELECT 1 FROM main.workspaces WHERE state <> 'active')",
                "unsupported Workspace lifecycle state",
            ),
            (
                "SELECT EXISTS(SELECT 1 FROM main.workspace_signing_identities WHERE state <> 'active') OR EXISTS(SELECT 1 FROM main.workspace_signing_identity_provisioning_operations WHERE state <> 'completed')",
                "unsupported pending Workspace signing material",
            ),
            (
                "SELECT EXISTS(SELECT 1 FROM main.workspace_resource_keys WHERE resource_kind NOT IN ('ticket','worker'))
                     OR EXISTS(SELECT 1 FROM main.workspace_resource_key_counters WHERE resource_kind NOT IN ('ticket','worker'))",
                "unsupported resource allocation other than Ticket or Worker",
            ),
            (
                // Source preflight checks the counter against surviving keys.
                // A surviving Worker key must also have the allocator's spelling.
                "SELECT EXISTS(SELECT 1 FROM main.workspace_resource_keys
                               WHERE resource_kind='worker' AND resource_key <> 'W-' || sequence)",
                "unsupported Worker resource key spelling",
            ),
            (
                // SQLite 157 does not constrain these pairs as strictly as PG.
                "SELECT EXISTS(SELECT 1 FROM main.workspace_worker_retention_policy_snapshots
                  WHERE (archive_retention_kind='forever' AND archive_retention_seconds IS NOT NULL)
                     OR (archive_retention_kind='for_seconds' AND (archive_retention_seconds IS NULL OR archive_retention_seconds <= 0))
                     OR (diagnostics_disposition='purge' AND diagnostics_retention_seconds IS NOT NULL)
                     OR (diagnostics_disposition='retain' AND (diagnostics_retention_seconds IS NULL OR diagnostics_retention_seconds <= 0)))",
                "unsupported SQLite Worker retention duration"
            ),
            (
                "SELECT EXISTS(SELECT 1 FROM main.workspace_drive_grants WHERE grant_id <= 0)",
                "unsupported nonpositive SQLite Drive grant ID",
            ),
            (
                "SELECT EXISTS(SELECT 1 FROM main.typed_ticket_service_outbox o WHERE o.sequence <= 0 OR NOT EXISTS (SELECT 1 FROM main.workspaces w WHERE w.workspace_id=o.workspace_id))",
                "unsupported Ticket outbox sequence or Workspace",
            ),
            (
                "SELECT EXISTS(SELECT 1 FROM main.notification_sources s
                    WHERE s.sequence <= 0
                       OR (s.ticket_id IS NULL) <> (s.role IN ('backend_job','worker_lifecycle')))",
                "unsupported notification source role/scope or nonpositive sequence",
            ),
            (
                "SELECT EXISTS(SELECT 1 FROM main.notification_decisions d
                        JOIN main.notification_sources s ON s.sequence=d.source_sequence
                        WHERE d.workspace_id<>s.workspace_id)",
                "notification decision belongs to a different Workspace than its source",
            ),
        ] {
            if conn.query_row(sql, [], |r| r.get::<_, bool>(0))? {
                return Err(reject(reason));
            }
        }
        if !lifecycle_checked
            && conn.query_row("SELECT EXISTS(SELECT 1 FROM main.notification_sources WHERE role='worker_lifecycle')", [], |r| r.get::<_, bool>(0))?
        {
            return Err(reject("unsupported notification source role/scope or nonpositive sequence"));
        }
        // A workspace_identity binding is preserved verbatim and separately
        // marked as legacy, including when revoked. The original embedded
        // binding keeps its existing shape and is not marked.
        let unsupported_binding: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM main.workspace_runtime_bindings
                WHERE CASE WHEN runtime_id = ?1
                    THEN base_url <> 'in-process://embedded'
                      OR authentication_mode <> 'legacy_server_issuer'
                    ELSE base_url = 'in-process://embedded'
                      OR authentication_mode <> 'workspace_identity' END)",
            [EMBEDDED_RUNTIME_ID],
            |r| r.get(0),
        )?;
        if unsupported_binding {
            return Err(reject(
                "unsupported SQLite Runtime binding identity or mode",
            ));
        }
        job_import::validate(&conn)?;
        legacy_recording_integrity::validate(&conn)?;
        job_recovery_history::validate(&conn)?;
        let tables = imported_tables()
            .map(|t| t.read(&conn))
            .collect::<Result<_>>()?;
        mr_import::validate(&conn)?;
        implementation_results::validate(&conn)?;
        let active_start_subjects = feature_create::validate(&conn)?;
        subject_import::validate(
            &conn,
            native_subjects,
            captured_subjects,
            &active_start_subjects,
        )?;
        // Lifecycle sources use the separately checked fixed delivery ledger.
        validate_user_notifications(&conn, lifecycle_checked)?;
        ticket_history::validate(&conn)?;
        validate_related_workers(&conn)?;
        ticket_notifications::validate(&conn)?;
        ticket_receipts::validate(&conn)?;
        remaining::validate(&conn, data_root)?;
        validate_worker_snapshot(&conn)?;
        launch_config_grants::validate(&conn)?;
        validate_worker_removal_snapshot(&conn)?;
        // The source watermark, not MAX(retained sequence), determines the next
        // allocation even after higher rows were deleted. Preflight validates it.
        let watermark = |table: &str| -> Result<Option<i64>> {
            Ok(conn
                .query_row(
                    "SELECT seq FROM main.sqlite_sequence WHERE name=?1",
                    [table],
                    |r| r.get(0),
                )
                .optional()?)
        };
        let service = service_import::ServiceState::read(&conn)?;
        let outbox_next = service.outbox_next(watermark(OUTBOX)?)?;
        Ok(Self {
            tables,
            lifecycle,
            service,
            device_login: device_login::Authorizations::read(&conn)?,
            ticket_operations: TICKET_OPERATION_TABLES
                .iter()
                .map(|t| t.read(&conn))
                .collect::<Result<_>>()?,
            outbox_next,
            notification_next: watermark(NOTIFICATION_SOURCE)?.unwrap_or(0) + 1,
            notification_failure_next: watermark(notification_history::FAILURES)?.unwrap_or(0) + 1,
            notification_preparation_failure_next: watermark(
                notification_history::PREPARATION_FAILURES,
            )?
            .unwrap_or(0)
                + 1,
            user_notification_next: watermark(USER_NOTIFICATIONS)?.unwrap_or(0) + 1,
            user_notification_change_next: watermark(USER_NOTIFICATION_CHANGES)?.unwrap_or(0) + 1,
            drive_grant_watermark: watermark(DRIVE_GRANTS)?,
            mr_source_next: watermark(mr_import::SOURCE_OBSERVATIONS)?.unwrap_or(0) + 1,
            external_workdir_observation_next: external_workdir::next_observation(&conn)?,
        })
    }

    async fn import(
        &self,
        endpoint: CatalogEndpoint<'_>,
        before_reconcile: impl AsyncFnOnce(&Transaction<'_>) -> Result<()>,
    ) -> Result<()> {
        self.import_checked(endpoint, before_reconcile, async |_| Ok(()))
            .await
    }

    async fn verify_readonly(
        &self,
        endpoint: CatalogEndpoint<'_>,
        placement: Option<&super::super::drive::Placement>,
        physical_database: Option<super::super::PgDatabaseIdentity>,
    ) -> Result<()> {
        let id = endpoint.catalog_id.to_string();
        let mut store = import_store(endpoint)?;
        store.0.physical_database = physical_database;
        store
            .0
            .transact(async |tx| {
                tx.batch_execute("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ, READ ONLY")
                    .await
                    .map_err(unavailable)?;
                self.validate_ticket_read_shapes(tx).await?;
                self.reconcile(tx, &id).await?;
                if super::super::drive::read_placement(tx).await?.as_ref() != placement {
                    return Err(reject(
                        "PostgreSQL target native placement does not match the configuration",
                    ));
                }
                Ok(())
            })
            .await
    }

    async fn import_checked<T>(
        &self,
        endpoint: CatalogEndpoint<'_>,
        before_reconcile: impl AsyncFnOnce(&Transaction<'_>) -> Result<()>,
        before_commit: impl AsyncFnOnce(&Transaction<'_>) -> Result<T>,
    ) -> Result<T> {
        let id = endpoint.catalog_id.to_string();
        let store = import_store(endpoint)?;
        store
            .0
            .transact(async |tx| {
                self.validate_ticket_read_shapes(tx).await?;
                initialize_import(tx, &id).await?;
                let has_ticket_operations = self.check_ticket_operation_destination(tx).await?;
                let has_mr_events = imported_tables().zip(&self.tables).any(|(table, rows)| {
                    table.name == mr_import::THREAD_EVENTS && !rows.is_empty()
                });
                if has_mr_events {
                    mr_import::defer_thread_fk(tx).await?;
                }
                let has_external_grants =
                    imported_tables().zip(&self.tables).any(|(table, rows)| {
                        table.name == external_workdir::GRANTS && !rows.is_empty()
                    });
                for (table, rows) in imported_tables().zip(&self.tables) {
                    // On the fresh, uncommitted catalog, preserve saved dependent
                    // rows instead of creating notification changes or key references.
                    let trigger = match table.name {
                        USER_NOTIFICATIONS => Some("user_notification_created"),
                        "passkey_credentials" => Some("passkey_metadata_insert"),
                        // This is a copy of the source ledger, not a new attach.
                        // Preflight checked the saved owner including terminal
                        // grants already fenced while an attachment still exists.
                        "worker_workdir_links" if has_external_grants => {
                            Some("external_workdir_attach_fence_and_owner")
                        }
                        // Preserve existing pre-allocation rejection proof,
                        // validated against the old transition's invariant.
                        "backend_job_attempts" => Some("backend_job_attempt_evidence"),
                        implementation_results::RESULTS => {
                            Some("notification_implementation_result")
                        }
                        _ => None,
                    }
                    .filter(|_| !rows.is_empty());
                    if let Some(trigger) = trigger {
                        tx.batch_execute(&format!(
                            "ALTER TABLE yoi_catalog.{} DISABLE TRIGGER {trigger}",
                            table.name
                        ))
                        .await
                        .map_err(unavailable)?;
                    }
                    mr_import::insert_table(tx, table, rows).await?;
                    if let Some(trigger) = trigger {
                        tx.batch_execute(&format!(
                            "ALTER TABLE yoi_catalog.{} ENABLE TRIGGER {trigger}",
                            table.name
                        ))
                        .await
                        .map_err(unavailable)?;
                    }
                }
                if has_mr_events {
                    mr_import::restore_thread_fk(tx).await?;
                }
                if has_ticket_operations {
                    for (table, rows) in TICKET_OPERATION_TABLES.iter().zip(&self.ticket_operations)
                    {
                        table.insert(tx, rows).await?;
                    }
                }
                self.lifecycle.insert(tx).await?;
                self.service.insert(tx).await?;
                self.device_login.insert(tx).await?;
                // Unlike setval(), RESTART is transactional. No sequence or table
                // is made available before the rows and watermark have reconciled.
                for (sequence, next, _) in self.allocators() {
                    tx.batch_execute(&format!("ALTER SEQUENCE {sequence} RESTART WITH {next}"))
                        .await
                        .map_err(unavailable)?;
                }
                if let Some(watermark) = self.drive_grant_watermark {
                    tx.execute(
                        "INSERT INTO yoi_catalog.legacy_drive_grant_allocator VALUES (TRUE, $1)",
                        &[&watermark],
                    )
                    .await
                    .map_err(unavailable)?;
                }
                // Fail with the entire import still private if any dependent
                // history row or current id does not reconcile.
                tx.batch_execute("SET CONSTRAINTS ALL IMMEDIATE")
                    .await
                    .map_err(unavailable)?;
                before_reconcile(tx).await?;
                self.reconcile(tx, &id).await?;
                before_commit(tx).await
            })
            .await
    }

    async fn validate_ticket_read_shapes(&self, tx: &Transaction<'_>) -> Result<()> {
        let Some((_, rows)) = TABLES
            .iter()
            .zip(&self.tables)
            .find(|(table, _)| table.name == LEGACY_WORKFLOW)
        else {
            return Err(reject("missing legacy Workflow table mapping"));
        };
        if rows.is_empty() {
            return Ok(());
        }
        // List and detail cast the *entire* saved text to jsonb, then decode
        // its typed handoff. Use that same PG parser before schema setup or
        // reconciliation; Rust JSON can represent values that jsonb rejects.
        let cast = tx
            .prepare("SELECT ($1::text::jsonb) IS NOT NULL")
            .await
            .map_err(unavailable)?;
        for row in rows {
            let [
                Cell::Text(Some(workspace)),
                Cell::Text(Some(ticket)),
                Cell::Text(Some(raw)),
            ] = row.as_slice()
            else {
                return Err(reject("invalid SQLite legacy Workflow snapshot row"));
            };
            serde_json::from_str::<ticket::TicketLegacyWorkflowSnapshot>(raw).map_err(|_| {
                reject(format!(
                    "invalid SQLite legacy Workflow snapshot for {workspace:?}/{ticket:?}"
                ))
            })?;
            if let Err(error) = tx.query_one(&cast, &[raw]).await {
                if error
                    .code()
                    .is_some_and(|code| code.code().starts_with("22"))
                {
                    return Err(reject(format!(
                        "SQLite legacy Workflow snapshot is not representable as PostgreSQL jsonb for {workspace:?}/{ticket:?}"
                    )));
                }
                return Err(unavailable(error));
            }
        }
        Ok(())
    }

    async fn reconcile(&self, tx: &Transaction<'_>, id: &str) -> Result<()> {
        check_catalog(tx, id).await?;
        job_import::reconcile_native_columns(tx).await?;
        self.device_login.reconcile(tx).await?;
        if tx
            .query_one(
                "SELECT EXISTS (SELECT 1 FROM yoi_catalog.plugin_effect_receipts WHERE native_admission)",
                &[],
            )
            .await
            .map_err(unavailable)?
            .try_get::<_, bool>(0)
            .map_err(unavailable)?
        {
            return Err(reject("PostgreSQL comparison mismatch in Plugin effect admission provenance"));
        }

        for (table, rows) in imported_tables().zip(&self.tables) {
            table.reconcile(tx, rows).await?;
        }
        if self.check_ticket_operation_destination(tx).await? {
            for (table, rows) in TICKET_OPERATION_TABLES.iter().zip(&self.ticket_operations) {
                table.reconcile(tx, rows).await?;
            }
        }
        self.lifecycle.reconcile(tx).await?;
        self.service.reconcile(tx).await?;
        for (sequence, expected_next, name) in self.allocators() {
            let row = tx
                .query_one(&format!("SELECT last_value,is_called FROM {sequence}"), &[])
                .await
                .map_err(unavailable)?;
            let next: i64 = row.try_get(0).map_err(unavailable)?;
            let called: bool = row.try_get(1).map_err(unavailable)?;
            if next != expected_next || called {
                return Err(reject(format!(
                    "PostgreSQL comparison mismatch in {name} allocator"
                )));
            }
        }
        let drive_grant_watermark = tx
            .query_opt(
                "SELECT sqlite_high_watermark FROM yoi_catalog.legacy_drive_grant_allocator",
                &[],
            )
            .await
            .map_err(unavailable)?
            .map(|row| row.try_get::<_, i64>(0))
            .transpose()
            .map_err(unavailable)?;
        if drive_grant_watermark != self.drive_grant_watermark {
            return Err(reject(
                "PostgreSQL comparison mismatch in legacy Drive grant allocator",
            ));
        }
        Ok(())
    }

    fn allocators(&self) -> [(&'static str, i64, &'static str); 9] {
        [
            (OUTBOX_SEQUENCE, self.outbox_next, "Ticket outbox"),
            (
                external_workdir::OBSERVATION_SEQUENCE,
                self.external_workdir_observation_next,
                external_workdir::OBSERVATIONS,
            ),
            (
                NOTIFICATION_SEQUENCE,
                self.notification_next,
                "notification source",
            ),
            (
                notification_history::FAILURE_SEQUENCE,
                self.notification_failure_next,
                "legacy notification failure",
            ),
            (
                notification_history::PREPARATION_FAILURE_SEQUENCE,
                self.notification_preparation_failure_next,
                "legacy notification preparation failure",
            ),
            (
                USER_NOTIFICATION_SEQUENCE,
                self.user_notification_next,
                "User notification",
            ),
            (
                USER_NOTIFICATION_CHANGE_SEQUENCE,
                self.user_notification_change_next,
                "User notification change",
            ),
            (
                mr_import::SOURCE_SEQUENCE,
                self.mr_source_next,
                "MR source observation",
            ),
            self.service.allocator(),
        ]
    }

    // Adopted Drive v12 has neither receipt table. Require
    // the pair before importing any part of an archive with Ticket receipts.
    // Never infer support from a version assigned to another migration.
    async fn check_ticket_operation_destination(&self, tx: &Transaction<'_>) -> Result<bool> {
        let row = tx
            .query_one(
                "SELECT to_regclass('yoi_catalog.workspace_tag_operations') IS NOT NULL,
                        to_regclass('yoi_catalog.typed_ticket_parent_operations') IS NOT NULL",
                &[],
            )
            .await
            .map_err(unavailable)?;
        match (
            row.try_get(0).map_err(unavailable)?,
            row.try_get(1).map_err(unavailable)?,
        ) {
            (true, true) => Ok(true),
            (false, false) if self.ticket_operations.iter().all(Vec::is_empty) => Ok(false),
            _ => Err(reject(
                "PostgreSQL Ticket operation receipt tables are not both installed",
            )),
        }
    }
}

#[cfg(all(
    test,
    feature = "test-support",
    feature = "postgres-catalog-validation"
))]
#[path = "sqlite_workspace_import_tests.rs"]
mod tests;
