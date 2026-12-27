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
