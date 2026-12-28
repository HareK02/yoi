-- Imported operational history. No Runtime binding or Worker registry row
-- is created or required for a former Runtime or Worker to appear here.
CREATE TABLE yoi_catalog.worker_orphan_diagnostics (
    diagnostic_id TEXT PRIMARY KEY,
    workspace_id TEXT NOT NULL REFERENCES yoi_catalog.workspaces(workspace_id) ON DELETE CASCADE,
    runtime_id TEXT NOT NULL,
    worker_id TEXT NOT NULL,
    category TEXT NOT NULL,
    detail TEXT NOT NULL,
    observed_at TEXT NOT NULL
);

CREATE TABLE yoi_catalog.worker_registry_projection_diagnostics (
    diagnostic_id BIGINT PRIMARY KEY,
    workspace_id TEXT NOT NULL,
    runtime_id TEXT NOT NULL,
    worker_id TEXT NOT NULL,
    reason TEXT NOT NULL,
    observed_at TEXT NOT NULL
);

-- Not a live PG allocator. An absent row, zero, and a previously allocated
-- watermark with no surviving diagnostics are distinct source observations.
CREATE TABLE yoi_catalog.legacy_projection_diagnostic_allocator (
    singleton BOOLEAN PRIMARY KEY CHECK (singleton),
    sqlite_high_watermark BIGINT NOT NULL CHECK (sqlite_high_watermark >= 0)
);

CREATE TABLE yoi_catalog.workspace_runtime_binding_verification_archive (
    workspace_id TEXT NOT NULL REFERENCES yoi_catalog.workspaces(workspace_id) ON DELETE CASCADE,
    runtime_id TEXT NOT NULL,
    binding_id TEXT NOT NULL,
    state TEXT NOT NULL,
    workspace_key_id TEXT,
    workspace_public_key_fingerprint TEXT,
    workspace_trust_id TEXT,
    updated_at TEXT NOT NULL,
    PRIMARY KEY (workspace_id, runtime_id, binding_id)
);

CREATE TABLE yoi_catalog.workspace_runtime_verification_archive (
    workspace_id TEXT NOT NULL REFERENCES yoi_catalog.workspaces(workspace_id) ON DELETE CASCADE,
    runtime_id TEXT NOT NULL,
    binding_id TEXT NOT NULL,
    workspace_key_id TEXT NOT NULL,
    workspace_public_key_fingerprint TEXT NOT NULL,
    workspace_trust_id TEXT NOT NULL,
    runtime_public_key_fingerprint TEXT NOT NULL,
    challenge_id TEXT NOT NULL,
    state TEXT NOT NULL,
    last_outcome TEXT NOT NULL,
    verified_at TEXT,
    checked_at TEXT NOT NULL,
    PRIMARY KEY (workspace_id, runtime_id)
);
