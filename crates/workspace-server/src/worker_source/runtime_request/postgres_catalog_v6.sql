-- Bounded ordinary Worker lifecycle. Reserve the identity and bind its grant
-- in one transaction. Retain reservation and grant tombstones after removal.
CREATE TABLE worker_registry (
    workspace_id TEXT NOT NULL REFERENCES workspaces(workspace_id) ON DELETE CASCADE,
    runtime_id TEXT NOT NULL,
    worker_id TEXT NOT NULL,
    display_name TEXT NOT NULL,
    profile TEXT,
    retention_state TEXT NOT NULL CHECK (retention_state IN ('normal', 'pinned')),
    transcript_ref TEXT,
    session_ref TEXT,
    summary_ref TEXT,
    diagnostics_ref TEXT,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    PRIMARY KEY (workspace_id, runtime_id, worker_id)
);

CREATE TABLE worker_create_reservations (
    workspace_id TEXT NOT NULL REFERENCES workspaces(workspace_id) ON DELETE CASCADE,
    allocation_key TEXT NOT NULL,
    worker_id TEXT NOT NULL,
    runtime_id TEXT NOT NULL,
    create_fingerprint TEXT NOT NULL,
    state TEXT NOT NULL CHECK (state IN ('reserved', 'created', 'removed')),
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    request_fingerprint TEXT,
    initialization_binding TEXT,
    subjektiv_memory_language TEXT,
    singleton_key TEXT,
    singleton_generation BIGINT CHECK (singleton_generation > 0),
    startup_failure_json TEXT CHECK (octet_length(startup_failure_json) <= 32768),
    feature_initialization_json TEXT CHECK (
        octet_length(feature_initialization_json) <= 131072
        AND jsonb_typeof(feature_initialization_json::jsonb) = 'array'
    ),
    PRIMARY KEY (workspace_id, allocation_key),
    UNIQUE (workspace_id, worker_id),
    CHECK ((singleton_key IS NULL) = (singleton_generation IS NULL))
);

CREATE TABLE worker_singleton_owners (
    workspace_id TEXT NOT NULL REFERENCES workspaces(workspace_id) ON DELETE CASCADE,
    singleton_key TEXT NOT NULL,
    runtime_id TEXT NOT NULL,
    worker_id TEXT NOT NULL,
    generation BIGINT NOT NULL CHECK (generation > 0),
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    PRIMARY KEY (workspace_id, singleton_key),
    UNIQUE (workspace_id, worker_id)
);

-- Same column and identity keys as launch_policy_current.sql. Only account
-- roots are supported here; no policy catalog or delegated grant writer yet.
CREATE TABLE core_worker_execution_grants (
    workspace_id TEXT NOT NULL REFERENCES workspaces(workspace_id),
    grant_id TEXT NOT NULL,
    creation_operation_id TEXT NOT NULL,
    runtime_id TEXT NOT NULL,
    worker_id TEXT NOT NULL,
    grant_json TEXT NOT NULL,
    policy_id TEXT CHECK (policy_id IS NULL),
    policy_authorization_key TEXT CHECK (policy_authorization_key IS NULL),
    revoked INTEGER NOT NULL DEFAULT 0 CHECK (revoked IN (0, 1)),
    PRIMARY KEY (workspace_id, grant_id),
    UNIQUE (workspace_id, creation_operation_id),
    UNIQUE (workspace_id, runtime_id, worker_id)
);

CREATE TABLE core_worker_grant_revocations (
    workspace_id TEXT NOT NULL,
    operation_key TEXT NOT NULL,
    actor_account_id TEXT NOT NULL,
    grant_id TEXT NOT NULL,
    PRIMARY KEY (workspace_id, operation_key),
    FOREIGN KEY (workspace_id, grant_id) REFERENCES core_worker_execution_grants(workspace_id, grant_id)
);

-- Frozen launch and completion bind the operation, grant and Runtime identity.
CREATE TABLE core_worker_launch_bindings (
    workspace_id TEXT NOT NULL,
    operation_id TEXT NOT NULL,
    caller_account_id TEXT NOT NULL REFERENCES accounts(account_id),
    caller_fingerprint TEXT NOT NULL CHECK (length(caller_fingerprint) > 0),
    runtime_id TEXT NOT NULL,
    worker_id TEXT NOT NULL,
    runtime_binding_id TEXT NOT NULL CHECK (length(runtime_binding_id) > 0),
    grant_id TEXT NOT NULL,
    config_bundle_json TEXT NOT NULL,
    completion_json TEXT,
    PRIMARY KEY (workspace_id, operation_id),
    UNIQUE (workspace_id, runtime_id, worker_id),
    UNIQUE (workspace_id, grant_id),
    FOREIGN KEY (workspace_id, operation_id)
        REFERENCES worker_create_reservations(workspace_id, allocation_key),
    FOREIGN KEY (workspace_id, grant_id)
        REFERENCES core_worker_execution_grants(workspace_id, grant_id)
);

-- Ordinary account cleanup only. A retained executing operation is receipt-only:
-- neither a process restart nor an unknown Runtime result admits another dispatch.
CREATE TABLE worker_removal_operations (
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
    blockers_json TEXT NOT NULL,
    state TEXT NOT NULL CHECK (state IN ('executing', 'succeeded')),
    reason TEXT NOT NULL,
    failure_category TEXT,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    runtime_binding_id TEXT NOT NULL CHECK (length(runtime_binding_id) > 0),
    worker_observation_fingerprint TEXT NOT NULL CHECK (length(worker_observation_fingerprint) = 64),
    completion_fingerprint TEXT CHECK (length(completion_fingerprint) = 64),
    UNIQUE (workspace_id, runtime_id, worker_id),
    FOREIGN KEY (workspace_id, runtime_id, worker_id)
        REFERENCES core_worker_launch_bindings(workspace_id, runtime_id, worker_id),
    FOREIGN KEY (workspace_id, policy_id, policy_digest)
        REFERENCES workspace_worker_retention_policy_snapshots(workspace_id, policy_id, policy_digest),
    CHECK ((state = 'succeeded') = (completion_fingerprint IS NOT NULL)),
    CHECK (blockers_json::jsonb = '[]'::jsonb AND failure_category IS NULL),
    CHECK ((session_disposition = 'archive') = (archive_id IS NOT NULL)),
    CHECK ((archive_retention_kind = 'forever' AND archive_retention_seconds IS NULL)
        OR (archive_retention_kind = 'for_seconds' AND archive_retention_seconds > 0
            AND archive_retention_seconds IS NOT NULL)),
    CHECK ((diagnostics_disposition = 'purge' AND diagnostics_retention_seconds IS NULL)
        OR (diagnostics_disposition = 'retain' AND diagnostics_retention_seconds > 0
            AND diagnostics_retention_seconds IS NOT NULL))
);

CREATE TABLE worker_retention_audit_events (
    event_id TEXT PRIMARY KEY,
    operation_id TEXT NOT NULL REFERENCES worker_removal_operations(operation_id),
    workspace_id TEXT NOT NULL REFERENCES workspaces(workspace_id) ON DELETE CASCADE,
    event_kind TEXT NOT NULL,
    detail TEXT NOT NULL,
    created_at TEXT NOT NULL
);

CREATE TABLE worker_session_archives (
    archive_id TEXT PRIMARY KEY,
    workspace_id TEXT NOT NULL REFERENCES workspaces(workspace_id) ON DELETE CASCADE,
    runtime_id TEXT NOT NULL,
    worker_id TEXT NOT NULL,
    session_id TEXT NOT NULL,
    checksum_sha256 TEXT NOT NULL,
    content_bytes BIGINT NOT NULL CHECK (content_bytes >= 0),
    policy_id TEXT NOT NULL,
    policy_digest TEXT NOT NULL,
    operation_id TEXT NOT NULL UNIQUE REFERENCES worker_removal_operations(operation_id),
    committed_at TEXT NOT NULL,
    expires_at TEXT
);

CREATE TABLE worker_diagnostics_archives (
    operation_id TEXT PRIMARY KEY REFERENCES worker_removal_operations(operation_id),
    workspace_id TEXT NOT NULL REFERENCES workspaces(workspace_id) ON DELETE CASCADE,
    runtime_id TEXT NOT NULL,
    worker_id TEXT NOT NULL,
    policy_id TEXT NOT NULL,
    policy_digest TEXT NOT NULL,
    committed_at TEXT NOT NULL,
    expires_at TEXT NOT NULL
);

CREATE TABLE worker_tombstones (
    workspace_id TEXT NOT NULL REFERENCES workspaces(workspace_id) ON DELETE CASCADE,
    runtime_id TEXT NOT NULL,
    worker_id TEXT NOT NULL,
    display_name TEXT NOT NULL,
    profile TEXT,
    worker_created_at TEXT NOT NULL,
    removed_at TEXT NOT NULL,
    archive_id TEXT REFERENCES worker_session_archives(archive_id),
    policy_id TEXT NOT NULL,
    policy_digest TEXT NOT NULL,
    operation_id TEXT NOT NULL UNIQUE REFERENCES worker_removal_operations(operation_id),
    PRIMARY KEY (workspace_id, runtime_id, worker_id)
);
