//! Unwired persistence for first-passkey activation, on the same catalog as
//! Runtime binding authority. The caller binds the authenticated hosting admin
//! or supplies a server-retained target and an already verified credential.
//! Challenge handling, normal authentication, and session issuance stay outside
//! this boundary. No operation or commit with unknown outcome is replayed here.

use ring::rand::{SecureRandom, SystemRandom};
use server_api::RequestActor;
use tokio_postgres::{Row, Transaction, error::SqlState};

use super::{PostgresProofStore, unavailable};
use crate::{
    Error, Result,
    auth::{
        auth_error, is_expired, mint_secret, new_id, normalize_handle, now_rfc3339, rfc3339_after,
        token_hash,
    },
    store::{
        ActivationCodeIssue, HostingAdminInitialBearer, HostingAdminSetup, PasskeyCredentialRecord,
        PasskeyRegistrationTarget, UserRecord,
    },
};

impl PostgresProofStore {
    // This is an observation by user ID, not the transaction-local actor check.
    pub(in crate::worker_source::runtime_request) async fn is_hosting_admin(
        &self,
        user: &str,
    ) -> Result<bool> {
        self.0.transact(async |tx| {
            tx.query_one(
                "SELECT EXISTS(SELECT 1 FROM hosting_administrators h JOIN users u USING(user_id)
                  WHERE u.user_id=$1 AND NOT EXISTS(SELECT 1 FROM user_activations p WHERE p.user_id=u.user_id))",
                &[&user],
            ).await.map_err(unavailable)?.try_get(0).map_err(unavailable)
        }).await
    }

    /// Existing-user branch of host-only setup; never issues a bearer.
    pub(in crate::worker_source::runtime_request) async fn setup_existing_hosting_admin(
        &self,
        handle: &str,
    ) -> Result<HostingAdminSetup> {
        let handle = normalize_handle(handle)?;
        let missing = || {
            Error::Store("hosting-admin requires an existing user; use --create-user explicitly for a new user".into())
        };
        self.0
            .transact(async |tx| {
                let user = find_user(tx, &handle).await?.ok_or_else(missing)?;
                if !lock_account(tx, &user.account_id).await? {
                    return Err(missing());
                }
                let user = tx.query_opt(
                "SELECT user_id,account_id,handle,display_name,created_at,updated_at FROM users
                 WHERE user_id=$1 AND account_id=$2 AND handle=$3 FOR SHARE",
                &[&user.user_id, &user.account_id, &handle],
            ).await.map_err(unavailable)?.map(read_user).transpose()?.ok_or_else(missing)?;
                if tx
                    .query_opt(
                        "SELECT 1 FROM user_activations WHERE user_id=$1",
                        &[&user.user_id],
                    )
                    .await
                    .map_err(unavailable)?
                    .is_some()
                {
                    return Err(auth_error(
                        "activation_required",
                        "a first passkey must be registered before account use",
                    ));
                }
                tx.execute(
                    "INSERT INTO hosting_administrators(user_id,created_at) VALUES($1,$2)
                 ON CONFLICT(user_id) DO NOTHING",
                    &[&user.user_id, &now_rfc3339()],
                )
                .await
                .map_err(unavailable)?;
                Ok(HostingAdminSetup {
                    user,
                    initial_bearer: None,
                })
            })
            .await
    }

    /// New-user branch of trusted host setup, not an HTTP or startup entry point.
    /// The bearer is returned only after the account, user, token and grant commit.
    pub(in crate::worker_source::runtime_request) async fn setup_new_hosting_admin(
        &self,
        handle: &str,
    ) -> Result<HostingAdminSetup> {
        let handle = normalize_handle(handle)?;
        self.0
            .transact(async |tx| {
                let now = chrono::Utc::now();
                // The catalog's handle constraints decide concurrent creation. Never
                // convert a collision into existing-user selection or bearer reissue.
                let user = insert_user_identity(tx, handle, now.to_rfc3339())
                    .await
                    .map_err(|error| identity_insert_error(error, hosting_create_conflict))?;
                let access_token = mint_secret("yoi_api");
                let expires_at = (now + chrono::Duration::minutes(15)).to_rfc3339();
                tx.execute(
                    "INSERT INTO api_tokens(token_id,token_hash,user_id,label,created_at,expires_at)
                     VALUES($1,$2,$3,'initial hosting administrator passkey setup',$4,$5)",
                    &[&new_id("api-token"), &token_hash(&access_token), &user.user_id, &user.created_at, &expires_at],
                ).await.map_err(unavailable)?;
                tx.execute(
                    "INSERT INTO hosting_administrators(user_id,created_at) VALUES($1,$2)",
                    &[&user.user_id, &user.created_at],
                ).await.map_err(unavailable)?;
                Ok(HostingAdminSetup {
                    user,
                    initial_bearer: Some(HostingAdminInitialBearer { access_token, expires_at }),
                })
            })
            .await
    }

    pub(in crate::worker_source::runtime_request) async fn create_provisional_user(
        &self,
        actor: &RequestActor,
        handle: &str,
    ) -> Result<ActivationCodeIssue> {
        let handle = normalize_handle(handle)?;
        self.0
            .transact(async |tx| {
                if !lock_account(tx, &actor.account_id).await? {
                    return Err(admin_denied());
                }
                lock_admin_user(tx, actor).await?;
                require_admin(tx, actor).await?;
                let occupied: bool = tx
                    .query_one(
                        "SELECT EXISTS(SELECT 1 FROM users WHERE handle=$1)
                     OR EXISTS(SELECT 1 FROM accounts WHERE kind='user' AND handle=$1)",
                        &[&handle],
                    )
                    .await
                    .map_err(unavailable)?
                    .try_get(0)
                    .map_err(unavailable)?;
                if occupied {
                    return Err(handle_exists());
                }
                let user = insert_user_identity(tx, handle, now_rfc3339())
                    .await
                    .map_err(|error| identity_insert_error(error, handle_exists))?;
                issue(tx, user, Issue::New).await
            })
            .await
    }

    pub(in crate::worker_source::runtime_request) async fn reissue_activation_code(
        &self,
        actor: &RequestActor,
        handle: &str,
    ) -> Result<ActivationCodeIssue> {
        let handle = normalize_handle(handle)?;
        self.0
            .transact(async |tx| {
                // Refuse unauthorized requests before looking up the target. This
                // read orders nothing; permission is checked again under locks.
                if !admin_row(tx, actor, false).await? {
                    return Err(admin_denied());
                }
                let candidate = find_user(tx, &handle).await?;
                let user = lock_for_reissue(tx, actor, candidate.as_ref()).await?;
                require_pending_target(tx, &user, None).await?;
                issue(tx, user, Issue::ReplacePending).await
            })
            .await
    }

    pub(in crate::worker_source::runtime_request) async fn verify_activation_code(
        &self,
        handle: &str,
        code: &str,
    ) -> Result<PasskeyRegistrationTarget> {
        let handle = normalize_handle(handle).map_err(|_| denied())?;
        // The inner denial is returned only after the failed attempt commits.
        self.0
            .transact(async |tx| {
                let Some(candidate) = find_user(tx, &handle).await? else {
                    return Ok(Err(denied()));
                };
                let Some(user) = lock_target(tx, &candidate).await? else {
                    return Ok(Err(denied()));
                };
                let Some(row) = tx
                    .query_opt(
                        "SELECT issuance_id, code_hash, expires_at, failed_attempts
                   FROM user_activations WHERE user_id=$1",
                        &[&user.user_id],
                    )
                    .await
                    .map_err(unavailable)?
                else {
                    return Ok(Err(denied()));
                };
                let issuance_id: String = row.try_get(0).map_err(unavailable)?;
                let hash: String = row.try_get(1).map_err(unavailable)?;
                let expiry: String = row.try_get(2).map_err(unavailable)?;
                let attempts: i32 = row.try_get(3).map_err(unavailable)?;
                if attempts >= 5 || is_expired(&expiry) {
                    return Ok(Err(denied()));
                }
                if token_hash(code) != hash {
                    tx.execute(
                        "UPDATE user_activations SET failed_attempts=failed_attempts+1
                       WHERE user_id=$1 AND issuance_id=$2",
                        &[&user.user_id, &issuance_id],
                    )
                    .await
                    .map_err(unavailable)?;
                    return Ok(Err(denied()));
                }
                require_pending_target(tx, &user, Some(&issuance_id)).await?;
                Ok(Ok(PasskeyRegistrationTarget::Activation {
                    user,
                    issuance_id,
                }))
            })
            .await?
    }

    pub(in crate::worker_source::runtime_request) async fn complete_account_activation(
        &self,
        target: &PasskeyRegistrationTarget,
        credential: &PasskeyCredentialRecord,
    ) -> Result<()> {
        let PasskeyRegistrationTarget::Activation { user, issuance_id } = target else {
            return Err(auth_error(
                "passkey_target_mismatch",
                "activation requires an activation target",
            ));
        };
        self.0.transact(async |tx| {
            let user = lock_target(tx, user).await?.ok_or_else(denied)?;
            require_pending_target(tx, &user, Some(issuance_id)).await?;
            if user.user_id != credential.user_id {
                return Err(auth_error("passkey_target_mismatch", "credential does not match enrollment target"));
            }
            let sign_count = i64::try_from(credential.sign_count)
                .map_err(|_| Error::Store("passkey sign count is out of range".into()))?;
            // The catalog trigger creates the key reference in the same transaction.
            tx.execute(
                "INSERT INTO passkey_credentials (credential_id,user_id,public_key_cose,
                     transports_json,sign_count,created_at,last_used_at) VALUES ($1,$2,$3,$4,$5,$6,$7)",
                &[&credential.credential_id, &credential.user_id, &credential.public_key_cose,
                  &credential.transports_json, &sign_count, &credential.created_at, &credential.last_used_at],
            ).await.map_err(credential_insert_error)?;
            if tx.execute(
                "DELETE FROM user_activations WHERE user_id=$1 AND issuance_id=$2",
                &[&user.user_id, &issuance_id],
            ).await.map_err(unavailable)? != 1 {
                return Err(auth_error("activation_code_invalid", "activation issuance no longer exists"));
            }
            Ok(())
        }).await
    }
}

fn denied() -> Error {
    auth_error(
        "activation_code_invalid",
        "activation code is invalid, expired or locked",
    )
}

fn admin_denied() -> Error {
    Error::WorkspacePermissionDenied(
        "hosting_admin_required: a live hosting administrator is required".into(),
    )
}

fn handle_exists() -> Error {
    auth_error("auth_handle_exists", "handle is already registered")
}

fn hosting_create_conflict() -> Error {
    Error::Store("hosting-admin --create-user requires a new handle; no credentials issued".into())
}

async fn insert_user_identity(
    tx: &Transaction<'_>,
    handle: String,
    created_at: String,
) -> std::result::Result<UserRecord, tokio_postgres::Error> {
    let user = UserRecord {
        user_id: new_id("user"),
        account_id: new_id("acct-user"),
        display_name: handle.clone(),
        handle,
        updated_at: created_at.clone(),
        created_at,
    };
    tx.execute(
        "INSERT INTO accounts(account_id,kind,handle,display_name,created_at,updated_at)
         VALUES($1,'user',$2,$2,$3,$3)",
        &[&user.account_id, &user.handle, &user.created_at],
    )
    .await?;
    tx.execute(
        "INSERT INTO users(user_id,account_id,handle,display_name,created_at,updated_at)
         VALUES($1,$2,$3,$3,$4,$4)",
        &[
            &user.user_id,
            &user.account_id,
            &user.handle,
            &user.created_at,
        ],
    )
    .await?;
    Ok(user)
}

fn identity_insert_error(error: tokio_postgres::Error, on_handle_conflict: fn() -> Error) -> Error {
    if error.as_db_error().is_some_and(|db| {
        *db.code() == SqlState::UNIQUE_VIOLATION
            && matches!(
                db.constraint(),
                Some("accounts_kind_handle_key" | "users_handle_key")
            )
    }) {
        on_handle_conflict()
    } else {
        unavailable(error)
    }
}

fn credential_insert_error(error: tokio_postgres::Error) -> Error {
    if error.as_db_error().is_some_and(|db| {
        *db.code() == SqlState::UNIQUE_VIOLATION
            && matches!(
                db.constraint(),
                Some("passkey_credentials_pkey" | "passkey_metadata_key_reference_key")
            )
    }) {
        // Like the SQLite constraint failure, this is a storage error,
        // not an invalid issuance or evidence that the database is down.
        Error::Store("passkey uniqueness constraint failed".into())
    } else {
        unavailable(error)
    }
}

pub(super) fn read_user(row: Row) -> Result<UserRecord> {
    Ok(UserRecord {
        user_id: row.try_get(0).map_err(unavailable)?,
        account_id: row.try_get(1).map_err(unavailable)?,
        handle: row.try_get(2).map_err(unavailable)?,
        display_name: row.try_get(3).map_err(unavailable)?,
        created_at: row.try_get(4).map_err(unavailable)?,
        updated_at: row.try_get(5).map_err(unavailable)?,
    })
}

async fn find_user(tx: &Transaction<'_>, handle: &str) -> Result<Option<UserRecord>> {
    tx.query_opt(
        "SELECT user_id,account_id,handle,display_name,created_at,updated_at FROM users WHERE handle=$1",
        &[&handle],
    ).await.map_err(unavailable)?.map(read_user).transpose()
}

async fn lock_account(tx: &Transaction<'_>, account: &str) -> Result<bool> {
    Ok(tx
        .query_opt(
            "SELECT 1 FROM accounts WHERE account_id=$1 FOR SHARE",
            &[&account],
        )
        .await
        .map_err(unavailable)?
        .is_some())
}

async fn lock_admin_user(tx: &Transaction<'_>, actor: &RequestActor) -> Result<()> {
    tx.query_opt(
        "SELECT 1 FROM users WHERE user_id=$1 AND account_id=$2 FOR SHARE",
        &[&actor.user_id, &actor.account_id],
    )
    .await
    .map_err(unavailable)?
    .ok_or_else(admin_denied)?;
    Ok(())
}

async fn admin_row(tx: &Transaction<'_>, actor: &RequestActor, lock: bool) -> Result<bool> {
    let select = "SELECT 1 FROM hosting_administrators h
        JOIN users u ON u.user_id=h.user_id JOIN accounts a ON a.account_id=u.account_id
        WHERE u.user_id=$1 AND u.account_id=$2 AND a.kind='user'
          AND NOT EXISTS(SELECT 1 FROM user_activations p WHERE p.user_id=u.user_id)";
    // Account and user are already locked when holding the live admin grant.
    let sql = if lock {
        format!("{select} FOR SHARE OF h")
    } else {
        select.to_owned()
    };
    Ok(tx
        .query_opt(sql.as_str(), &[&actor.user_id, &actor.account_id])
        .await
        .map_err(unavailable)?
        .is_some())
}

async fn require_admin(tx: &Transaction<'_>, actor: &RequestActor) -> Result<()> {
    if !admin_row(tx, actor, true).await? {
        return Err(admin_denied());
    }
    Ok(())
}

/// Follow the catalog order (account -> user, never after locking a child).
/// Reissue, failed attempts and completion serialize on the same user; the
/// conflicting lock also orders them against Runtime binding authorization.
async fn lock_target(tx: &Transaction<'_>, target: &UserRecord) -> Result<Option<UserRecord>> {
    if !lock_account(tx, &target.account_id).await? {
        return Ok(None);
    }
    lock_target_user(tx, target).await
}

async fn lock_target_user(tx: &Transaction<'_>, target: &UserRecord) -> Result<Option<UserRecord>> {
    tx.query_opt(
        "SELECT user_id,account_id,handle,display_name,created_at,updated_at FROM users
           WHERE user_id=$1 AND account_id=$2 AND handle=$3 FOR NO KEY UPDATE",
        &[&target.user_id, &target.account_id, &target.handle],
    )
    .await
    .map_err(unavailable)?
    .map(read_user)
    .transpose()
}

async fn lock_for_reissue(
    tx: &Transaction<'_>,
    actor: &RequestActor,
    target: Option<&UserRecord>,
) -> Result<UserRecord> {
    let target_account = target.map_or(actor.account_id.as_str(), |u| &u.account_id);
    let accounts = tx.query(
        "SELECT account_id FROM accounts WHERE account_id IN ($1,$2) ORDER BY account_id FOR SHARE",
        &[&actor.account_id, &target_account],
    ).await.map_err(unavailable)?;
    let mut admin_account_locked = false;
    let mut target_account_locked = false;
    for row in &accounts {
        let id: &str = row.try_get(0).map_err(unavailable)?;
        admin_account_locked |= id == actor.account_id;
        target_account_locked |= id == target_account;
    }
    if !admin_account_locked {
        return Err(admin_denied());
    }
    // Order the two user locks by ID to avoid cross-reissue lock inversion.
    // If the actor is the target, take the stronger lock once (no upgrade).
    let user = match target.filter(|_| target_account_locked) {
        Some(target)
            if target.user_id == actor.user_id && target.account_id == actor.account_id =>
        {
            let user = lock_target_user(tx, target).await?;
            if user.is_none() {
                lock_admin_user(tx, actor).await?;
            }
            user
        }
        Some(target) if target.user_id < actor.user_id => {
            let user = lock_target_user(tx, target).await?;
            lock_admin_user(tx, actor).await?;
            user
        }
        target => {
            lock_admin_user(tx, actor).await?;
            match target {
                Some(target) => lock_target_user(tx, target).await?,
                None => None,
            }
        }
    };
    require_admin(tx, actor).await?;
    user.ok_or_else(denied)
}

async fn require_pending_target(
    tx: &Transaction<'_>,
    user: &UserRecord,
    issuance: Option<&str>,
) -> Result<()> {
    // New statement after acquiring the user lock: the pending state in a
    // pre-wait READ COMMITTED snapshot cannot authorize reissue or completion.
    let row = tx
        .query_opt(
            "SELECT p.issuance_id,p.expires_at,p.failed_attempts
           FROM users u JOIN accounts a ON a.account_id=u.account_id
                        JOIN user_activations p ON p.user_id=u.user_id
          WHERE u.user_id=$1 AND u.account_id=$2 AND u.handle=$3 AND a.kind='user'
            AND a.handle=u.handle
            AND NOT EXISTS (SELECT 1 FROM passkey_credentials c WHERE c.user_id=u.user_id)",
            &[&user.user_id, &user.account_id, &user.handle],
        )
        .await
        .map_err(unavailable)?
        .ok_or_else(denied)?;
    if let Some(issuance) = issuance {
        let id: &str = row.try_get(0).map_err(unavailable)?;
        let expiry: &str = row.try_get(1).map_err(unavailable)?;
        let attempts: i32 = row.try_get(2).map_err(unavailable)?;
        if id != issuance || attempts >= 5 || is_expired(expiry) {
            return Err(denied());
        }
    }
    Ok(())
}

#[derive(Clone, Copy)]
enum Issue {
    New,
    ReplacePending,
}

async fn issue(
    tx: &Transaction<'_>,
    user: UserRecord,
    operation: Issue,
) -> Result<ActivationCodeIssue> {
    let mut bytes = [0u8; 32];
    SystemRandom::new()
        .fill(&mut bytes)
        .map_err(|_| Error::Store("activation code entropy unavailable".into()))?;
    let code: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
    let expires_at = rfc3339_after(chrono::Duration::minutes(15));
    let issuance_id = new_id("activation");
    let sql = match operation {
        Issue::New => {
            "INSERT INTO user_activations(user_id,issuance_id,code_hash,expires_at,failed_attempts)
                        VALUES($1,$2,$3,$4,0)"
        }
        // Never use UPSERT here: reissue cannot recreate a missing pending row.
        Issue::ReplacePending => {
            "UPDATE user_activations SET issuance_id=$2,code_hash=$3,
                                  expires_at=$4,failed_attempts=0 WHERE user_id=$1"
        }
    };
    if tx
        .execute(
            sql,
            &[&user.user_id, &issuance_id, &token_hash(&code), &expires_at],
        )
        .await
        .map_err(unavailable)?
        != 1
    {
        return Err(denied());
    }
    Ok(ActivationCodeIssue {
        user,
        code,
        expires_at,
    })
}
