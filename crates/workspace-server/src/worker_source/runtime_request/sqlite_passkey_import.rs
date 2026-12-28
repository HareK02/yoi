//! Preserve ceremony and result state without giving it credential ownership.

use rusqlite::Connection;

use super::{Kind, Source, Table, reject};
use crate::Result;

pub(super) const TABLES: &[Table] = &[
    table!(auth_challenges: challenge_id Text, ceremony Text, challenge Text, user_id Text, rp_id Text, origin Text, state_json Text, expires_at Text, created_at Text, consumed_at Text),
    table!(passkey_addition_codes: user_id Text, issuance_id Text, code_hash Text, target_origin Text, rp_id Text, expires_at Text, failed_attempts Int32),
    table!(passkey_addition_receipts: challenge_id Text, credential_id Text, user_id Text, authentication_reference Text),
];

pub(super) fn validate(conn: &Connection) -> Result<()> {
    // SQLite's two independent FKs don't establish that the saved user owns
    // the credential. Reject contradictions rather than reassigning a result.
    if conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM main.passkey_addition_receipts r
         WHERE NOT EXISTS (SELECT 1 FROM main.passkey_credentials c
                           WHERE c.credential_id=r.credential_id AND c.user_id=r.user_id))",
        [],
        |row| row.get::<_, bool>(0),
    )? {
        return Err(reject(
            "SQLite passkey addition receipt lacks its credential owner",
        ));
    }
    Ok(())
}
