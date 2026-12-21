-- Historical grants are audit only. Drive nodes, operation receipts and blobs
-- still belong to the workspace-drive feature store, not the shared catalog.
CREATE TABLE workspace_drive_grants (
    workspace_id TEXT NOT NULL REFERENCES workspaces(workspace_id) ON DELETE CASCADE,
    grant_id BIGINT PRIMARY KEY,
    runtime_id TEXT NOT NULL,
    worker_id TEXT NOT NULL,
    access TEXT NOT NULL CHECK (access IN ('read_only', 'read_write')),
    revoked BOOLEAN NOT NULL DEFAULT FALSE,
    created_by TEXT NOT NULL,
    created_at TEXT NOT NULL,
    revoked_by TEXT,
    revoked_at TEXT,
    CHECK((NOT revoked AND revoked_by IS NULL AND revoked_at IS NULL)
       OR (revoked AND revoked_by IS NOT NULL AND revoked_at IS NOT NULL))
);
CREATE UNIQUE INDEX workspace_drive_grants_active_worker
    ON workspace_drive_grants(workspace_id, runtime_id, worker_id) WHERE NOT revoked;

-- Preserve historic rows across Worker removal, without making them usable
-- during a later lifetime of the same Runtime/Worker identity.
CREATE FUNCTION revoke_drive_grants_on_worker_removal() RETURNS trigger
LANGUAGE plpgsql AS $$
BEGIN
    UPDATE yoi_catalog.workspace_drive_grants
    SET revoked = TRUE, revoked_by = 'server:worker-removal',
        revoked_at = to_char(clock_timestamp() AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.MS"Z"')
    WHERE workspace_id = OLD.workspace_id AND runtime_id = OLD.runtime_id
      AND worker_id = OLD.worker_id AND NOT revoked;
    RETURN OLD;
END;
$$;
CREATE TRIGGER workspace_drive_grants_worker_deleted
    BEFORE DELETE ON worker_registry FOR EACH ROW
    EXECUTE FUNCTION revoke_drive_grants_on_worker_removal();

-- The attached SQLite writer lock was common to file effects and authority
-- writers. With separate stores, validation servers must agree on the physical
-- owner of the existing file lock. This carries no imported data, path, policy,
-- or opening mode. The audit table above has no dependency on this row.
CREATE TABLE drive_storage_placement (
    singleton BOOL PRIMARY KEY CHECK (singleton),
    data_directory TEXT NOT NULL,
    feature_directory TEXT NOT NULL
);

-- A signed Worker launch records its issuer in the existing delegation grant.
-- Preserve Account attribution on Account launches; do not fabricate an Account
-- to satisfy the prior Account-only reservation shape.
ALTER TABLE core_worker_launch_bindings ALTER COLUMN caller_account_id DROP NOT NULL;
