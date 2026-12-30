//! Existing signed Subject Session publication on the native Subject store.
use std::sync::Arc;

use protocol::session_failure::{SessionPrincipal, SessionRegistrationCause};
use server_api::{
    SubjektivRecordSessionRequest, SubjektivRecordSessionResponse,
    authorization::{PermissionResource, ScopedPermission},
};
use subjektiv::effect_admission::{
    SubjectEffectAdmission, SubjectEffectAuthority, SubjectEffectLease,
};
use tokio_postgres::GenericClient;

use super::{
    catalog::PostgresCatalog,
    subject_lifecycle::{
        LegacySubjectUse, lock_subject_publication, require_unfenced_subject_use,
        subject_release_pending,
    },
    subject_policy,
    worker_lifecycle::lock_worker_authority,
    worker_ticket::current_worker_origin,
};
use crate::{
    Error, Result,
    server::{
        ApiResult, read_exact_subject_session_attribution,
        session_registration::{self, Judgment},
        subject_session_attribution,
        subjektiv_journal::publish_session_registration,
        subjektiv_worker_initialization::subject_body_connection,
    },
    store::WorkerSingletonLease,
    subject_policy::{canonical_allows, key_allowed_with_host},
    worker_source::VerifiedRuntimeRequestSource,
};

const RECORD: Judgment = Judgment::SessionRecord;

pub(super) async fn current_body(
    tx: &impl GenericClient,
    workspace: &str,
    source: &VerifiedRuntimeRequestSource,
) -> Result<(WorkerSingletonLease, String)> {
    let denied = || Error::WorkspacePermissionDenied("Current Subject body required".into());
    let worker = source.worker_id.as_deref().ok_or_else(denied)?;
    lock_worker_authority(tx, workspace, worker).await?;
    let lease = current_worker_origin(
        tx,
        workspace,
        &source.runtime_id,
        worker,
        &source.authentication_binding_id,
        false, // Runtime publishes attribution before registry finalization.
    )
    .await?
    .singleton
    .ok_or_else(denied)?;
    let subject = subject_body_connection(workspace, &lease.key)?
        .subject_id
        .ok_or_else(denied)?;
    require_unfenced_subject_use(tx, workspace, LegacySubjectUse::for_lease(&lease)).await?;
    Ok((lease, subject))
}

/// Shared policy evaluation for the exact requested resource. No account grant,
/// Plugin plan or historical Drive audit row can substitute for current policy.
pub(super) async fn require_body_operation(
    tx: &impl GenericClient,
    catalog: &PostgresCatalog,
    workspace: &str,
    subject: &str,
    needed: &ScopedPermission,
) -> Result<()> {
    let placement = catalog
        .native_subjects
        .as_ref()
        .ok_or(Error::DbExecutorUnavailable)?;
    subject_policy::policy_lock(tx, workspace, subject, true).await?;
    let policy = subject_policy::current(tx, workspace, subject)
        .await?
        .ok_or_else(|| Error::WorkspacePermissionDenied("Subject permissions are unset".into()))?;
    let registry = subject_policy::permission_registry(tx, placement, workspace).await?;
    let host = subject_policy::configured_host(tx, workspace, registry.host()).await?;
    let aliases = match &policy.legacy_constraints {
        Some(constraints) => {
            subject_policy::ticket_ceiling_aliases(
                tx,
                workspace,
                std::slice::from_ref(needed),
                &constraints.execution,
            )
            .await?
        }
        None => Default::default(),
    };
    if canonical_allows(
        &policy,
        needed,
        false,
        subject,
        |key, assignment| key_allowed_with_host(workspace, &registry, &host, key, assignment),
        |granted, requested| {
            Ok(granted.covers(requested)
                || subject_policy::same_ticket(workspace, &aliases, granted, requested))
        },
    )? {
        Ok(())
    } else {
        Err(Error::WorkspacePermissionDenied(
            "Current Subject policy denies the operation".into(),
        ))
    }
}

struct SessionAuthority {
    catalog: Arc<PostgresCatalog>,
    runtime: tokio::runtime::Handle,
    workspace: String,
    subject: String,
    expected: WorkerSingletonLease,
    source: VerifiedRuntimeRequestSource,
}

impl SessionAuthority {
    async fn check(&self, tx: &impl GenericClient) -> Result<()> {
        let (lease, subject) = current_body(tx, &self.workspace, &self.source).await?;
        if lease != self.expected || subject != self.subject {
            return Err(Error::SubjectBodySuperseded);
        }
        if subject_release_pending(tx, &self.workspace, &lease.worker).await? {
            return Err(Error::RepositoryConflict(
                "Subject release intent fences Controller publication".into(),
            ));
        }
        require_body_operation(
            tx,
            &self.catalog,
            &self.workspace,
            &self.subject,
            &ScopedPermission {
                operation: "session.record".into(),
                resource: PermissionResource::Subject {
                    workspace_id: self.workspace.clone(),
                    subject_id: self.subject.clone(),
                },
            },
        )
        .await
    }
}

impl SubjectEffectAuthority for SessionAuthority {
    fn enter<'a>(
        &'a self,
        _admission: &SubjectEffectAdmission<'_>,
    ) -> subjektiv::Result<Box<dyn 'a + SubjectEffectLease>> {
        // Match the legacy order: native writer -> current Host authority.
        // Return the authority lease so validation does not end before the
        // native write. No PG business mutation is sent on this connection.
        let lease = self
            .runtime
            .block_on(
                self.catalog
                    .pool()
                    .retain_admission(async |tx| self.check(tx).await),
            )
            .map_err(|error| match error {
                Error::WorkspacePermissionDenied(_) | Error::SubjectBodySuperseded => {
                    subjektiv::SubjektivError::AuthorizationDenied(error.to_string())
                }
                _ => feature_storage::FeatureStorageError::operation(
                    "Subject Session authority is unavailable",
                )
                .into(),
            })?;
        Ok(Box::new(lease))
    }
}

impl PostgresCatalog {
    pub(crate) async fn record_subject_session(
        self: &Arc<Self>,
        workspace: String,
        source: VerifiedRuntimeRequestSource,
        request: SubjektivRecordSessionRequest,
    ) -> ApiResult<SubjektivRecordSessionResponse> {
        // Don't probe or provision a Feature store for an ineligible source.
        let (expected, subject) = self
            .pool()
            .transact(async |tx| current_body(tx, &workspace, &source).await)
            .await
            .map_err(|error| RECORD.binding_rejection(error.into()))?;
        let placement = self
            .native_subjects
            .as_ref()
            .ok_or(Error::DbExecutorUnavailable)?;
        let runtime = tokio::runtime::Handle::current();
        let catalog = self.clone();
        placement
            .executor()?
            .run(move || -> ApiResult<_> {
                let placement = catalog
                    .native_subjects
                    .as_ref()
                    .ok_or(Error::DbExecutorUnavailable)?;
                let store = placement.open(&workspace)?;
                // Retain the per-Subject lifecycle gate across both attribution
                // and Journal publication. Take worker/policy authority locks
                // only once the individual native write is admitted.
                let _publication =
                    runtime.block_on(catalog.pool().retain_admission(async |tx| {
                        lock_subject_publication(tx, &workspace, &expected.key).await
                    }))?;
                let mut attr = subject_session_attribution(
                    subject.clone(),
                    expected.worker.clone(),
                    &request.session_id,
                )?;
                if !request.create_if_missing {
                    attr = read_exact_subject_session_attribution(&store, &attr, RECORD)?;
                }
                let auth = Arc::new(SessionAuthority {
                    catalog: catalog.clone(),
                    runtime,
                    workspace,
                    subject,
                    expected,
                    source,
                });
                auth.runtime
                    .block_on(catalog.pool().transact(async |tx| auth.check(tx).await))
                    .map_err(|error| match error {
                        Error::RepositoryConflict(_) => {
                            RECORD.error(error, SessionRegistrationCause::binding_mismatch())
                        }
                        Error::SubjectBodySuperseded => RECORD.binding_rejection(error.into()),
                        _ => RECORD.permission_rejection(error.into(), SessionPrincipal::Subject),
                    })?;
                let effect_store = store.with_subject_effect_authority(auth);
                publish_session_registration(&effect_store, attr.clone())?;
                Ok(SubjektivRecordSessionResponse {
                    subject_id: attr.subject_id,
                    session_id: attr.session_id,
                })
            })
            .await
            .map_err(session_registration::execution_error)
    }
}
