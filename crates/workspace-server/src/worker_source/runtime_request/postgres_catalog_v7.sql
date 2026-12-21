-- Historical grants are audit only. Drive nodes, operation receipts and blobs
-- still belong to the workspace-drive feature store, not the shared catalog.
CREATE TABLE workspace_drive_grants (
    workspace_id TEXT NOT NULL REFERENCES workspaces(workspace_id) ON DELETE CASCADE,
    grant_id BIGINT PRIMARY KEY CHECK (grant_id > 0),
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
CREATE INDEX workspace_drive_grants_workspace_page ON workspace_drive_grants(workspace_id, grant_id);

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

-- One physical Host placement for every process using this catalog. This
-- non-rebindable pointer is not a record of Drive operations or grants.
CREATE TABLE drive_storage_placement (
    singleton BOOL PRIMARY KEY CHECK (singleton),
    data_root TEXT NOT NULL,
    data_directory TEXT NOT NULL,
    feature_directory TEXT NOT NULL,
    existing_only BOOL NOT NULL
);
