-- SQLite plans are facts, not native admission or completion receipts. A Worker
-- can have several old plans. Preserve their exact text and nullable fields,
-- and keep them out of the native execution and receipt-replay decoder.
CREATE TABLE legacy_worker_removal_operations (
    operation_id TEXT PRIMARY KEY,
    plan_id TEXT NOT NULL UNIQUE,
    input_fingerprint TEXT NOT NULL,
    workspace_id TEXT NOT NULL REFERENCES workspaces(workspace_id) ON DELETE CASCADE,
    runtime_id TEXT NOT NULL,
    worker_id TEXT NOT NULL,
    worker_updated_at TEXT NOT NULL,
    policy_id TEXT NOT NULL,
    policy_digest TEXT NOT NULL,
    session_disposition TEXT NOT NULL CHECK (session_disposition IN ('archive', 'purge')),
    metadata_disposition TEXT NOT NULL CHECK (metadata_disposition IN ('tombstone', 'purge')),
    archive_retention_kind TEXT NOT NULL CHECK (archive_retention_kind IN ('forever', 'for_seconds')),
    archive_retention_seconds BIGINT,
    diagnostics_disposition TEXT NOT NULL CHECK (diagnostics_disposition IN ('retain', 'purge')),
    diagnostics_retention_seconds BIGINT,
    archive_id TEXT UNIQUE,
    blockers_json TEXT NOT NULL CHECK (json_typeof(blockers_json::json) = 'array'),
    state TEXT NOT NULL CHECK (state IN ('planned', 'blocked', 'executing', 'failed', 'stale', 'succeeded')),
    reason TEXT NOT NULL,
    failure_category TEXT,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    journal_removal_json TEXT CHECK (journal_removal_json IS NULL),
    FOREIGN KEY (workspace_id, runtime_id, worker_id)
        REFERENCES legacy_core_worker_launch_bindings(workspace_id, runtime_id, worker_id)
);
CREATE INDEX legacy_worker_removal_effect_fence ON legacy_worker_removal_operations
    (workspace_id, runtime_id, worker_id) WHERE state IN ('executing', 'failed', 'stale', 'succeeded');

CREATE TABLE legacy_worker_retention_audit_events (
    event_id TEXT PRIMARY KEY,
    operation_id TEXT NOT NULL REFERENCES legacy_worker_removal_operations(operation_id),
    workspace_id TEXT NOT NULL REFERENCES workspaces(workspace_id) ON DELETE CASCADE,
    event_kind TEXT NOT NULL,
    detail TEXT NOT NULL,
    created_at TEXT NOT NULL
);
CREATE TABLE legacy_worker_session_archives (
    archive_id TEXT PRIMARY KEY,
    workspace_id TEXT NOT NULL REFERENCES workspaces(workspace_id) ON DELETE CASCADE,
    runtime_id TEXT NOT NULL,
    worker_id TEXT NOT NULL,
    session_id TEXT NOT NULL,
    checksum_sha256 TEXT NOT NULL,
    content_bytes BIGINT NOT NULL CHECK (content_bytes >= 0),
    policy_id TEXT NOT NULL,
    policy_digest TEXT NOT NULL,
    operation_id TEXT NOT NULL UNIQUE REFERENCES legacy_worker_removal_operations(operation_id),
    committed_at TEXT NOT NULL,
    expires_at TEXT
);
CREATE TABLE legacy_worker_diagnostics_archives (
    operation_id TEXT PRIMARY KEY REFERENCES legacy_worker_removal_operations(operation_id),
    workspace_id TEXT NOT NULL REFERENCES workspaces(workspace_id) ON DELETE CASCADE,
    runtime_id TEXT NOT NULL,
    worker_id TEXT NOT NULL,
    policy_id TEXT NOT NULL,
    policy_digest TEXT NOT NULL,
    committed_at TEXT NOT NULL,
    expires_at TEXT
);
CREATE TABLE legacy_worker_tombstones (
    workspace_id TEXT NOT NULL REFERENCES workspaces(workspace_id) ON DELETE CASCADE,
    runtime_id TEXT NOT NULL,
    worker_id TEXT NOT NULL,
    display_name TEXT NOT NULL,
    profile TEXT,
    worker_created_at TEXT NOT NULL,
    removed_at TEXT NOT NULL,
    archive_id TEXT REFERENCES legacy_worker_session_archives(archive_id),
    policy_id TEXT NOT NULL,
    policy_digest TEXT NOT NULL,
    operation_id TEXT NOT NULL UNIQUE REFERENCES legacy_worker_removal_operations(operation_id),
    PRIMARY KEY (workspace_id, runtime_id, worker_id)
);
-- This historical grant is not consulted for live or archive access in PG.
CREATE TABLE legacy_worker_session_archive_observe_grants (
    workspace_id TEXT NOT NULL REFERENCES workspaces(workspace_id) ON DELETE CASCADE,
    archive_id TEXT NOT NULL REFERENCES legacy_worker_session_archives(archive_id) ON DELETE CASCADE,
    controller_runtime_id TEXT NOT NULL,
    controller_worker_id TEXT NOT NULL,
    subject_runtime_id TEXT NOT NULL,
    subject_worker_id TEXT NOT NULL,
    source_grant_id TEXT NOT NULL,
    granted_at TEXT NOT NULL,
    revoked_at TEXT,
    PRIMARY KEY (workspace_id, archive_id, controller_runtime_id, controller_worker_id, source_grant_id)
);

-- Normal cleanup reads also save observations. These are evidence only,
-- not Runtime inventory or authority to remove a Worker after cutover.
CREATE TABLE legacy_worker_registry_observations (
    workspace_id TEXT NOT NULL,
    runtime_id TEXT NOT NULL,
    worker_id TEXT NOT NULL,
    availability TEXT NOT NULL CHECK (availability IN ('observed', 'unavailable')),
    worker_json TEXT CHECK (json_typeof(worker_json::json) = 'object'),
    observed_at TEXT NOT NULL,
    PRIMARY KEY (workspace_id, runtime_id, worker_id),
    FOREIGN KEY (workspace_id, runtime_id, worker_id)
        REFERENCES worker_registry(workspace_id, runtime_id, worker_id) ON DELETE CASCADE
);

-- A newly admitted retirement uses the full native fences even when its
-- creation history predates PG. Exactly one launch FK still applies. Existing
-- PG rows all retain their original native FK, including executing rows.
ALTER TABLE worker_removal_operations
    ADD COLUMN legacy_launch BOOLEAN NOT NULL DEFAULT FALSE,
    ADD COLUMN native_launch_worker_id TEXT GENERATED ALWAYS AS
        (CASE WHEN NOT legacy_launch THEN worker_id END) STORED,
    ADD COLUMN legacy_launch_worker_id TEXT GENERATED ALWAYS AS
        (CASE WHEN legacy_launch THEN worker_id END) STORED,
    ADD CONSTRAINT worker_removal_native_launch_fkey
        FOREIGN KEY (workspace_id, runtime_id, native_launch_worker_id)
        REFERENCES core_worker_launch_bindings(workspace_id, runtime_id, worker_id),
    ADD CONSTRAINT worker_removal_legacy_launch_fkey
        FOREIGN KEY (workspace_id, runtime_id, legacy_launch_worker_id)
        REFERENCES legacy_core_worker_launch_bindings(workspace_id, runtime_id, worker_id),
    DROP CONSTRAINT worker_removal_operations_workspace_id_runtime_id_worker_i_fkey;

-- A catalog owner can explicitly replace the historical Runtime key through
-- the ordinary generation CAS. Until then (including every v8 upgrade),
-- imported trust remains quarantined. Keep the provenance marker after CAS.
ALTER TABLE legacy_workspace_runtime_bindings
    ADD COLUMN reauthorized BOOLEAN NOT NULL DEFAULT FALSE;
