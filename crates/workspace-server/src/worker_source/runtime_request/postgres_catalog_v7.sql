-- Imported SQLite facts only. The legacy binding has no captured Runtime
-- binding generation, caller account column, grant ID column or completion.
-- Do not migrate these rows into the native launch writer's table.
ALTER TABLE worker_create_reservations ADD CONSTRAINT worker_reservation_launch_identity
    UNIQUE (workspace_id, allocation_key, runtime_id, worker_id);
ALTER TABLE worker_create_reservations ADD CONSTRAINT worker_reservation_runtime_worker
    UNIQUE (workspace_id, runtime_id, worker_id);
ALTER TABLE core_worker_execution_grants ADD CONSTRAINT core_worker_grant_launch_identity
    UNIQUE (workspace_id, creation_operation_id, runtime_id, worker_id);

CREATE TABLE legacy_core_worker_launch_bindings (
    workspace_id TEXT NOT NULL,
    operation_id TEXT NOT NULL,
    caller_fingerprint TEXT NOT NULL CHECK (length(caller_fingerprint) > 0),
    runtime_id TEXT NOT NULL,
    worker_id TEXT NOT NULL,
    config_bundle_json TEXT NOT NULL,
    PRIMARY KEY (workspace_id, operation_id),
    UNIQUE (workspace_id, runtime_id, worker_id),
    FOREIGN KEY (workspace_id, operation_id, runtime_id, worker_id)
        REFERENCES worker_create_reservations (workspace_id, allocation_key, runtime_id, worker_id),
    FOREIGN KEY (workspace_id, operation_id, runtime_id, worker_id)
        REFERENCES core_worker_execution_grants (workspace_id, creation_operation_id, runtime_id, worker_id)
);

-- This is provenance, not a second binding or a change to the original key,
-- timestamps, or revocation state. A marked binding is not native authority.
CREATE TABLE legacy_workspace_runtime_bindings (
    workspace_id TEXT NOT NULL,
    runtime_id TEXT NOT NULL,
    PRIMARY KEY (workspace_id, runtime_id),
    FOREIGN KEY (workspace_id, runtime_id)
        REFERENCES workspace_runtime_bindings (workspace_id, runtime_id) ON DELETE RESTRICT
);

-- Retained control records, including revoked records and the exact JSON.
-- No registry FK: a continuation can outlive its original endpoint.
CREATE TABLE worker_control_grants (
    grant_id TEXT NOT NULL,
    workspace_id TEXT NOT NULL REFERENCES workspaces(workspace_id) ON DELETE CASCADE,
    controller_runtime_id TEXT NOT NULL,
    controller_worker_id TEXT NOT NULL,
    subject_runtime_id TEXT NOT NULL,
    subject_worker_id TEXT NOT NULL,
    relation TEXT NOT NULL,
    origin TEXT NOT NULL,
    permissions_json TEXT NOT NULL CHECK (json_typeof(permissions_json::json) = 'array'),
    operation_id TEXT NOT NULL,
    created_at TEXT NOT NULL,
    revoked_at TEXT,
    continuation_key TEXT,
    continuation_side TEXT,
    continuation_connection_json TEXT,
    PRIMARY KEY (workspace_id, grant_id),
    UNIQUE (workspace_id, controller_runtime_id, controller_worker_id, operation_id),
    CHECK (
        (continuation_key IS NULL AND continuation_side IS NULL AND continuation_connection_json IS NULL)
        OR (continuation_key IS NOT NULL AND continuation_side IS NOT NULL
            AND continuation_side IN ('controller', 'recipient')
            AND continuation_connection_json IS NOT NULL
            AND json_typeof(continuation_connection_json::json) IS NOT NULL)
    )
);

-- Preserve the explicit NULL selection. The Plugin plan catalog is not part
-- of this import; a non-NULL plan must fail rather than become no selection.
CREATE TABLE worker_plugin_launches (
    workspace_id TEXT NOT NULL,
    worker_id TEXT NOT NULL,
    runtime_id TEXT NOT NULL,
    plan_id TEXT CHECK (plan_id IS NULL),
    PRIMARY KEY (workspace_id, worker_id),
    FOREIGN KEY (workspace_id, runtime_id, worker_id)
        REFERENCES worker_create_reservations (workspace_id, runtime_id, worker_id) ON DELETE CASCADE
);

-- A tombstone can outlive a registry row and its allocated W-key.
CREATE TABLE worker_registry_projection_removals (
    workspace_id TEXT NOT NULL,
    runtime_id TEXT NOT NULL,
    worker_id TEXT NOT NULL,
    PRIMARY KEY (workspace_id, runtime_id, worker_id)
);
