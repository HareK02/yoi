-- Approval commits only a User selection. The poll that consumes it inserts
-- the bearer digest in the same transaction. No recoverable bearer is stored.
CREATE TABLE device_authorizations (
    device_digest TEXT PRIMARY KEY,
    approval_code TEXT NOT NULL UNIQUE,
    client_name TEXT,
    expires_at TIMESTAMPTZ NOT NULL,
    approved_user_id TEXT REFERENCES users(user_id) ON DELETE CASCADE,
    consumed BOOLEAN NOT NULL DEFAULT FALSE
);

-- Offline import evidence, never used as authority for approval or exchange.
-- Identifiers here are historical (not live token FKs); deleting a user or
-- token later must not rewrite what was observed at cutover. Text preserves
-- the original timestamp precision and spelling rather than PG's clock type.
CREATE TABLE legacy_device_authorization_history (
    device_digest TEXT PRIMARY KEY,
    created_at TEXT NOT NULL,
    expires_at TEXT NOT NULL,
    approved_at TEXT,
    consumed_at TEXT,
    api_token_id TEXT
);
