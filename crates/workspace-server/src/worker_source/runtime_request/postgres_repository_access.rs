//! Transaction boundary for the existing owner-only Repository settings routes.
use server_api::{RepositoryAccessProjection, RequestActor};
use tokio_postgres::Transaction;

use super::{binding, catalog::PostgresCatalog, workspace_bootstrap::read_config};
use crate::{
    Error, Result,
    repository_access::{RepositorySecretProtection, postgres as ssh},
};

impl PostgresCatalog {
    pub(crate) async fn repository_settings<T>(
        &self,
        workspace: &str,
        actor: &RequestActor,
        operation: impl AsyncFnOnce(&Transaction<'_>) -> Result<T>,
    ) -> Result<T> {
        self.pool()
            .transact(async |tx| {
                binding::require_current_owner_for(
                    tx,
                    workspace,
                    actor,
                    "ManageSecrets requires the active Workspace owner account",
                )
                .await?;
                operation(tx).await
            })
            .await
    }

    pub(crate) async fn repository_secret_protection(&self) -> Result<RepositorySecretProtection> {
        let placement = self
            .native_subjects
            .as_ref()
            .ok_or_else(|| {
                Error::Config(
                    "Repository key storage requires the catalog's bound Server data root".into(),
                )
            })?
            .host_placement();
        tokio::task::spawn_blocking(move || {
            placement.verify_directories()?;
            let path =
                crate::server::ServerConfig::server_database_path_for_data_dir(placement.root());
            RepositorySecretProtection::open(&path)
        })
        .await
        .map_err(|_| Error::DbExecutorUnavailable)?
    }

    pub(crate) async fn repository_settings_projection(
        &self,
        tx: &Transaction<'_>,
        workspace: &str,
        ensure_default: bool,
    ) -> Result<RepositoryAccessProjection> {
        let state = read_config(tx, workspace).await?;
        let evaluation = tokio::task::spawn_blocking(move || {
            let evaluation = crate::config_source::evaluate_workspace_config_state(
                &state,
                state.contract.schema_bundle.clone(),
            )?;
            if state.projection_digest != evaluation.projection_digest {
                return Err(Error::RegistryInconsistency(
                    "Repository access projection digest mismatch".into(),
                ));
            }
            Ok(evaluation)
        })
        .await
        .map_err(|_| Error::DbExecutorUnavailable)??;
        if ensure_default
            || evaluation
                .projections
                .first()
                .and_then(|p| p.data_json.get("repository_access"))
                .and_then(|v| v.as_object())
                .is_some_and(|bindings| !bindings.is_empty())
        {
            let protection = self.repository_secret_protection().await?;
            ssh::ensure_workspace_default_credential(tx, &protection, workspace).await?;
        }
        ssh::project_access(tx, workspace, &evaluation).await
    }
}
