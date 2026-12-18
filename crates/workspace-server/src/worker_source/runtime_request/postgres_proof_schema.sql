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
    CONSTRAINT workspace_runtime_bindings_fingerprint_unique UNIQUE (workspace_id, public_key_fingerprint)
);

CREATE TABLE workspace_runtime_binding_audit (
    workspace_id TEXT NOT NULL,
    runtime_id TEXT NOT NULL,
    actor_account_id TEXT NOT NULL REFERENCES accounts(account_id) ON DELETE RESTRICT,
    action TEXT NOT NULL CHECK (action IN ('created', 'replaced', 'reactivated', 'revoked')),
    old_fingerprint TEXT,
    new_fingerprint TEXT,
    binding_id TEXT NOT NULL CHECK (length(binding_id) > 0),
    at TEXT NOT NULL,
    PRIMARY KEY (workspace_id, runtime_id, binding_id),
    FOREIGN KEY (workspace_id, runtime_id)
        REFERENCES workspace_runtime_bindings (workspace_id, runtime_id) ON DELETE RESTRICT
);
CREATE INDEX idx_workspace_runtime_binding_audit_recent
    ON workspace_runtime_binding_audit (workspace_id, runtime_id, at DESC, binding_id DESC);

-- There is no cascading binding FK here. Key changes and revocation do not
-- touch consumed JTIs. A future physical removal must likewise leave the
-- existing replay rows to strict expiry cleanup, unlike SQLite removal.
-- Physical removal and its cross-catalog guards are not implemented here.
CREATE TABLE worker_mutation_source_proof_jtis (
    workspace_id TEXT NOT NULL,
    runtime_id TEXT NOT NULL,
    jti TEXT NOT NULL,
    expires_at BIGINT NOT NULL,
    consumed_at TEXT NOT NULL,
    PRIMARY KEY (workspace_id, runtime_id, jti)
);

CREATE INDEX worker_mutation_source_proof_jtis_expiry_idx ON worker_mutation_source_proof_jtis (expires_at);
