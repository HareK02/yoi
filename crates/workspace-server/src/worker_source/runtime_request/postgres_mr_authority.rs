//! Worker admission for product MR effects. The shared Worker policy fence
//! keeps native Subject state and PostgreSQL origin locks through settlement.
//! The caller supplies exact operation/resource pairs and independently checks
//! MR ownership, review and Git evidence. This does not admit a Reviewer bearer
//! or an account user.

use std::{
    future::Future,
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use server_api::{
    ServerRuntimeSource,
    authorization::{OperationAuthorizationRequest, PermissionResource},
};
use tokio_postgres::Transaction;
use worker_runtime::identity::RuntimeWorkerRef;

use super::{catalog::PostgresCatalog, drive::BoundWorkerPolicyEffect, unavailable};
use crate::{Error, Result, worker_source::VerifiedRuntimeRequestSource};

fn denied() -> Error {
    Error::WorkspacePermissionDenied("Current MR operation grant required".into())
}

pub(super) struct MrWorkerAuthority<'effect, 'client> {
    tx: &'effect Transaction<'client>,
    policy: BoundWorkerPolicyEffect<'effect, 'client>,
    checked: &'effect AtomicBool,
}

impl MrWorkerAuthority<'_, '_> {
    /// The authenticated identity, not permission or current MR ownership.
    pub(super) fn worker(&self) -> &RuntimeWorkerRef {
        self.policy.worker()
    }

    /// Check only the exact caller-supplied legacy operation/resource pairs.
    /// In particular, a query grant cannot substitute for reading an MR row.
    pub(super) async fn require(&self, requests: &[OperationAuthorizationRequest]) -> Result<()> {
        if requests.is_empty() {
            return Err(denied());
        }
        let workspace = self.policy.workspace();
        for request in requests {
            request.validate().map_err(|_| denied())?;
            match &request.resource {
                PermissionResource::Workdir {
                    working_directory_id,
                    ..
                } => {
                    // A legacy Workdir scope carries no Workspace ID. Pin its
                    // catalog binding; the caller still checks current attachment
                    // and provider capabilities.
                    if self.tx.query_opt(
                        "SELECT 1 FROM workdir_registry WHERE workspace_id=$1 AND workdir_id=$2 FOR SHARE",
                        &[&workspace, working_directory_id],
                    ).await.map_err(unavailable)?.is_none() {
                        return Err(denied());
                    }
                }
                resource if resource.workspace_id() == Some(workspace) => {}
                _ => return Err(denied()),
            }
        }
        self.policy.require_validated(requests).await?;
        self.checked.store(true, Ordering::Relaxed);
        Ok(())
    }

    /// Validate a live origin for a legacy route without an operation key. The
    /// caller still checks current retained ownership and other trusted evidence.
    pub(super) async fn require_current_origin(&self) -> Result<()> {
        self.policy.require_current_origin().await?;
        self.checked.store(true, Ordering::Relaxed);
        Ok(())
    }
}

impl PostgresCatalog {
    /// Run admission and the retained effect in one READ COMMITTED transaction.
    /// For a Worker, call `require` before returning protected data or performing
    /// the effect, including on replay. `None` runs without Worker admission; the
    /// caller must enforce its own account/bearer checks. The callback must not
    /// send a provider mutation or retry an unknown commit.
    pub(super) async fn with_mr_authority<T: Send + 'static>(
        self: &Arc<Self>,
        workspace: &str,
        source: Option<&VerifiedRuntimeRequestSource>,
        effect: impl for<'a, 'client> FnOnce(
            &'a Transaction<'client>,
            Option<MrWorkerAuthority<'a, 'client>>,
        )
            -> Pin<Box<dyn Future<Output = Result<T>> + Send + 'a>>
        + Send
        + 'static,
    ) -> Result<T> {
        let Some(source) = source else {
            return self
                .pool()
                .transact(async |tx| effect(tx, None).await)
                .await;
        };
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
        effect: impl for<'a, 'client> FnOnce(
            &'a Transaction<'client>,
            Option<MrWorkerAuthority<'a, 'client>>,
        )
            -> Pin<Box<dyn Future<Output = Result<T>> + Send + 'a>>
        + Send
        + 'static,
    ) -> Result<T> {
        if workspace.contains('\0') {
            return Err(Error::WorkspaceIdMismatch);
        }
        self.with_worker_policy_effect_for(
            workspace.to_owned(),
            source,
            true,
            false, // MR requires a live registered origin, not a reserved account Worker.
            denied,
            move |tx, policy| {
                Box::pin(async move {
                    let policy = policy.bind(tx, denied).await?;
                    let checked = AtomicBool::new(false);
                    let authority = MrWorkerAuthority {
                        tx,
                        policy,
                        checked: &checked,
                    };
                    let output = effect(tx, Some(authority)).await?;
                    if !checked.load(Ordering::Relaxed) {
                        return Err(denied());
                    }
                    Ok(output)
                })
            },
        )
        .await
    }
}
