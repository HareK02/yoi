//! Assignment grants rooted in a Subject body. The caller owns the native
//! Subject writer fence and the PostgreSQL transaction through admission; these
//! helpers neither acquire a native writer nor persist a new Worker binding.

use std::collections::HashSet;

use feature_permissions::{PermissionAssignment, PermissionHost, PermissionKey};
use server_api::authorization::{
    CoreWorkerExecutionGrant, CoreWorkerGrantParent, CoreWorkerGrantSource, CurrentSubjectPolicy,
    PermissionReferenceEncoding, PermissionResource, ScopedPermission,
};
use subjektiv::{SubjectState, SubjektivStore};
use tokio_postgres::Transaction;
use worker::feature::permissions::FeaturePermissionRegistry;

use super::{
    catalog::PostgresCatalog,
    subject_lifecycle::subject_release_pending,
    subject_policy, unavailable,
    worker_lifecycle::lock_worker_authority,
    worker_ticket::{current_core_grant, current_worker_origin},
    workspace_bootstrap::read_config,
};
use crate::{
    Error, Result,
    auth::new_id,
    config_adoption::worker_assignment_from_state,
    config_source::WorkspaceConfigState,
    policy_config,
    server::{subjektiv_store_error, subjektiv_worker_initialization::subject_body_connection},
    subject_policy::{canonical_allows, key_allowed_with_host},
    worker_source::VerifiedRuntimeRequestSource,
};

const WORKER_CREATE: &str = "worker.create";
const MAX_GRANT_DEPTH: usize = 64;

fn denied(reason: impl Into<String>) -> Error {
    Error::WorkspacePermissionDenied(reason.into())
}

/// Prepare an unbound grant for the exact current signed Worker. The caller
/// fills `worker_id` and binds the reservation atomically in this transaction.
/// A replay must use the already saved binding, not prepare a new grant.
#[allow(clippy::too_many_arguments)]
pub(super) async fn prepare_subject_assignment(
    tx: &Transaction<'_>,
    catalog: &PostgresCatalog,
    workspace: &str,
    source: &VerifiedRuntimeRequestSource,
    native: &SubjektivStore,
    explicit: Option<&PermissionAssignment>,
    destination_runtime: &str,
    profile: &str,
    profile_digest: &str,
    operation_id: &str,
) -> Result<CoreWorkerExecutionGrant> {
    let worker = source
        .worker_id
        .as_deref()
        .ok_or_else(|| denied("Worker assignment requires a signed Worker origin"))?;
    let runtime = source.runtime_id.as_str();
    lock_worker_authority(tx, workspace, worker).await?;
    let origin = current_worker_origin(
        tx,
        workspace,
        runtime,
        worker,
        &source.authentication_binding_id,
        false,
    )
    .await?;

    let current_grant =
        current_core_grant(tx, workspace, runtime, worker, &origin.allocation).await?;
    let (parent, subject, grants, policies) = match current_grant {
        Some(grant) => {
            let lineage = load_lineage(tx, workspace, &grant).await?;
            let policies = lineage.current_policies(tx, workspace, native).await?;
            let parent = CoreWorkerGrantParent::WorkerGrant {
                grant_id: grant.grant_id,
                runtime_id: runtime.into(),
                worker_id: worker.into(),
            };
            (parent, lineage.subject, lineage.grants, policies)
        }
        None => {
            require_native_scope(native, workspace)?;
            // Native scoped grants (and their deletion fence) are not a path
            // to a key-only assignment, even if a body lease is also present.
            if native
                .worker_execution_grant(runtime, worker)
                .map_err(subjektiv_store_error)?
                .is_some()
            {
                return Err(denied(
                    "legacy scoped grant cannot issue a key-only Worker assignment",
                ));
            }
            let lease = origin
                .singleton
                .ok_or_else(|| denied("origin has no assignment delegation authority"))?;
            if !lease
                .key
                .starts_with(crate::subjektiv::SUBJECT_WORKER_SINGLETON_PREFIX)
                || subject_release_pending(tx, workspace, &lease.worker).await?
            {
                return Err(denied("Current Subject body required"));
            }
            let subject = subject_body_connection(workspace, &lease.key)?
                .subject_id
                .ok_or_else(|| denied("Current Subject body required"))?;
            require_active_subject(native, workspace, &subject)?;
            subject_policy::policy_lock(tx, workspace, &subject, true).await?;
            let policy = subject_policy::current(tx, workspace, &subject)
                .await?
                .ok_or_else(|| denied("Subject delegation authority is unset"))?;
            if policy.legacy_constraints.is_some() {
                return Err(denied(
                    "legacy scoped authority cannot issue a key-only Worker assignment; explicit permission migration is required",
                ));
            }
            let parent = CoreWorkerGrantParent::SubjectBody {
                subject_id: subject.clone(),
                source_change_id: policy.change_id.clone(),
                runtime_id: runtime.into(),
                worker_id: worker.into(),
            };
            (parent, subject, Vec::new(), vec![policy])
        }
    };

    let (registry, config) = permission_inputs(tx, catalog, workspace).await?;
    let permissions = Permissions::new(workspace, registry, &config)?;
    permissions.require_subject_create(&subject, &policies)?;
    if !grants.is_empty()
        && !permissions.delegated_key_allowed(&grants, &policies, WORKER_CREATE)?
    {
        return Err(denied("parent no longer has Worker creation permission"));
    }

    // Validate references against the same configured source used to evaluate
    // the ceiling. None uses the current default; Some(empty) stays empty.
    let assignment = worker_assignment_from_state(&config, permissions.registry.host(), explicit)?;
    let resolved = permissions.host.resolve(Some(&assignment));
    let mut ceiling = Vec::new();
    for key in resolved.projection().allowed.keys() {
        if permissions.delegated_key_allowed(&grants, &policies, key.as_str())? {
            ceiling.push(key.clone());
        } else if explicit.is_some() {
            return Err(denied(format!(
                "explicit Worker assignment exceeds source delegation bound: {key}"
            )));
        }
    }

    Ok(CoreWorkerExecutionGrant {
        grant_id: new_id("weg"),
        workspace_id: workspace.into(),
        creation_operation_id: operation_id.into(),
        runtime_id: destination_runtime.into(),
        worker_id: String::new(),
        profile: profile.into(),
        profile_digest: profile_digest.into(),
        assignment,
        reference_encoding: PermissionReferenceEncoding::FeatureSetsV2,
        issuance_ceiling: Some(ceiling),
        source: CoreWorkerGrantSource::Delegation { parent },
    })
}

/// Check a canonical key for a delegated Worker. `grant` must have been loaded
/// by `current_core_grant` for the current signed Worker in this transaction.
/// The caller still validates the requested resource and retains both fences
/// through the effect. Neither a draft nor a cached grant is an admission input.
pub(super) async fn delegated_key_allowed(
    tx: &Transaction<'_>,
    catalog: &PostgresCatalog,
    workspace: &str,
    native: &SubjektivStore,
    grant: &CoreWorkerExecutionGrant,
    operation: &str,
) -> Result<bool> {
    let lineage = load_lineage(tx, workspace, grant).await?;
    let policies = lineage.current_policies(tx, workspace, native).await?;
    let (registry, config) = permission_inputs(tx, catalog, workspace).await?;
    let permissions = Permissions::new(workspace, registry, &config)?;
    permissions.require_subject_create(&lineage.subject, &policies)?;
    // Every WorkerGrant edge requires its issuer still to be able to create
    // Workers. The immediate parent's intersection already includes the rest.
    let ancestors = &lineage.grants[1..];
    if !ancestors.is_empty()
        && !permissions.delegated_key_allowed(ancestors, &policies, WORKER_CREATE)?
    {
        return Err(denied("parent no longer has Worker creation permission"));
    }
    permissions.delegated_key_allowed(&lineage.grants, &policies, operation)
}

/// Addressing only, without a native store: resolve the Subject whose native
/// fence Drive must acquire. Load the exact signed caller's current grant in
/// `tx` first. Re-resolve and compare this identity inside the native fence and
/// effect transaction, then check current permissions. This is not admission.
pub(super) async fn delegated_origin_subject(
    tx: &Transaction<'_>,
    workspace: &str,
    grant: &CoreWorkerExecutionGrant,
) -> Result<String> {
    Ok(load_lineage(tx, workspace, grant).await?.subject)
}

struct SubjectLineage {
    subject: String,
    change_id: String,
    // Leaf first; excludes the historical Subject body (which can be replaced).
    grants: Vec<CoreWorkerExecutionGrant>,
}

impl SubjectLineage {
    async fn current_policies(
        &self,
        tx: &Transaction<'_>,
        workspace: &str,
        native: &SubjektivStore,
    ) -> Result<Vec<CurrentSubjectPolicy>> {
        require_active_subject(native, workspace, &self.subject)?;
        let policies =
            subject_policy::continuous_policies(tx, workspace, &self.subject, &self.change_id)
                .await?;
        if policies.iter().any(|p| p.legacy_constraints.is_some()) {
            return Err(denied(
                "legacy scoped authority cannot sustain a key-only Worker assignment",
            ));
        }
        Ok(policies)
    }
}

async fn load_lineage(
    tx: &Transaction<'_>,
    workspace: &str,
    grant: &CoreWorkerExecutionGrant,
) -> Result<SubjectLineage> {
    let mut current = grant.clone();
    let mut grants = Vec::new();
    let mut visited = HashSet::new();
    for _ in 0..MAX_GRANT_DEPTH {
        current.validate().map_err(denied)?;
        if current.workspace_id != workspace
            || current.reference_encoding != PermissionReferenceEncoding::FeatureSetsV2
        {
            return Err(denied("invalid Subject execution grant scope or encoding"));
        }
        if !visited.insert(current.grant_id.clone()) {
            return Err(denied("cyclic core execution grant lineage"));
        }
        let CoreWorkerGrantSource::Delegation { parent } = &current.source else {
            return Err(denied("Subject-rooted Worker assignment required"));
        };
        match parent {
            CoreWorkerGrantParent::SubjectBody {
                subject_id,
                source_change_id,
                ..
            } => {
                let subject = subject_id.clone();
                let change_id = source_change_id.clone();
                server_api::authorization::validate_authorization_identifier(&subject)
                    .map_err(denied)?;
                // Continuity follows the Subject, not the liveness or singleton
                // of the body which originally issued the grant.
                grants.push(current);
                return Ok(SubjectLineage {
                    subject,
                    change_id,
                    grants,
                });
            }
            CoreWorkerGrantParent::WorkerGrant {
                grant_id,
                runtime_id,
                worker_id,
            } => {
                let next = load_parent(tx, workspace, runtime_id, worker_id, grant_id).await?;
                grants.push(current);
                current = next;
            }
            CoreWorkerGrantParent::LegacySubjectGrant { .. } => {
                return Err(denied(
                    "legacy scoped grant cannot sustain a key-only Worker assignment",
                ));
            }
        }
    }
    Err(denied("core execution grant lineage exceeds bounded depth"))
}

async fn load_parent(
    tx: &Transaction<'_>,
    workspace: &str,
    runtime: &str,
    worker: &str,
    grant_id: &str,
) -> Result<CoreWorkerExecutionGrant> {
    // Pin the ancestor against removal and revocation. Unlike the immediate
    // caller, a historical issuer does not need a fresh Runtime signature or
    // a new binding identity saved in its grant.
    lock_worker_authority(tx, workspace, worker).await?;
    let allocation: String = tx
        .query_opt(
            "SELECT allocation_key FROM worker_create_reservations
             WHERE workspace_id=$1 AND runtime_id=$2 AND worker_id=$3 AND state<>'removed' FOR SHARE",
            &[&workspace, &runtime, &worker],
        )
        .await
        .map_err(unavailable)?
        .ok_or_else(|| denied("parent execution grant Worker is missing or removed"))?
        .try_get(0)
        .map_err(unavailable)?;
    current_core_grant(tx, workspace, runtime, worker, &allocation)
        .await?
        .filter(|grant| grant.grant_id == grant_id)
        .ok_or_else(|| denied("parent execution grant is missing or changed"))
}

fn require_native_scope(native: &SubjektivStore, workspace: &str) -> Result<()> {
    if native.scope_id() != workspace {
        return Err(Error::WorkspaceIdMismatch);
    }
    Ok(())
}

fn require_active_subject(native: &SubjektivStore, workspace: &str, subject: &str) -> Result<()> {
    require_native_scope(native, workspace)?;
    // The native reader suppresses Subjects with an in-progress deletion.
    let record = native
        .subject(subject)
        .map_err(subjektiv_store_error)?
        .ok_or_else(|| denied("Subject permission source no longer exists"))?;
    if record.id != subject || record.state != SubjectState::Active {
        return Err(denied("Subject permission source is not active"));
    }
    Ok(())
}

async fn permission_inputs(
    tx: &Transaction<'_>,
    catalog: &PostgresCatalog,
    workspace: &str,
) -> Result<(FeaturePermissionRegistry, WorkspaceConfigState)> {
    let placement = catalog
        .native_subjects
        .as_ref()
        .ok_or(Error::DbExecutorUnavailable)?;
    let config = read_config(tx, workspace).await?;
    let registry = subject_policy::permission_registry(tx, placement, workspace).await?;
    Ok((registry, config))
}

struct Permissions<'a> {
    workspace: &'a str,
    registry: FeaturePermissionRegistry,
    host: PermissionHost,
}

impl<'a> Permissions<'a> {
    fn new(
        workspace: &'a str,
        registry: FeaturePermissionRegistry,
        config: &WorkspaceConfigState,
    ) -> Result<Self> {
        // Match the SQLite runtime projection of retained Workspace references:
        // retired Ticket leaves are pruned, not treated as new configuration.
        let evaluation = config_source::SnapshotEnvironment::new(config.snapshot.clone())
            .evaluate_contract(&config.contract)
            .map_err(|error| {
                Error::RegistryInconsistency(format!(
                    "Workspace permission source unavailable: {error:?}"
                ))
            })?;
        if evaluation.projection_digest != config.projection_digest {
            return Err(Error::RegistryInconsistency(
                "Workspace permission projection identity mismatch".into(),
            ));
        }
        let source = policy_config::source(&evaluation)?.for_current_catalog();
        let host = policy_config::configured_host(registry.host(), &source)?;
        Ok(Self {
            workspace,
            registry,
            host,
        })
    }

    fn key_allowed(
        &self,
        operation: &str,
        assignment: Option<&PermissionAssignment>,
    ) -> Result<bool> {
        key_allowed_with_host(
            self.workspace,
            &self.registry,
            &self.host,
            operation,
            assignment,
        )
    }

    fn require_subject_create(
        &self,
        subject: &str,
        policies: &[CurrentSubjectPolicy],
    ) -> Result<()> {
        let needed = ScopedPermission {
            operation: WORKER_CREATE.into(),
            resource: PermissionResource::Workspace {
                workspace_id: self.workspace.into(),
            },
        };
        for policy in policies {
            if !canonical_allows(
                policy,
                &needed,
                false,
                subject,
                |key, assignment| self.key_allowed(key, assignment),
                |granted, requested| Ok(granted.covers(requested)),
            )? {
                return Err(denied("Subject launch permission is not current"));
            }
        }
        Ok(())
    }

    fn delegated_key_allowed(
        &self,
        grants: &[CoreWorkerExecutionGrant],
        policies: &[CurrentSubjectPolicy],
        operation: &str,
    ) -> Result<bool> {
        let key = PermissionKey::parse(operation).map_err(denied)?;
        for grant in grants {
            if !grant.bounds_operation(&key)
                || !self.key_allowed(operation, Some(&grant.effective_assignment()))?
            {
                return Ok(false);
            }
        }
        for policy in policies {
            if !self.key_allowed(operation, Some(&policy.delegation))? {
                return Ok(false);
            }
        }
        Ok(true)
    }
}
