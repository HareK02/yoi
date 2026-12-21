-- Repository Workdir catalog. Apply after workspaces, repositories, and
-- worker_registry have been installed by the PostgreSQL catalog owner.
-- The retained grant columns and source-kind check preserve the row shape;
-- this schema does not provide external or Workspace-config grant authority.
CREATE TABLE workdir_registry (
    workspace_id TEXT NOT NULL,
    workdir_id TEXT NOT NULL,
    display_name TEXT,
    source_kind TEXT NOT NULL CHECK (source_kind IN ('repository', 'external_grant', 'workspace_config')),
    runtime_id TEXT,
    repository_id TEXT,
    external_grant_id TEXT,
    creation_selector TEXT,
    creation_ref TEXT,
    materialization_status TEXT NOT NULL CHECK (materialization_status IN ('pending', 'present', 'not_found', 'corrupted', 'unknown', 'failed')),
    cleanliness TEXT NOT NULL CHECK (cleanliness IN ('clean', 'dirty', 'unknown')),
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    current_selector TEXT,
    current_ref TEXT,
    creation_tree TEXT,
    current_tree TEXT,
    observed_at_epoch_seconds BIGINT,
    workspace_config_grant_id TEXT,
    PRIMARY KEY (workspace_id, workdir_id),
    CHECK (
        (source_kind = 'repository' AND runtime_id IS NOT NULL AND repository_id IS NOT NULL AND external_grant_id IS NULL AND workspace_config_grant_id IS NULL)
        OR (source_kind = 'external_grant' AND runtime_id IS NULL AND repository_id IS NULL AND external_grant_id IS NOT NULL AND workspace_config_grant_id IS NULL)
        OR (source_kind = 'workspace_config' AND runtime_id IS NULL AND repository_id IS NULL AND external_grant_id IS NULL AND workspace_config_grant_id IS NOT NULL)
    ),
    FOREIGN KEY (workspace_id) REFERENCES workspaces(workspace_id) ON DELETE CASCADE,
    FOREIGN KEY (workspace_id, repository_id)
        REFERENCES repositories(workspace_id, repository_id)
);
CREATE INDEX idx_workdir_registry_workspace_updated
    ON workdir_registry(workspace_id, updated_at DESC);

-- Before enabling either grant-backed source, port its real grant catalog and
-- add its original FK (both are DEFERRABLE INITIALLY DEFERRED, with NO ACTION):
--   (workspace_id, external_grant_id) -> external_workdir_grants(workspace_id, grant_id)
--   (workspace_id, workspace_config_grant_id) -> workspace_config_grants(workspace_id, grant_id)
-- The external grant catalog also has the reverse FK from (workspace_id,
-- workdir_id) to workdir_registry, ON DELETE CASCADE DEFERRABLE INITIALLY DEFERRED.

CREATE TABLE worker_workdir_links (
    workspace_id TEXT NOT NULL,
    runtime_id TEXT NOT NULL,
    worker_id TEXT NOT NULL,
    workdir_id TEXT NOT NULL,
    alias TEXT NOT NULL,
    linked_at TEXT NOT NULL,
    unlinked_at TEXT,
    connection_id TEXT NOT NULL DEFAULT '',
    capabilities TEXT NOT NULL CHECK (capabilities IN (
        'all', 'read_only', 'read_write', 'command_only', 'read_command'
    )),
    PRIMARY KEY (workspace_id, runtime_id, worker_id, workdir_id, alias),
    FOREIGN KEY (workspace_id, runtime_id, worker_id)
        REFERENCES worker_registry(workspace_id, runtime_id, worker_id) ON DELETE CASCADE,
    FOREIGN KEY (workspace_id, workdir_id)
        REFERENCES workdir_registry(workspace_id, workdir_id) ON DELETE CASCADE
);
CREATE UNIQUE INDEX worker_workdir_links_active_workdir_unique
    ON worker_workdir_links(workspace_id, workdir_id)
    WHERE unlinked_at IS NULL;
CREATE UNIQUE INDEX worker_workdir_links_active_alias_unique
    ON worker_workdir_links(workspace_id, runtime_id, worker_id, alias)
    WHERE unlinked_at IS NULL;
CREATE INDEX worker_workdir_links_workdir
    ON worker_workdir_links(workspace_id, workdir_id);

CREATE TABLE worker_workdir_attachment_reservations (
    workspace_id TEXT NOT NULL,
    workdir_id TEXT NOT NULL,
    reservation_id TEXT NOT NULL,
    reserved_at TEXT NOT NULL,
    PRIMARY KEY (workspace_id, workdir_id),
    FOREIGN KEY (workspace_id, workdir_id)
        REFERENCES workdir_registry(workspace_id, workdir_id) ON DELETE CASCADE
);
CREATE UNIQUE INDEX ux_worker_workdir_attachment_reservation_id
    ON worker_workdir_attachment_reservations(workspace_id, reservation_id);

CREATE TABLE managed_worker_workdir_operations (
    workspace_id TEXT NOT NULL,
    operation_id TEXT NOT NULL,
    source_namespace TEXT NOT NULL,
    request_json TEXT NOT NULL,
    runtime_request_json TEXT NOT NULL,
    state_json TEXT NOT NULL,
    PRIMARY KEY (workspace_id, operation_id),
    FOREIGN KEY (workspace_id) REFERENCES workspaces(workspace_id) ON DELETE CASCADE
);

CREATE TABLE workdir_create_operations (
    workspace_id TEXT NOT NULL,
    operation_id TEXT NOT NULL,
    request_fingerprint TEXT NOT NULL,
    repository_id TEXT NOT NULL,
    selector TEXT,
    requested_runtime_id TEXT,
    resolved_runtime_id TEXT NOT NULL,
    config_projection_digest TEXT NOT NULL,
    working_directory_id TEXT NOT NULL,
    state TEXT NOT NULL CHECK (state IN ('pending', 'succeeded', 'failed')),
    failure TEXT,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    source_kind TEXT,
    source_uri TEXT,
    source_fingerprint TEXT,
    credential_id TEXT,
    credential_fingerprint TEXT,
    host_trust_id TEXT,
    host_trust_fingerprint TEXT,
    repository_access_mode TEXT,
    PRIMARY KEY (workspace_id, operation_id),
    UNIQUE (workspace_id, working_directory_id)
);

CREATE TABLE workdir_create_credential_candidates (
    workspace_id TEXT NOT NULL,
    operation_id TEXT NOT NULL,
    ordinal BIGINT NOT NULL CHECK (ordinal >= 0 AND ordinal < 2),
    role TEXT NOT NULL CHECK (role IN ('primary', 'workspace_default_fallback')),
    credential_id TEXT NOT NULL CHECK (length(credential_id) BETWEEN 1 AND 128),
    credential_fingerprint TEXT NOT NULL CHECK (length(credential_fingerprint) > 0),
    PRIMARY KEY (workspace_id, operation_id, ordinal),
    UNIQUE (workspace_id, operation_id, ordinal, credential_id, credential_fingerprint),
    UNIQUE (workspace_id, operation_id, role),
    UNIQUE (workspace_id, operation_id, credential_id),
    FOREIGN KEY (workspace_id, operation_id)
        REFERENCES workdir_create_operations(workspace_id, operation_id) ON DELETE CASCADE
);
CREATE INDEX idx_workdir_create_credential_candidates_fingerprint
    ON workdir_create_credential_candidates(workspace_id, credential_id, credential_fingerprint);

-- workdir_create_credential_retentions is not installed: its original
-- (workspace_id, credential_id, credential_operation_id, credential_fingerprint)
-- FK RESTRICTs deletion of repository_ssh_credential_keys(workspace_id,
-- credential_id, operation_id, public_key_fingerprint). That unique key and
-- its repository_ssh_credentials parent are not ported. The other FK cascades
-- from the matching (workspace_id, operation_id, ordinal, credential_id,
-- credential_fingerprint) candidate. Candidates alone are not key retentions.

CREATE TABLE workdir_removal_operations (
    workspace_id TEXT NOT NULL,
    operation_id TEXT NOT NULL,
    request_fingerprint TEXT NOT NULL,
    workdir_id TEXT NOT NULL,
    runtime_id TEXT NOT NULL,
    repository_id TEXT NOT NULL,
    materialization_fingerprint TEXT NOT NULL,
    source_actor TEXT NOT NULL,
    reason TEXT NOT NULL,
    state TEXT NOT NULL CHECK (state IN ('pending', 'failed', 'completed')),
    attempt_id TEXT,
    retryable BOOLEAN NOT NULL,
    disposition TEXT CHECK (disposition IN ('removed', 'retained', 'attention_required')),
    failure_category TEXT,
    attempt_owner_pid BIGINT CHECK (attempt_owner_pid > 0),
    attempt_owner_start_marker BIGINT CHECK (attempt_owner_start_marker >= 0),
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    completed_at TEXT,
    PRIMARY KEY (workspace_id, operation_id),
    FOREIGN KEY (workspace_id) REFERENCES workspaces(workspace_id) ON DELETE CASCADE
);
CREATE UNIQUE INDEX idx_workdir_removal_operations_one_pending
    ON workdir_removal_operations(workspace_id, workdir_id)
    WHERE state = 'pending';
CREATE INDEX idx_workdir_removal_operations_recovery
    ON workdir_removal_operations(workspace_id, state, retryable, updated_at);
CREATE INDEX idx_workdir_removal_operations_workdir
    ON workdir_removal_operations(workspace_id, workdir_id, created_at DESC);

-- The SQLite BEFORE INSERT/UPDATE fences on registry, links, create and
-- removal require runtime_removal_operations(runtime_id, state), which is not
-- installed in PostgreSQL. They look up the new runtime_id (resolved_runtime_id
-- for create) globally, rejecting 'pending' and 'cleanup_pending' operations
-- with runtime_removal_in_progress. Worker or Workdir removal rows do not
-- represent that Runtime-wide operation, so no substitute fence is installed.
