-- Offline conversion of ceremony state and addition results. This is not an
-- authentication/API cutover. Credentials and key references still belong to
-- passkey_credentials / passkey_metadata; none of these rows issues a session,
-- makes a credential, or reopens a consumed challenge.
CREATE TABLE auth_challenges (
    challenge_id TEXT PRIMARY KEY,
    ceremony TEXT NOT NULL CHECK (ceremony IN ('passkey_registration', 'passkey_login')),
    challenge TEXT NOT NULL UNIQUE,
    user_id TEXT REFERENCES users(user_id) ON DELETE CASCADE,
    rp_id TEXT NOT NULL,
    origin TEXT NOT NULL,
    state_json TEXT,
    expires_at TEXT NOT NULL,
    created_at TEXT NOT NULL,
    consumed_at TEXT
);

CREATE TABLE passkey_addition_codes (
    user_id TEXT PRIMARY KEY REFERENCES users(user_id) ON DELETE CASCADE,
    issuance_id TEXT NOT NULL UNIQUE,
    code_hash TEXT NOT NULL,
    target_origin TEXT NOT NULL,
    rp_id TEXT NOT NULL,
    expires_at TEXT NOT NULL,
    failed_attempts INTEGER NOT NULL DEFAULT 0 CHECK (failed_attempts BETWEEN 0 AND 5)
);

ALTER TABLE passkey_credentials ADD CONSTRAINT passkey_credential_owner_unique
    UNIQUE (credential_id, user_id);

-- Original authentication is correlation evidence, not current authority.
-- The receipt's challenge ID is a lookup key, not a dependency on a retained
-- challenge or the continued existence of the original session/token.
CREATE TABLE passkey_addition_receipts (
    challenge_id TEXT PRIMARY KEY,
    credential_id TEXT NOT NULL UNIQUE,
    user_id TEXT NOT NULL,
    authentication_reference TEXT NOT NULL,
    CONSTRAINT passkey_receipt_credential_owner FOREIGN KEY (credential_id, user_id)
        REFERENCES passkey_credentials(credential_id, user_id) ON DELETE CASCADE
);
