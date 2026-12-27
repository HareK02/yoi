-- Ticket deletion does not erase a Plugin's retained cells. The data owner
-- fences writes against the live Ticket, Workspace, installation and artifact.
CREATE TABLE plugin_data_cells (
    workspace_id TEXT NOT NULL,
    installation_id TEXT NOT NULL,
    ticket_id TEXT COLLATE "C" NOT NULL,
    collection TEXT COLLATE "C" NOT NULL,
    schema_id TEXT COLLATE "C" NOT NULL,
    schema_version TEXT COLLATE "C" NOT NULL,
    cell_key TEXT COLLATE "C" NOT NULL CHECK (octet_length(cell_key) BETWEEN 1 AND 256),
    last_write TEXT NOT NULL UNIQUE,
    value_json TEXT CHECK (value_json IS NULL OR (octet_length(value_json) <= 65536 AND value_json IS JSON)),
    PRIMARY KEY (workspace_id, installation_id, ticket_id, collection, schema_id, schema_version, cell_key),
    FOREIGN KEY (workspace_id, installation_id)
        REFERENCES plugin_installations (workspace_id, installation_id) ON DELETE CASCADE
);

CREATE TABLE plugin_data_cursors (
    workspace_id TEXT NOT NULL,
    installation_id TEXT NOT NULL,
    cursor_token TEXT NOT NULL CHECK (cursor_token COLLATE "C" ~ '^pdc-[0-9a-f]{64}$'),
    namespace_digest TEXT NOT NULL CHECK (namespace_digest COLLATE "C" ~ '^sha256:[0-9a-f]{64}$'),
    after_key TEXT COLLATE "C" NOT NULL CHECK (octet_length(after_key) BETWEEN 1 AND 256),
    expires_at_ms BIGINT NOT NULL CHECK (expires_at_ms > 0),
    PRIMARY KEY (workspace_id, cursor_token),
    UNIQUE (workspace_id, installation_id, namespace_digest, after_key, expires_at_ms),
    FOREIGN KEY (workspace_id, installation_id)
        REFERENCES plugin_installations (workspace_id, installation_id) ON DELETE CASCADE
);
CREATE INDEX plugin_data_cursor_expiry ON plugin_data_cursors (workspace_id, expires_at_ms);

-- Keep the exact key and proof even when the cell disappears. No stored receipt
-- payload is returned by the Plugin API. The invocation owner will supply its FK
-- and result redaction when installing these sources together (see Rust contract).
CREATE TABLE plugin_data_receipts (
    workspace_id TEXT NOT NULL REFERENCES workspaces (workspace_id) ON DELETE CASCADE,
    invocation_id TEXT NOT NULL,
    operation_key TEXT NOT NULL CHECK (octet_length(operation_key) BETWEEN 1 AND 256),
    namespace_json TEXT NOT NULL CHECK (namespace_json IS JSON),
    fingerprint TEXT NOT NULL CHECK (fingerprint COLLATE "C" ~ '^sha256:[0-9a-f]{64}$'),
    mutation_id TEXT NOT NULL UNIQUE,
    result_digest TEXT NOT NULL CHECK (result_digest COLLATE "C" ~ '^sha256:[0-9a-f]{64}$'),
    result_json TEXT CHECK (result_json IS NULL OR (octet_length(result_json) <= 262144 AND result_json IS JSON)),
    PRIMARY KEY (workspace_id, invocation_id, operation_key)
);

CREATE TABLE plugin_data_purges (
    workspace_id TEXT NOT NULL REFERENCES workspaces (workspace_id) ON DELETE CASCADE,
    actor TEXT NOT NULL,
    operation_key TEXT NOT NULL CHECK (octet_length(operation_key) BETWEEN 1 AND 256),
    installation_id TEXT NOT NULL,
    fingerprint TEXT NOT NULL CHECK (fingerprint COLLATE "C" ~ '^sha256:[0-9a-f]{64}$'),
    result_json TEXT NOT NULL CHECK (result_json IS JSON),
    PRIMARY KEY (workspace_id, actor, operation_key)
);

CREATE INDEX plugin_data_reference_installation
    ON plugin_references (workspace_id, installation_id) WHERE kind = 'data';
