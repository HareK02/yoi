-- Read-side storage for legacy Plugin inputs to Subject authority. Run after
-- catalog v7 (worker_plugin_launches). Retain the old stored fields; JSON is
-- text, including the exact plan snapshot. No synthetic grant or manifest data.
CREATE TABLE plugin_installations (
    workspace_id TEXT NOT NULL REFERENCES workspaces(workspace_id) ON DELETE CASCADE,
    installation_id TEXT NOT NULL,
    alias TEXT NOT NULL CHECK (length(alias) BETWEEN 1 AND 128),
    package_id TEXT NOT NULL,
    last_operation TEXT NOT NULL,
    uninstalled BOOLEAN NOT NULL DEFAULT FALSE,
    PRIMARY KEY (workspace_id, installation_id)
);
CREATE UNIQUE INDEX plugin_live_alias
    ON plugin_installations (workspace_id, alias) WHERE NOT uninstalled;

CREATE TABLE plugin_artifacts (
    workspace_id TEXT NOT NULL,
    installation_id TEXT NOT NULL,
    artifact_digest TEXT NOT NULL CHECK (artifact_digest COLLATE "C" ~ '^sha256:[0-9a-f]{64}$'),
    package_digest TEXT NOT NULL CHECK (package_digest COLLATE "C" ~ '^sha256:[0-9a-f]{64}$'),
    version TEXT NOT NULL,
    artifact_size BIGINT NOT NULL CHECK (artifact_size > 0),
    metadata_json TEXT NOT NULL CHECK (json_typeof(metadata_json::json) IS NOT NULL),
    revoked BOOLEAN NOT NULL DEFAULT FALSE,
    revocation_reason TEXT,
    CHECK (revoked = (revocation_reason IS NOT NULL)),
    PRIMARY KEY (workspace_id, installation_id, artifact_digest),
    UNIQUE (workspace_id, installation_id, version),
    FOREIGN KEY (workspace_id, installation_id)
        REFERENCES plugin_installations (workspace_id, installation_id) ON DELETE CASCADE
);

CREATE TABLE plugin_references (
    workspace_id TEXT NOT NULL,
    kind TEXT NOT NULL CHECK (kind IN ('config', 'pending', 'active', 'restorable', 'data')),
    owner TEXT NOT NULL CHECK (length(owner) BETWEEN 1 AND 512),
    installation_id TEXT NOT NULL,
    artifact_digest TEXT NOT NULL,
    PRIMARY KEY (workspace_id, kind, owner, installation_id, artifact_digest),
    FOREIGN KEY (workspace_id, installation_id, artifact_digest)
        REFERENCES plugin_artifacts (workspace_id, installation_id, artifact_digest) ON DELETE RESTRICT
);

CREATE TABLE plugin_execution_plans (
    workspace_id TEXT NOT NULL REFERENCES workspaces(workspace_id) ON DELETE CASCADE,
    plan_id TEXT NOT NULL,
    actor TEXT NOT NULL CHECK (length(actor) BETWEEN 1 AND 512),
    operation_key TEXT NOT NULL CHECK (length(operation_key) BETWEEN 1 AND 128),
    fingerprint TEXT NOT NULL CHECK (fingerprint COLLATE "C" ~ '^sha256:[0-9a-f]{64}$'),
    plan_json TEXT NOT NULL CHECK (json_typeof(plan_json::json) IS NOT NULL),
    pin_state TEXT NOT NULL CHECK (pin_state IN ('pending', 'active', 'restorable', 'released')),
    PRIMARY KEY (workspace_id, plan_id),
    UNIQUE (workspace_id, actor, operation_key)
);

-- Replace the v7 NULL-only stopgap with the legacy plan relationship. NULL
-- still means an explicitly empty selection, not a missing selection row.
ALTER TABLE worker_plugin_launches
    DROP CONSTRAINT worker_plugin_launches_plan_id_check,
    ADD CONSTRAINT worker_plugin_launches_plan_fk
        FOREIGN KEY (workspace_id, plan_id) REFERENCES plugin_execution_plans (workspace_id, plan_id);
