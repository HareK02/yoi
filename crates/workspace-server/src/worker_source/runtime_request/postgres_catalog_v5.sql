CREATE TABLE yoi_catalog.workspace_worker_retention_policy_snapshots (
    workspace_id TEXT NOT NULL REFERENCES yoi_catalog.workspaces(workspace_id) ON DELETE CASCADE,
    policy_id TEXT NOT NULL,
    policy_digest TEXT NOT NULL CHECK (length(policy_digest) > 0),
    session_disposition TEXT NOT NULL CHECK (session_disposition IN ('archive', 'purge')),
    metadata_disposition TEXT NOT NULL CHECK (metadata_disposition IN ('tombstone', 'purge')),
    archive_retention_kind TEXT NOT NULL CHECK (archive_retention_kind IN ('forever', 'for_seconds')),
    archive_retention_seconds BIGINT,
    diagnostics_disposition TEXT NOT NULL CHECK (diagnostics_disposition IN ('purge', 'retain')),
    diagnostics_retention_seconds BIGINT,
    created_at TEXT NOT NULL,
    PRIMARY KEY (workspace_id, policy_id, policy_digest),
    CHECK ((archive_retention_kind = 'forever' AND archive_retention_seconds IS NULL)
        OR (archive_retention_kind = 'for_seconds' AND archive_retention_seconds IS NOT NULL
            AND archive_retention_seconds > 0)),
    CHECK ((diagnostics_disposition = 'purge' AND diagnostics_retention_seconds IS NULL)
        OR (diagnostics_disposition = 'retain' AND diagnostics_retention_seconds IS NOT NULL
            AND diagnostics_retention_seconds > 0))
);

CREATE TABLE yoi_catalog.workspace_worker_retention_policies (
    workspace_id TEXT PRIMARY KEY REFERENCES yoi_catalog.workspaces(workspace_id) ON DELETE CASCADE,
    policy_id TEXT NOT NULL,
    policy_digest TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    FOREIGN KEY (workspace_id, policy_id, policy_digest)
        REFERENCES yoi_catalog.workspace_worker_retention_policy_snapshots(workspace_id, policy_id, policy_digest)
);
