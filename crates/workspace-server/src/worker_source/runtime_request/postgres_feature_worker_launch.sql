-- An alias is frozen launch input for an existing Feature reservation, not a
-- replayed response or a runtime registration assertion.
CREATE TABLE worker_create_operation_bindings (
    workspace_id TEXT NOT NULL,
    operation_id TEXT NOT NULL CHECK (length(trim(operation_id)) > 0),
    caller_fingerprint TEXT NOT NULL CHECK (length(trim(caller_fingerprint)) > 0),
    allocation_key TEXT NOT NULL,
    profile TEXT NOT NULL CHECK (length(trim(profile)) > 0),
    config_bundle_json TEXT NOT NULL CHECK (jsonb_typeof(config_bundle_json::jsonb) = 'object'),
    PRIMARY KEY (workspace_id, operation_id),
    FOREIGN KEY (workspace_id, allocation_key)
        REFERENCES worker_create_reservations(workspace_id, allocation_key)
);
CREATE INDEX worker_create_operation_allocation
    ON worker_create_operation_bindings(workspace_id, allocation_key);
