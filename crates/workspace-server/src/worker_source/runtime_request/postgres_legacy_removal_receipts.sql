-- Keep the original Repository identity and receipt, not an active Repository
-- registration. The original actor need not remain in the account catalog.
CREATE TABLE yoi_catalog.legacy_repository_unregistration_receipts (
    workspace_id TEXT NOT NULL REFERENCES yoi_catalog.workspaces(workspace_id) ON DELETE CASCADE,
    operation_key TEXT NOT NULL,
    repository_key TEXT NOT NULL,
    registration_id TEXT NOT NULL,
    registration_json TEXT NOT NULL,
    unregistered_by_account_id TEXT NOT NULL,
    unregistered_at TEXT NOT NULL,
    PRIMARY KEY (workspace_id, operation_key),
    UNIQUE (workspace_id, registration_id),
    CHECK (json_typeof(registration_json::json) = 'object'),
    CHECK ((registration_json::json ->> 'workspace_id') IS NOT DISTINCT FROM workspace_id),
    CHECK ((registration_json::json ->> 'repository_key') IS NOT DISTINCT FROM repository_key),
    CHECK ((registration_json::json ->> 'repository_id') IS NOT DISTINCT FROM registration_id)
);

-- expected_binding_id is a CAS operand, not a foreign key to a possibly removed
-- or replaced binding. Cleanup-pending is distinct from a successful receipt.
CREATE TABLE yoi_catalog.legacy_runtime_removal_operations (
    operation_id TEXT PRIMARY KEY,
    workspace_id TEXT NOT NULL REFERENCES yoi_catalog.workspaces(workspace_id) ON DELETE CASCADE,
    runtime_id TEXT NOT NULL,
    request_fingerprint TEXT NOT NULL,
    expected_binding_id TEXT NOT NULL CHECK (length(expected_binding_id) > 0),
    config_digest TEXT NOT NULL CHECK (length(config_digest) > 0),
    state TEXT NOT NULL CHECK (state IN ('pending', 'cleanup_pending', 'succeeded', 'failed')),
    failure_category TEXT,
    binding_removed INTEGER NOT NULL CHECK (binding_removed IN (0, 1)),
    runtime_registration_removed INTEGER CHECK (runtime_registration_removed IN (0, 1)),
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    completed_at TEXT,
    CHECK ((state IN ('cleanup_pending', 'succeeded')) = (binding_removed = 1)),
    CHECK ((state = 'succeeded') = (runtime_registration_removed IS NOT NULL)),
    CHECK ((state IN ('failed', 'succeeded')) = (completed_at IS NOT NULL)),
    CHECK ((state = 'failed') = (failure_category IS NOT NULL))
);

-- The SQLite guard is Runtime-wide, not scoped to a single Workspace.
CREATE UNIQUE INDEX legacy_runtime_removal_one_active_runtime
ON yoi_catalog.legacy_runtime_removal_operations (runtime_id)
WHERE state IN ('pending', 'cleanup_pending');

CREATE FUNCTION yoi_catalog.reject_legacy_removal_receipt_update()
RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    RAISE EXCEPTION 'retained SQLite removal receipt is immutable';
END;
$$;

CREATE TRIGGER legacy_repository_unregistration_receipt_immutable
    BEFORE UPDATE ON yoi_catalog.legacy_repository_unregistration_receipts
    FOR EACH ROW EXECUTE FUNCTION yoi_catalog.reject_legacy_removal_receipt_update();
CREATE TRIGGER legacy_runtime_removal_operation_immutable
    BEFORE UPDATE ON yoi_catalog.legacy_runtime_removal_operations
    FOR EACH ROW EXECUTE FUNCTION yoi_catalog.reject_legacy_removal_receipt_update();
