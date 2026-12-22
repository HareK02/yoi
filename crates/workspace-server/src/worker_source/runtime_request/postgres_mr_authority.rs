//! Worker admission for product MR effects. Routing may select the native
//! Subject fence, but only the current origin and grants in the effect
//! transaction authorize a request. The caller supplies the legacy operation
//! and exact resource and independently checks MR ownership, review and Git
//! evidence. This module does not admit a Reviewer bearer or an account user.

use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

use server_api::{
    ServerRuntimeSource,
    authorization::{OperationAuthorizationRequest, PermissionResource},
};
use subjektiv::SubjektivStore;
use tokio_postgres::Transaction;
use worker_runtime::identity::RuntimeWorkerRef;

use super::{
    catalog::PostgresCatalog,
    drive::{WorkerPolicyOrigin, worker_policy_origin},
    subject_core_grant::delegated_key_allowed,
    unavailable,
};
use crate::{Error, Result, worker_source::VerifiedRuntimeRequestSource};

fn denied() -> Error {
    Error::WorkspacePermissionDenied("Current MR operation grant required".into())
}

pub(super) struct MrWorkerAuthority<'effect, 'client> {
    catalog: &'effect PostgresCatalog,
    tx: &'effect Transaction<'client>,
    workspace: &'effect str,
    source: &'effect ServerRuntimeSource,
    origin: WorkerPolicyOrigin,
    native: Option<&'effect SubjektivStore>,
    worker: RuntimeWorkerRef,
    checked: &'effect AtomicBool,
}

impl MrWorkerAuthority<'_, '_> {
    /// The authenticated identity, not permission or current MR ownership.
    pub(super) fn worker(&self) -> &RuntimeWorkerRef {
        &self.worker
    }

    /// Check only the exact caller-supplied legacy operation/resource pairs.
    /// In particular, a query grant cannot substitute for reading an MR row.
    pub(super) async fn require(&self, requests: &[OperationAuthorizationRequest]) -> Result<()> {
        if requests.is_empty() {
            return Err(denied());
        }
        for request in requests {
            request.validate().map_err(|_| denied())?;
            match &request.resource {
                PermissionResource::Workdir {
                    working_directory_id,
                    ..
                } => {
                    // The legacy Workdir resource does not carry a Workspace ID.
                    // Pin its catalog binding; the effect must also check the
                    // caller's current attachment and provider capabilities.
                    if self.tx.query_opt(
                        "SELECT 1 FROM workdir_registry WHERE workspace_id=$1 AND workdir_id=$2 FOR SHARE",
                        &[&self.workspace, working_directory_id],
                    ).await.map_err(unavailable)?.is_none() {
                        return Err(denied());
                    }
                }
                resource if resource.workspace_id() == Some(self.workspace) => {}
                _ => return Err(denied()),
            }
        }
        self.check_requests(requests).await
    }

    /// Check the live origin where the legacy route has no operation key.
    /// This does not authorize any operation. The caller must still validate
    /// current retained ownership and the route's other trusted evidence.
    pub(super) async fn require_current_origin(&self) -> Result<()> {
        if let WorkerPolicyOrigin::Delegation { grant, .. } = &self.origin {
            // Revalidate the live lineage and issuers. The leaf need not have
            // worker.create for an owner-only route; do not use the bool as an
            // authorization verdict. Errors in the lineage still deny.
            let native = self.native.ok_or_else(denied)?;
            delegated_key_allowed(
                self.tx,
                self.catalog,
                self.workspace,
                native,
                grant,
                "worker.create",
            )
            .await?;
        }
        self.check_requests(&[]).await
    }

    async fn check_requests(&self, requests: &[OperationAuthorizationRequest]) -> Result<()> {
        self.catalog
            .check_worker_policy_requests(
                self.tx,
                self.workspace,
                self.source,
                &self.origin,
                requests,
                self.native,
                true,
                true,
                denied,
            )
            .await?;
        self.checked.store(true, Ordering::Relaxed);
        Ok(())
    }
}

impl PostgresCatalog {
    /// Run admission and the retained effect in one READ COMMITTED transaction.
    /// For a Worker, call `require` before returning protected data or performing
    /// the effect, including on replay. `None` runs the transaction without
    /// Worker admission; the caller must enforce its own account/bearer checks.
    /// The callback must not send a provider mutation or retry an unknown commit.
    pub(super) async fn with_mr_authority<T: Send + 'static>(
        self: &Arc<Self>,
        workspace: &str,
        source: Option<&VerifiedRuntimeRequestSource>,
        effect: impl AsyncFnOnce(&Transaction<'_>, Option<MrWorkerAuthority<'_, '_>>) -> Result<T>
        + Send
        + 'static,
    ) -> Result<T> {
        let Some(source) = source else {
            return self
                .pool()
                .transact(async |tx| effect(tx, None).await)
                .await;
        };
        if workspace.contains('\0') {
            return Err(Error::WorkspaceIdMismatch);
        }
        let source = ServerRuntimeSource {
            runtime_id: source.runtime_id.clone(),
            worker_id: source.worker_id.clone(),
            authentication_binding_id: source.authentication_binding_id.clone(),
        };
        self.with_mr_worker_identity(workspace, source, effect)
            .await
    }

    /// Internal Backend publication uses the retained current Coder plus the
    /// selected Runtime binding, not a fabricated signed Worker request.
    pub(super) async fn with_mr_worker_identity<T: Send + 'static>(
        self: &Arc<Self>,
        workspace: &str,
        source: ServerRuntimeSource,
        effect: impl AsyncFnOnce(&Transaction<'_>, Option<MrWorkerAuthority<'_, '_>>) -> Result<T>
        + Send
        + 'static,
    ) -> Result<T> {
        // Do not hold a PG lock while acquiring the native Subject writer.
        // No grant or Subject identity from this transaction authorizes effects.
        let requires_native = self
            .pool()
            .transact(async |tx| {
                Ok(worker_policy_origin(tx, workspace, &source, true, denied)
                    .await?
                    .requires_native())
            })
            .await?;
        if !requires_native {
            return run_worker_effect(self, workspace, &source, None, effect).await;
        }

        let placement = self
            .native_subjects
            .as_ref()
            .ok_or(Error::DbExecutorUnavailable)?;
        let catalog = self.clone();
        let workspace = workspace.to_owned();
        let runtime = tokio::runtime::Handle::current();
        // The owned executor retains the native fence through PG settlement
        // even if the initiating request is cancelled. No fallback on failure.
        placement
            .executor()?
            .run(move || {
                let placement = catalog
                    .native_subjects
                    .as_ref()
                    .ok_or(Error::DbExecutorUnavailable)?;
                placement.with_writer_fence(&workspace, |native| {
                    runtime.block_on(run_worker_effect(
                        &catalog,
                        &workspace,
                        &source,
                        Some(native),
                        effect,
                    ))
                })
            })
            .await
    }
}

async fn run_worker_effect<T>(
    catalog: &PostgresCatalog,
    workspace: &str,
    source: &ServerRuntimeSource,
    native: Option<&SubjektivStore>,
    effect: impl AsyncFnOnce(&Transaction<'_>, Option<MrWorkerAuthority<'_, '_>>) -> Result<T>,
) -> Result<T> {
    catalog
        .pool()
        .transact(async |tx| {
            let origin = worker_policy_origin(tx, workspace, source, true, denied).await?;
            if origin.requires_native() != native.is_some() {
                return Err(denied());
            }
            let worker = RuntimeWorkerRef::new(
                &source.runtime_id,
                source.worker_id.as_deref().ok_or_else(denied)?,
            );
            let checked = AtomicBool::new(false);
            let authority = MrWorkerAuthority {
                catalog,
                tx,
                workspace,
                source,
                origin,
                native,
                worker,
                checked: &checked,
            };
            let output = effect(tx, Some(authority)).await?;
            if !checked.load(Ordering::Relaxed) {
                return Err(denied());
            }
            Ok(output)
        })
        .await
}
