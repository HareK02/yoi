CREATE TABLE workspace_runtime_bindings (
    workspace_id TEXT NOT NULL REFERENCES workspaces(workspace_id) ON DELETE RESTRICT,
    runtime_id TEXT NOT NULL,
    display_name TEXT NOT NULL,
    base_url TEXT NOT NULL,
    public_key TEXT NOT NULL,
    public_key_fingerprint TEXT NOT NULL,
    binding_id TEXT NOT NULL CHECK (length(binding_id) > 0),
    authentication_mode TEXT NOT NULL CHECK (authentication_mode IN ('legacy_server_issuer', 'workspace_identity')),
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    revoked_at TEXT,
    PRIMARY KEY (workspace_id, runtime_id),
    UNIQUE (workspace_id, public_key_fingerprint)
);

-- Replay identity and its lifetime do not change on binding replacement or removal.
CREATE TABLE worker_mutation_source_proof_jtis (
    workspace_id TEXT NOT NULL,
    runtime_id TEXT NOT NULL,
    jti TEXT NOT NULL,
    expires_at BIGINT NOT NULL,
    consumed_at TEXT NOT NULL,
    PRIMARY KEY (workspace_id, runtime_id, jti)
);

CREATE INDEX worker_mutation_source_proof_jtis_expiry_idx ON worker_mutation_source_proof_jtis (expires_at);
