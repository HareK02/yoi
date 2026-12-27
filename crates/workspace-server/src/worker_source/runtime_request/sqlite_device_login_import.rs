//! Translate only the live decision and one-time exchange fence. An old
//! approval that created a token but did not deliver it is not a new approval
//! to issue another token. Retain the opaque code digest, not the old secret.

use chrono::DateTime;
use rusqlite::Connection;
use tokio_postgres::Transaction;

use super::{reject, unavailable};
use crate::{Result, auth::token_hash};

pub(super) const SOURCE: &str = "device_login_flows";

#[derive(Eq, Ord, PartialEq, PartialOrd)]
struct Authorization {
    digest: String,
    approval_code: String,
    client_name: Option<String>,
    expiry_micros: i64,
    approved_user: Option<String>,
    consumed: bool,
}

pub(super) struct Authorizations {
    rows: Vec<Authorization>,
    must_be_expired: Vec<String>,
}

impl Authorizations {
    pub(super) fn read(conn: &Connection) -> Result<Self> {
        let mut stmt = conn.prepare(
            "SELECT f.device_code,f.user_code,f.client_name,f.expires_at,f.user_id,
                    f.approved_at IS NOT NULL,f.consumed_at IS NOT NULL,
                    f.issued_access_token,f.api_token_id,t.token_hash,t.user_id
             FROM main.device_login_flows f LEFT JOIN main.api_tokens t ON t.token_id=f.api_token_id",
        )?;
        let mut records = stmt.query([])?;
        let mut rows = Vec::new();
        let mut must_be_expired = Vec::new();
        while let Some(row) = records.next()? {
            let invalid = || reject("inconsistent SQLite device authorization");
            let device_code: String = row.get(0)?;
            let approval_code: String = row.get(1)?;
            let client_name: Option<String> = row.get(2)?;
            let expiry: String = row.get(3)?;
            let user: Option<String> = row.get(4)?;
            let approved: bool = row.get(5)?;
            let consumed: bool = row.get(6)?;
            let undelivered_token: Option<String> = row.get(7)?;
            let token_id: Option<String> = row.get(8)?;
            let saved_token_hash: Option<String> = row.get(9)?;
            let saved_token_user: Option<String> = row.get(10)?;
            if device_code.is_empty()
                || approval_code.is_empty()
                || approval_code.contains('\0')
                || approval_code.trim().to_ascii_uppercase() != approval_code
                || client_name.as_deref().is_some_and(|v| v.contains('\0'))
                || (!approved
                    && (user.is_some()
                        || token_id.is_some()
                        || undelivered_token.is_some()
                        || consumed))
                || (consumed && undelivered_token.is_some())
                || (token_id.is_some()
                    && (user.is_none() || saved_token_user != user || saved_token_hash.is_none()))
                || (approved
                    && !consumed
                    && !undelivered_token.as_deref().is_some_and(|raw| {
                        !raw.is_empty()
                            && saved_token_hash
                                .as_ref()
                                .is_none_or(|digest| token_hash(raw) == *digest)
                    }))
            {
                return Err(invalid());
            }
            // PostgreSQL stores microseconds. Floor rather than round so an
            // authorization cannot live any longer than in the old catalog.
            let expiry_micros = DateTime::parse_from_rfc3339(&expiry)
                .map_err(|_| invalid())?
                .timestamp_micros();
            let digest = token_hash(&device_code);
            if approved && !consumed {
                must_be_expired.push(digest.clone());
            }
            rows.push(Authorization {
                digest,
                approval_code,
                client_name,
                expiry_micros,
                approved_user: user,
                // An expired old approval is unconditionally fenced once
                // migrated, even if the PostgreSQL clock later goes backwards.
                consumed: approved,
            });
        }
        rows.sort_unstable();
        Ok(Self {
            rows,
            must_be_expired,
        })
    }

    pub(super) async fn insert(&self, tx: &Transaction<'_>) -> Result<()> {
        for row in &self.rows {
            let expiry = DateTime::from_timestamp_micros(row.expiry_micros)
                .ok_or_else(|| reject("invalid SQLite device authorization expiry"))?
                .to_rfc3339();
            tx.execute(
                "INSERT INTO device_authorizations
                    (device_digest,approval_code,client_name,expires_at,approved_user_id,consumed)
                 VALUES ($1,$2,$3,$4::text::timestamptz,$5,$6)",
                &[
                    &row.digest,
                    &row.approval_code,
                    &row.client_name,
                    &expiry,
                    &row.approved_user,
                    &row.consumed,
                ],
            )
            .await
            .map_err(unavailable)?;
        }
        if !self.must_be_expired.is_empty() {
            // Compare to the target clock once, without a per-row select or
            // reconstructing/minting an old bearer during admission.
            let unsafe_to_transfer: bool = tx
                .query_one(
                    "SELECT EXISTS (SELECT 1 FROM device_authorizations
                    WHERE device_digest=ANY($1) AND expires_at >= statement_timestamp())",
                    &[&self.must_be_expired],
                )
                .await
                .map_err(unavailable)?
                .try_get(0)
                .map_err(unavailable)?;
            if unsafe_to_transfer {
                return Err(reject(
                    "unexpired SQLite device approval has an undelivered token; drain before cutover",
                ));
            }
        }
        Ok(())
    }

    pub(super) async fn reconcile(&self, tx: &Transaction<'_>) -> Result<()> {
        let mut saved = tx.query(
            "SELECT device_digest,approval_code,client_name,(extract(epoch FROM expires_at)*1000000)::bigint,
                    approved_user_id,consumed FROM device_authorizations",
            &[],
        ).await.map_err(unavailable)?.into_iter().map(|row| {
            Ok(Authorization {
                digest: row.try_get(0).map_err(unavailable)?,
                approval_code: row.try_get(1).map_err(unavailable)?,
                client_name: row.try_get(2).map_err(unavailable)?,
                expiry_micros: row.try_get(3).map_err(unavailable)?,
                approved_user: row.try_get(4).map_err(unavailable)?,
                consumed: row.try_get(5).map_err(unavailable)?,
            })
        }).collect::<Result<Vec<_>>>()?;
        saved.sort_unstable();
        if saved != self.rows {
            return Err(reject(
                "PostgreSQL comparison mismatch in device authorization fences",
            ));
        }
        Ok(())
    }
}
