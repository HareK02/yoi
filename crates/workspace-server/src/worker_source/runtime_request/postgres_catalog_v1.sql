-- The version marker is committed in the same transaction as every catalog object.
CREATE TABLE catalog_identity (
    singleton BOOLEAN PRIMARY KEY CHECK (singleton),
    catalog_id TEXT NOT NULL,
    schema_version INTEGER NOT NULL CHECK (schema_version > 0)
);

-- Receipts outlive a deleted Workspace. The scan only discovers outstanding
-- work; executing it still requires the actual Worker/Workdir/Drive stores.
CREATE TABLE workspace_deletion_operations (
    operation_id TEXT PRIMARY KEY,
    request_fingerprint TEXT NOT NULL,
    workspace_id TEXT NOT NULL,
    workspace_display_name TEXT NOT NULL,
    workspace_updated_at TEXT NOT NULL,
    owner_account_id TEXT NOT NULL REFERENCES accounts(account_id) ON DELETE RESTRICT,
    actor_account_id TEXT NOT NULL REFERENCES accounts(account_id) ON DELETE RESTRICT,
    state TEXT NOT NULL CHECK (state IN ('queued', 'running', 'blocked', 'failed', 'succeeded')),
    resource_counts_json TEXT NOT NULL,
    child_operation_ids_json TEXT NOT NULL,
    blockers_json TEXT NOT NULL,
    failure_category TEXT,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    completed_at TEXT
);
CREATE INDEX workspace_deletion_operations_workspace_recent
    ON workspace_deletion_operations(workspace_id, created_at DESC);
CREATE INDEX workspace_deletion_operations_resumable
    ON workspace_deletion_operations(created_at COLLATE "C", operation_id COLLATE "C")
    WHERE state IN ('queued', 'running');

-- Existing sessions participate in current credential resolution. Session
-- issuance and passkey ceremonies are not provided by validation mode.
CREATE TABLE browser_sessions (
    session_id TEXT PRIMARY KEY,
    token_hash TEXT NOT NULL UNIQUE,
    user_id TEXT NOT NULL REFERENCES users(user_id) ON DELETE CASCADE,
    created_at TEXT NOT NULL,
    expires_at TEXT NOT NULL,
    revoked_at TEXT
);
