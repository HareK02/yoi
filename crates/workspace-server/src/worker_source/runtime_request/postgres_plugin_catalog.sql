-- Plugin catalog administration schema. Depends on the existing PostgreSQL
-- installation, artifact and reference schema. Receipts and upload metadata
-- stay as text so cutover can preserve the original bytes and fingerprints.
CREATE TABLE plugin_uploads (
    workspace_id TEXT NOT NULL REFERENCES workspaces(workspace_id) ON DELETE CASCADE,
    upload_id TEXT NOT NULL,
    actor TEXT NOT NULL CHECK (octet_length(actor) BETWEEN 1 AND 512),
    expires_at BIGINT NOT NULL,
    artifact_digest TEXT NOT NULL CHECK (artifact_digest COLLATE "C" ~ '^sha256:[0-9a-f]{64}$'),
    artifact_size BIGINT NOT NULL CHECK (artifact_size > 0),
    metadata_json TEXT NOT NULL CHECK (json_typeof(metadata_json::json) = 'object'),
    PRIMARY KEY (workspace_id, upload_id)
);
CREATE INDEX plugin_upload_workspace_expiry ON plugin_uploads (workspace_id, expires_at);

CREATE TABLE plugin_operations (
    workspace_id TEXT NOT NULL REFERENCES workspaces(workspace_id) ON DELETE CASCADE,
    operation_id TEXT NOT NULL,
    actor TEXT NOT NULL CHECK (octet_length(actor) BETWEEN 1 AND 512),
    kind TEXT NOT NULL CHECK (kind IN ('install', 'add_artifact', 'revoke', 'uninstall')),
    operation_key TEXT NOT NULL CHECK (octet_length(operation_key) BETWEEN 1 AND 128),
    fingerprint TEXT NOT NULL CHECK (fingerprint COLLATE "C" ~ '^[0-9a-f]{64}$'),
    result_json TEXT NOT NULL CHECK (json_typeof(result_json::json) = 'object'),
    PRIMARY KEY (workspace_id, operation_id),
    UNIQUE (workspace_id, actor, kind, operation_key)
);

CREATE INDEX plugin_reference_installation ON plugin_references (workspace_id, installation_id);
CREATE INDEX plugin_catalog_list_order ON plugin_installations (workspace_id, installation_id COLLATE "C");
