//! Resolve current credentials, record bearer use and observe Hosting authority
//! on the same primary. Never return an authorized result before COMMIT.

use tokio_postgres::Transaction;

use super::{catalog::PostgresCatalog, unavailable};
use crate::{
    Error, Result,
    auth::{is_expired, now_rfc3339, token_hash},
};

impl PostgresCatalog {
    pub(crate) async fn hosting_access(
        &self,
        bearer: Option<String>,
        session: Option<String>,
    ) -> Result<Option<bool>> {
        let bearer = bearer.as_deref().map(token_hash);
        let session = session.as_deref().map(token_hash);
        self.pool()
            .transact(async |tx| {
                if let Some(hash) = bearer.as_deref() {
                    match read_credential(tx, hash, Credential::Bearer).await? {
                        CredentialState::Live(user) => {
                            let changed = tx
                                .execute(
                                    "UPDATE api_tokens SET last_used_at = $2 WHERE token_hash = $1",
                                    &[&hash, &now_rfc3339()],
                                )
                                .await
                                .map_err(unavailable)?;
                            if changed != 1 {
                                return Err(Error::DbExecutorUnavailable);
                            }
                            return current_hosting_role(tx, &user).await.map(Some);
                        }
                        // As with SQLite, a recognized but expired bearer takes
                        // precedence over any session supplied with the request.
                        CredentialState::Expired => return Ok(None),
                        CredentialState::Absent => {}
                    }
                }
                if let Some(hash) = session.as_deref()
                    && let CredentialState::Live(user) =
                        read_credential(tx, hash, Credential::Session).await?
                {
                    return current_hosting_role(tx, &user).await.map(Some);
                }
                Ok(None)
            })
            .await
    }
}

#[derive(Clone, Copy)]
enum Credential {
    Bearer,
    Session,
}

enum CredentialState {
    Absent,
    Expired,
    Live(String),
}

async fn read_credential(
    tx: &Transaction<'_>,
    hash: &str,
    kind: Credential,
) -> Result<CredentialState> {
    let (candidate, verify) = match kind {
        Credential::Bearer => (
            "SELECT user_id FROM api_tokens WHERE token_hash = $1 AND revoked_at IS NULL",
            "SELECT expires_at FROM api_tokens WHERE token_hash = $1 AND user_id = $2 AND revoked_at IS NULL FOR UPDATE",
        ),
        Credential::Session => (
            "SELECT user_id FROM browser_sessions WHERE token_hash = $1 AND revoked_at IS NULL",
            "SELECT expires_at FROM browser_sessions WHERE token_hash = $1 AND user_id = $2 AND revoked_at IS NULL FOR SHARE",
        ),
    };
    let Some(row) = tx
        .query_opt(candidate, &[&hash])
        .await
        .map_err(unavailable)?
    else {
        return Ok(CredentialState::Absent);
    };
    let user: String = row.try_get(0).map_err(unavailable)?;
    // Do not lock a credential before its user: activation and account removal
    // use the user fence. The first read is only a candidate, not authority.
    if tx
        .query_opt("SELECT 1 FROM users WHERE user_id = $1 FOR SHARE", &[&user])
        .await
        .map_err(unavailable)?
        .is_none()
    {
        return Ok(CredentialState::Absent);
    }
    // Read pending state in a new READ COMMITTED snapshot after the user lock.
    if tx
        .query_opt(
            "SELECT 1 FROM user_activations WHERE user_id = $1",
            &[&user],
        )
        .await
        .map_err(unavailable)?
        .is_some()
    {
        return Ok(CredentialState::Absent);
    }
    let Some(row) = tx
        .query_opt(verify, &[&hash, &user])
        .await
        .map_err(unavailable)?
    else {
        return Ok(CredentialState::Absent);
    };
    let expiry: Option<&str> = row.try_get(0).map_err(unavailable)?;
    if expiry.is_some_and(is_expired) {
        return Ok(CredentialState::Expired);
    }
    Ok(CredentialState::Live(user))
}

async fn current_hosting_role(tx: &Transaction<'_>, user: &str) -> Result<bool> {
    Ok(tx
        .query_opt(
            "SELECT 1 FROM hosting_administrators WHERE user_id = $1 FOR SHARE",
            &[&user],
        )
        .await
        .map_err(unavailable)?
        .is_some())
}
