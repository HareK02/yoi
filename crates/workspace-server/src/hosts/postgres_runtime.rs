//! Live outbound Workspace authorization backed by the selected PostgreSQL catalog.

use super::*;
use crate::{
    worker_source::PostgresCatalog,
    workspace_signing_identity::{
        WorkspaceSigningMaterialStore, sign_workspace_capability, validated_signing_key,
    },
};

#[derive(Clone)]
pub(super) struct PostgresRuntimeAuthority {
    catalog: Arc<PostgresCatalog>,
    materials: Arc<dyn WorkspaceSigningMaterialStore>,
}

impl WorkspaceRuntimeAuthorization {
    pub(crate) fn postgres(
        catalog: Arc<PostgresCatalog>,
        materials: Arc<dyn WorkspaceSigningMaterialStore>,
        backend_url: String,
        binding: WorkspaceRuntimeBinding,
    ) -> Self {
        Self {
            authority: WorkspaceRuntimeAuthority::Postgres(PostgresRuntimeAuthority {
                catalog,
                materials,
            }),
            backend_url,
            binding,
        }
    }
}

impl PostgresRuntimeAuthority {
    async fn current_identity(
        &self,
        binding: &WorkspaceRuntimeBinding,
    ) -> Result<WorkspaceSigningIdentityRecord, RuntimeDiagnostic> {
        self.catalog
            .outbound_runtime_signing_identity(binding)
            .await
            .map_err(|_| runtime_authorization_unavailable())?
            .ok_or_else(|| {
                diagnostic(
                    "workspace_runtime_authorization_stale",
                    HostDiagnosticSeverity::Error,
                    "Workspace Runtime binding or signing identity is no longer current",
                )
            })
    }

    pub(super) async fn issue(
        &self,
        authorizer: &WorkspaceRuntimeAuthorization,
        method: &str,
        path_and_query: &str,
        operation: &str,
        worker_id: Option<&str>,
        body: &[u8],
    ) -> Result<String, RuntimeDiagnostic> {
        let identity = self.current_identity(&authorizer.binding).await?;
        let material_identity = identity.clone();
        let materials = self.materials.clone();
        let signing_key = tokio::task::spawn_blocking(move || {
            validated_signing_key(materials.as_ref(), &material_identity)
        })
        .await
        .map_err(|_| runtime_authorization_unavailable())?
        .map_err(|_| runtime_authorization_unavailable())?;
        // Material I/O can overlap revocation or rotation. Verify the same
        // binding and identity again before minting the request credential.
        if self.current_identity(&authorizer.binding).await? != identity {
            return Err(runtime_authorization_unavailable());
        }
        let claims = authorizer.claims(
            &identity,
            method,
            path_and_query,
            operation,
            worker_id,
            body,
        )?;
        sign_workspace_capability(&identity, &signing_key, &claims)
            .map_err(|_| runtime_authorization_unavailable())
    }
}

impl RemoteWorkerRuntime {
    pub(crate) async fn ping_postgres(
        &self,
    ) -> Result<runtime_api::RuntimePingResponse, RuntimeDiagnostic> {
        let client =
            self.runtime_api_client(self.request_timeout, MAX_RUNTIME_PING_RESPONSE_BYTES)?;
        client
            .ping(self.workspace_id.clone())
            .await
            .map_err(|error| runtime_api_diagnostic(&self.runtime_id, error))
    }
}
