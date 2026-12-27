-- The Repository access owner retains the existing metadata, receipts, and sealed objects.
-- Site-local key material is not part of the shared catalog.
CREATE TABLE repository_secret_audit_events (
    workspace_id TEXT NOT NULL,
    event_id TEXT NOT NULL,
    kind TEXT NOT NULL,
    resource_id TEXT NOT NULL,
    operation_id TEXT NOT NULL CHECK (length(operation_id) > 0),
    actor_account_id TEXT NOT NULL,
    created_at TEXT NOT NULL,
    PRIMARY KEY (workspace_id, event_id),
    FOREIGN KEY (workspace_id) REFERENCES workspaces(workspace_id) ON DELETE CASCADE
);

CREATE TABLE repository_secret_operations (
    workspace_id TEXT NOT NULL,
    operation_id TEXT NOT NULL,
    request_fingerprint TEXT NOT NULL,
    resource_kind TEXT NOT NULL CHECK (resource_kind IN ('credential', 'host_trust')),
    resource_id TEXT NOT NULL,
    result_operation_id TEXT NOT NULL CHECK (length(result_operation_id) > 0),
    created_at TEXT NOT NULL,
    PRIMARY KEY (workspace_id, operation_id),
    FOREIGN KEY (workspace_id) REFERENCES workspaces(workspace_id) ON DELETE CASCADE
);

CREATE TABLE repository_ssh_credentials (
    workspace_id TEXT NOT NULL,
    credential_id TEXT NOT NULL,
    name TEXT NOT NULL,
    public_key_algorithm TEXT NOT NULL,
    public_key_fingerprint TEXT NOT NULL,
    current_operation_id TEXT NOT NULL CHECK (length(current_operation_id) > 0),
    status TEXT NOT NULL CHECK (status IN ('active', 'revoked')),
    created_at TEXT NOT NULL,
    rotated_at TEXT,
    PRIMARY KEY (workspace_id, credential_id),
    FOREIGN KEY (workspace_id) REFERENCES workspaces(workspace_id) ON DELETE CASCADE
);

CREATE TABLE repository_ssh_credential_keys (
    workspace_id TEXT NOT NULL,
    credential_id TEXT NOT NULL,
    operation_id TEXT NOT NULL CHECK (length(operation_id) > 0),
    public_key_algorithm TEXT NOT NULL,
    public_key_fingerprint TEXT NOT NULL,
    created_at TEXT NOT NULL,
    PRIMARY KEY (workspace_id, credential_id, operation_id),
    UNIQUE (workspace_id, credential_id, operation_id, public_key_fingerprint),
    FOREIGN KEY (workspace_id, credential_id)
        REFERENCES repository_ssh_credentials(workspace_id, credential_id)
        ON DELETE CASCADE
);

CREATE TABLE repository_ssh_host_trusts (
    workspace_id TEXT NOT NULL,
    host_trust_id TEXT NOT NULL,
    hostname TEXT NOT NULL,
    port INTEGER NOT NULL CHECK (port >= 1 AND port <= 65535),
    key_algorithm TEXT NOT NULL,
    host_key TEXT NOT NULL,
    fingerprint TEXT NOT NULL,
    current_operation_id TEXT NOT NULL CHECK (length(current_operation_id) > 0),
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    PRIMARY KEY (workspace_id, host_trust_id),
    FOREIGN KEY (workspace_id) REFERENCES workspaces(workspace_id) ON DELETE CASCADE
);

CREATE TABLE repository_ssh_host_trust_keys (
    workspace_id TEXT NOT NULL,
    host_trust_id TEXT NOT NULL,
    operation_id TEXT NOT NULL CHECK (length(operation_id) > 0),
    hostname TEXT NOT NULL,
    port INTEGER NOT NULL CHECK (port >= 1 AND port <= 65535),
    key_algorithm TEXT NOT NULL,
    host_key TEXT NOT NULL,
    fingerprint TEXT NOT NULL,
    created_at TEXT NOT NULL,
    PRIMARY KEY (workspace_id, host_trust_id, operation_id),
    FOREIGN KEY (workspace_id, host_trust_id)
        REFERENCES repository_ssh_host_trusts(workspace_id, host_trust_id)
        ON DELETE CASCADE
);

CREATE TABLE server_secret_objects (
    workspace_id TEXT NOT NULL,
    secret_id TEXT NOT NULL,
    operation_id TEXT NOT NULL CHECK (length(operation_id) > 0),
    purpose TEXT NOT NULL CHECK (purpose IN ('private_key', 'passphrase')),
    encryption_algorithm TEXT NOT NULL CHECK (encryption_algorithm = 'aes-256-gcm-v1'),
    nonce BYTEA NOT NULL CHECK (length(nonce) = 12),
    ciphertext BYTEA NOT NULL,
    created_at TEXT NOT NULL,
    PRIMARY KEY (workspace_id, secret_id, operation_id, purpose),
    FOREIGN KEY (workspace_id, secret_id, operation_id)
        REFERENCES repository_ssh_credential_keys(workspace_id, credential_id, operation_id)
        ON DELETE CASCADE
);

CREATE INDEX idx_repository_ssh_credentials_workspace_status
    ON repository_ssh_credentials(workspace_id,status,credential_id);
CREATE INDEX idx_repository_ssh_host_trusts_workspace_host
    ON repository_ssh_host_trusts(workspace_id,hostname,port);

CREATE TABLE repository_secret_legacy_receipts (
    workspace_id TEXT NOT NULL,
    operation_id TEXT NOT NULL,
    request_fingerprint TEXT NOT NULL,
    resource_kind TEXT NOT NULL,
    resource_id TEXT NOT NULL,
    legacy_result_counter BIGINT NOT NULL,
    created_at TEXT NOT NULL,
    mutation_kind TEXT,
    legacy_expected_counter BIGINT,
    expected_operation_id TEXT,
    expected_key_fingerprint TEXT,
    PRIMARY KEY (workspace_id, operation_id),
    FOREIGN KEY (workspace_id, operation_id)
        REFERENCES repository_secret_operations(workspace_id, operation_id) ON DELETE CASCADE
);
