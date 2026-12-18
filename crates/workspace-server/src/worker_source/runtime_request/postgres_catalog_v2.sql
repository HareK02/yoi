-- Workspace bootstrap, applied in the catalog initialization/upgrade transaction.
CREATE TABLE repositories (
    workspace_id TEXT NOT NULL REFERENCES workspaces(workspace_id) ON DELETE CASCADE,
    repository_id TEXT PRIMARY KEY,
    repository_key TEXT NOT NULL CHECK (
        length(repository_key) BETWEEN 1 AND 64
        AND repository_key COLLATE "C" !~ '[^a-z0-9-]'
        AND left(repository_key, 1) <> '-' AND right(repository_key, 1) <> '-'
    ),
    kind TEXT NOT NULL,
    provider TEXT,
    uri TEXT NOT NULL,
    default_ref TEXT,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    source_kind TEXT NOT NULL,
    source_uri TEXT NOT NULL,
    source_fingerprint TEXT NOT NULL,
    observed_status TEXT NOT NULL DEFAULT 'unverified',
    observed_at TEXT,
    UNIQUE (workspace_id, repository_key),
    UNIQUE (workspace_id, repository_id)
);

CREATE TABLE workspace_config_trees (
    workspace_id TEXT PRIMARY KEY REFERENCES workspaces(workspace_id) ON DELETE CASCADE,
    content_digest TEXT NOT NULL,
    schema_version BIGINT NOT NULL,
    entrypoints_json TEXT NOT NULL,
    decodal_version TEXT NOT NULL,
    import_policy_version BIGINT NOT NULL,
    toolchain_fingerprint TEXT NOT NULL,
    projection_digest TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    schema_bundle_json TEXT NOT NULL DEFAULT '{"contributions":[],"source":"{}","fingerprint":""}'
);
CREATE TABLE workspace_config_entries (
    workspace_id TEXT NOT NULL REFERENCES workspace_config_trees(workspace_id) ON DELETE CASCADE,
    path TEXT NOT NULL,
    content_type TEXT NOT NULL,
    content TEXT NOT NULL,
    content_digest TEXT NOT NULL,
    PRIMARY KEY (workspace_id, path)
);
CREATE TABLE workspace_config_tree_history (
    workspace_id TEXT NOT NULL REFERENCES workspaces(workspace_id) ON DELETE CASCADE,
    content_digest TEXT NOT NULL,
    toolchain_fingerprint TEXT NOT NULL,
    projection_digest TEXT NOT NULL,
    manifest_json TEXT NOT NULL,
    created_at TEXT NOT NULL,
    schema_bundle_json TEXT NOT NULL DEFAULT '{"contributions":[],"source":"{}","fingerprint":""}',
    PRIMARY KEY (workspace_id, content_digest, toolchain_fingerprint, projection_digest)
);

CREATE TABLE workspace_create_operations (
    operation_key TEXT PRIMARY KEY,
    request_fingerprint TEXT NOT NULL,
    workspace_id TEXT NOT NULL UNIQUE REFERENCES workspaces(workspace_id) ON DELETE CASCADE,
    created_at TEXT NOT NULL
);
CREATE TABLE workspace_signing_identities (
    workspace_id TEXT PRIMARY KEY REFERENCES workspaces(workspace_id) ON DELETE CASCADE,
    key_id TEXT NOT NULL UNIQUE,
    algorithm TEXT NOT NULL CHECK (algorithm = 'ed25519'),
    public_key TEXT,
    public_key_fingerprint TEXT,
    private_material_ref TEXT NOT NULL UNIQUE,
    state TEXT NOT NULL CHECK (state IN ('pending_provisioning', 'active')),
    created_at TEXT NOT NULL,
    provisioned_at TEXT,
    updated_at TEXT NOT NULL,
    CHECK (
        (state = 'pending_provisioning' AND public_key IS NULL AND public_key_fingerprint IS NULL AND provisioned_at IS NULL)
        OR (state = 'active' AND public_key IS NOT NULL AND public_key_fingerprint IS NOT NULL AND provisioned_at IS NOT NULL)
    )
);
-- The private material store is outside PostgreSQL. Its reservation must
-- commit before file I/O and references a Workspace that does not yet exist.
CREATE TABLE workspace_signing_identity_provisioning_operations (
    operation_key TEXT PRIMARY KEY,
    request_fingerprint TEXT NOT NULL,
    operation_kind TEXT NOT NULL CHECK (operation_kind IN ('workspace_create', 'existing_workspace')),
    workspace_id TEXT NOT NULL UNIQUE,
    key_id TEXT NOT NULL UNIQUE,
    private_material_ref TEXT NOT NULL UNIQUE,
    actor_account_id TEXT NOT NULL,
    state TEXT NOT NULL CHECK (state IN ('pending', 'completed')),
    created_at TEXT NOT NULL,
    completed_at TEXT
);
CREATE TABLE workspace_signing_identity_audit (
    event_id TEXT PRIMARY KEY,
    workspace_id TEXT NOT NULL REFERENCES workspaces(workspace_id) ON DELETE CASCADE,
    key_id TEXT NOT NULL,
    action TEXT NOT NULL CHECK (action IN ('provisioned')),
    public_key_fingerprint TEXT NOT NULL,
    actor_account_id TEXT NOT NULL,
    created_at TEXT NOT NULL
);
CREATE INDEX workspace_signing_identity_audit_workspace_idx
    ON workspace_signing_identity_audit(workspace_id, created_at DESC);

CREATE TABLE subjektiv_memory_settings (
    workspace_id TEXT PRIMARY KEY REFERENCES workspaces(workspace_id) ON DELETE CASCADE,
    language TEXT NOT NULL CHECK (length(trim(language)) > 0),
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL
);
CREATE TABLE workspace_resource_key_counters (
    workspace_id TEXT NOT NULL REFERENCES workspaces(workspace_id) ON DELETE CASCADE,
    resource_kind TEXT NOT NULL CHECK (resource_kind IN ('ticket', 'objective', 'worker')),
    next_sequence BIGINT NOT NULL CHECK (next_sequence > 0),
    PRIMARY KEY (workspace_id, resource_kind)
);
