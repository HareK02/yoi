//! Transactional storage adapter for the common request credential resolver.

use tokio_postgres::Transaction;

use super::{activation::read_user, catalog::PostgresCatalog, unavailable};
use crate::{
    Error, Result,
    auth::{CredentialKind, CredentialRecord, CredentialStore, resolve_credentials},
    store::UserRecord,
};

impl PostgresCatalog {
    pub(crate) async fn resolve_request_actor(
        &self,
        bearer: Option<String>,
        session: Option<String>,
    ) -> Result<Option<server_api::RequestActor>> {
        self.pool()
            .transact(async |tx| Ok(authenticate(tx, bearer, session).await?))
            .await
    }

    pub(crate) async fn hosting_access(
        &self,
        bearer: Option<String>,
        session: Option<String>,
    ) -> Result<Option<bool>> {
        self.pool()
            .transact(async |tx| {
                let Some(actor) = authenticate(tx, bearer, session).await? else {
                    return Ok(None);
                };
                // The role observation and bearer usage must commit together. A
                // database/commit error never produces an authenticated response.
                tx.query_opt(
                    "SELECT 1 FROM hosting_administrators WHERE user_id = $1 FOR SHARE",
                    &[&actor.user_id],
                )
                .await
                .map(|row| Some(row.is_some()))
                .map_err(unavailable)
            })
            .await
    }
}

pub(super) async fn authenticate(
    tx: &Transaction<'_>,
    bearer: Option<String>,
    session: Option<String>,
) -> Result<Option<server_api::RequestActor>> {
    Ok(resolve_credentials(
        &TransactionCredentials(tx),
        bearer,
        session,
        chrono::Utc::now,
    )
    .await?
    .map(|(actor, _)| actor))
}

struct TransactionCredentials<'tx, 'conn>(&'tx Transaction<'conn>);

impl CredentialStore for TransactionCredentials<'_, '_> {
    async fn find(&self, kind: CredentialKind, hash: &str) -> Result<Option<CredentialRecord>> {
        let tx = self.0;
        let (candidate, verify) = match kind {
            CredentialKind::Bearer => (
                "SELECT user_id FROM api_tokens WHERE token_hash = $1 AND revoked_at IS NULL",
                "SELECT expires_at FROM api_tokens WHERE token_hash = $1 AND user_id = $2 AND revoked_at IS NULL FOR UPDATE",
            ),
            CredentialKind::Session => (
                "SELECT user_id FROM browser_sessions WHERE token_hash = $1 AND revoked_at IS NULL",
                "SELECT expires_at FROM browser_sessions WHERE token_hash = $1 AND user_id = $2 AND revoked_at IS NULL FOR SHARE",
            ),
        };
        let Some(row) = tx
            .query_opt(candidate, &[&hash])
            .await
            .map_err(unavailable)?
        else {
            return Ok(None);
        };
        let user_id: String = row.try_get(0).map_err(unavailable)?;
        // Do not lock a credential before its user: activation and account
        // removal use the user fence. Then read pending state in a new READ
        // COMMITTED snapshot after the lock, not the pre-wait snapshot.
        if tx
            .query_opt(
                "SELECT 1 FROM users WHERE user_id = $1 FOR SHARE",
                &[&user_id],
            )
            .await
            .map_err(unavailable)?
            .is_none()
            || tx
                .query_opt(
                    "SELECT 1 FROM user_activations WHERE user_id = $1",
                    &[&user_id],
                )
                .await
                .map_err(unavailable)?
                .is_some()
        {
            return Ok(None);
        }
        let Some(row) = tx
            .query_opt(verify, &[&hash, &user_id])
            .await
            .map_err(unavailable)?
        else {
            return Ok(None);
        };
        let expires_at = match kind {
            CredentialKind::Bearer => row.try_get(0).map_err(unavailable)?,
            CredentialKind::Session => Some(row.try_get(0).map_err(unavailable)?),
        };
        Ok(Some(CredentialRecord {
            user_id,
            expires_at,
        }))
    }

    async fn mark_bearer_used(&self, hash: &str, used_at: &str) -> Result<()> {
        let changed = self
            .0
            .execute(
                "UPDATE api_tokens SET last_used_at = $2 WHERE token_hash = $1",
                &[&hash, &used_at],
            )
            .await
            .map_err(unavailable)?;
        if changed != 1 {
            return Err(Error::DbExecutorUnavailable);
        }
        Ok(())
    }

    async fn user(&self, id: &str) -> Result<Option<UserRecord>> {
        self.0.query_opt(
            "SELECT user_id,account_id,handle,display_name,created_at,updated_at FROM users WHERE user_id = $1", &[&id],
        ).await.map_err(unavailable)?.map(read_user).transpose()
    }
}
