-- Preserve launch policy authority inputs and receipts, not another copy of
-- Core Worker execution grants. Policy-backed execution still requires a
-- PostgreSQL admission/effect path that validates current policy and lineage.
CREATE TABLE worker_launch_policies (
    workspace_id TEXT NOT NULL REFERENCES workspaces(workspace_id),
    policy_id TEXT NOT NULL,
    authorization_key TEXT NOT NULL CHECK (length(authorization_key) > 0),
    state TEXT NOT NULL CHECK (state IN ('active', 'revoked', 'deleted')),
    policy_json TEXT NOT NULL,
    last_operation_key TEXT NOT NULL,
    PRIMARY KEY (workspace_id, policy_id)
);

CREATE TABLE worker_launch_policy_history (
    workspace_id TEXT NOT NULL,
    policy_id TEXT NOT NULL,
    operation_key TEXT NOT NULL,
    authorization_key TEXT NOT NULL CHECK (length(authorization_key) > 0),
    policy_json TEXT NOT NULL,
    PRIMARY KEY (workspace_id, operation_key),
    FOREIGN KEY (workspace_id, policy_id) REFERENCES worker_launch_policies(workspace_id, policy_id)
);
CREATE INDEX worker_launch_policy_authorization_history
    ON worker_launch_policy_history(workspace_id, policy_id, authorization_key);

CREATE TABLE worker_launch_policy_operations (
    workspace_id TEXT NOT NULL REFERENCES workspaces(workspace_id),
    operation_key TEXT NOT NULL,
    actor_account_id TEXT NOT NULL,
    request_json TEXT NOT NULL,
    receipt_json TEXT NOT NULL,
    PRIMARY KEY (workspace_id, operation_key)
);

-- Logical configuration Workdirs are not provider grants, filesystem scopes,
-- or Worker execution grants. A retained row is not an attachment or a session.
CREATE TABLE workspace_config_grants (
    workspace_id TEXT NOT NULL REFERENCES workspaces(workspace_id) ON DELETE CASCADE,
    grant_id TEXT NOT NULL,
    runtime_id TEXT NOT NULL,
    worker_id TEXT NOT NULL,
    workdir_id TEXT NOT NULL,
    access TEXT NOT NULL CHECK (access IN ('read_only', 'read_write')),
    revoked INTEGER NOT NULL CHECK (revoked IN (0, 1)),
    created_by TEXT NOT NULL,
    created_at TEXT NOT NULL,
    PRIMARY KEY (workspace_id, grant_id),
    UNIQUE (workspace_id, workdir_id),
    UNIQUE (workspace_id, workdir_id, grant_id)
);
CREATE UNIQUE INDEX workspace_config_grants_active_worker
    ON workspace_config_grants(workspace_id, runtime_id, worker_id) WHERE revoked = 0;

-- Keep the projection bound to the exact grant/Workdir pair. Do not require
-- the reverse: removing a projection does not release the old grant identity.
ALTER TABLE workdir_registry ADD CONSTRAINT workdir_registry_workspace_config_grant
    FOREIGN KEY (workspace_id, workdir_id, workspace_config_grant_id)
    REFERENCES workspace_config_grants(workspace_id, workdir_id, grant_id)
    DEFERRABLE INITIALLY DEFERRED;
