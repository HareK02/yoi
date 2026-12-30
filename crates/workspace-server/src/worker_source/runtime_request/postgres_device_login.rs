//! Persist the device exchange, not the issued secret. A lost successful
//! poll cannot issue a replacement token for the same device authorization.

use server_api::{
    ActorAuthMethod, DeviceAccessTokenType, DeviceLoginPollResponse, DeviceLoginPollStatus,
    RequestActor,
};

use super::{catalog::PostgresCatalog, hosting_access::authenticate, unavailable};
use crate::{
    Error, Result,
    auth::{auth_error, mint_secret, new_id, now_rfc3339, token_hash},
};

impl PostgresCatalog {
    pub(crate) async fn reserve_device_login(
        &self,
        device_code: &str,
        approval_code: &str,
        client_name: Option<&str>,
    ) -> Result<bool> {
        let digest = token_hash(device_code);
        self.pool()
            .transact(async |tx| {
                tx.execute(
                    "INSERT INTO device_authorizations(device_digest,approval_code,client_name,expires_at)
                     VALUES ($1,$2,$3,clock_timestamp() + interval '10 minutes')
                     ON CONFLICT DO NOTHING",
                    &[&digest, &approval_code, &client_name],
                )
                .await
                .map(|changed| changed == 1)
                .map_err(unavailable)
            })
            .await
    }

    pub(crate) async fn approve_device_login(
        &self,
        approval_code: &str,
        bearer: Option<String>,
        session: Option<String>,
        origin_allowed: bool,
    ) -> Result<Option<RequestActor>> {
        self.pool()
            .transact(async |tx| {
                // Keep the account and presented credential's current authority
                // locked through approval, as in other catalog mutations.
                let Some(actor) = authenticate(tx, bearer, session).await? else {
                    return Ok(None);
                };
                if actor.auth_method == ActorAuthMethod::BrowserSession && !origin_allowed {
                    return Err(Error::WorkspacePermissionDenied(
                        "device login approval requires a configured Browser origin".into(),
                    ));
                }
                let row = tx
                    .query_opt(
                        "SELECT approved_user_id, consumed FROM device_authorizations WHERE approval_code=$1 FOR UPDATE",
                        &[&approval_code],
                    )
                    .await
                    .map_err(unavailable)?
                    .ok_or_else(|| auth_error("unknown_device_login_code", "device login code does not exist"))?;
                let approved: Option<String> = row.try_get(0).map_err(unavailable)?;
                let consumed: bool = row.try_get(1).map_err(unavailable)?;
                let changed = tx.execute(
                    "UPDATE device_authorizations SET approved_user_id=$2
                     WHERE approval_code=$1 AND expires_at > clock_timestamp() AND approved_user_id IS NULL AND NOT consumed",
                    &[&approval_code, &actor.user_id],
                ).await.map_err(unavailable)?;
                if changed == 1 {
                    return Ok(Some(actor));
                }
                let expired: bool = tx.query_one(
                    "SELECT expires_at <= clock_timestamp() FROM device_authorizations WHERE approval_code=$1",
                    &[&approval_code],
                ).await.map_err(unavailable)?.try_get(0).map_err(unavailable)?;
                if expired {
                    return Err(auth_error("expired_device_login", "device login code expired"));
                }
                if approved.is_some() || consumed {
                    return Err(auth_error("device_login_already_used", "device login code is already used"));
                }
                Err(Error::DbExecutorUnavailable)
            })
            .await
    }

    pub(crate) async fn poll_device_login(
        &self,
        device_code: &str,
    ) -> Result<DeviceLoginPollResponse> {
        use DeviceLoginPollStatus::*;
        let digest = token_hash(device_code);
        self.pool().transact(async |tx| {
            let row = tx.query_opt(
                "SELECT approved_user_id, consumed, expires_at <= clock_timestamp()
                 FROM device_authorizations WHERE device_digest=$1",
                &[&digest],
            ).await.map_err(unavailable)?.ok_or_else(|| {
                auth_error("unknown_device_login", "device login flow does not exist")
            })?;
            let user: Option<String> = row.try_get(0).map_err(unavailable)?;
            let consumed: bool = row.try_get(1).map_err(unavailable)?;
            let expired: bool = row.try_get(2).map_err(unavailable)?;
            if expired { return Ok(poll(Expired, None)); }
            if consumed { return Ok(poll(Consumed, None)); }
            let Some(user) = user else { return Ok(poll(Pending, None)); };

            // Approval, activation and deletion all take the user fence first.
            // Do not hold the flow row while waiting for that authority.
            if tx.query_opt("SELECT 1 FROM users WHERE user_id=$1 FOR SHARE", &[&user])
                .await.map_err(unavailable)?.is_none()
                || tx.query_opt("SELECT 1 FROM user_activations WHERE user_id=$1", &[&user])
                    .await.map_err(unavailable)?.is_some()
            {
                return Ok(poll(Consumed, None));
            }
            let row = tx.query_opt(
                "SELECT 1 FROM device_authorizations WHERE device_digest=$1 FOR UPDATE", &[&digest],
            ).await.map_err(unavailable)?;
            if row.is_none() { return Ok(poll(Consumed, None)); }
            // Evaluate expiration after any wait; the mutation below has exactly
            // one winner even across Server processes and restarts.
            let exchange = tx.query_opt(
                "UPDATE device_authorizations SET consumed=TRUE
                 WHERE device_digest=$1 AND approved_user_id=$2 AND NOT consumed
                   AND expires_at > clock_timestamp()
                 RETURNING COALESCE(client_name, 'yoi device login')",
                &[&digest, &user],
            ).await.map_err(unavailable)?;
            let Some(label) = exchange else {
                let expired: bool = tx.query_one(
                    "SELECT expires_at <= clock_timestamp() FROM device_authorizations WHERE device_digest=$1",
                    &[&digest],
                ).await.map_err(unavailable)?.try_get(0).map_err(unavailable)?;
                return Ok(poll(if expired { Expired } else { Consumed }, None));
            };
            let label: String = label.try_get(0).map_err(unavailable)?;
            let access = mint_secret("yoi_api");
            tx.execute(
                "INSERT INTO api_tokens(token_id,token_hash,user_id,label,created_at) VALUES ($1,$2,$3,$4,$5)",
                &[&new_id("api-token"), &token_hash(&access), &user, &label, &now_rfc3339()],
            ).await.map_err(unavailable)?;
            Ok(poll(Approved, Some(access)))
        }).await
    }
}

fn poll(status: DeviceLoginPollStatus, access_token: Option<String>) -> DeviceLoginPollResponse {
    DeviceLoginPollResponse {
        status,
        token_type: access_token.as_ref().map(|_| DeviceAccessTokenType::Bearer),
        access_token,
    }
}
