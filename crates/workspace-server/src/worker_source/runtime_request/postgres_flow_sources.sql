CREATE TABLE yoi_catalog.flow_sources (
    workspace_id TEXT NOT NULL REFERENCES yoi_catalog.workspaces(workspace_id) ON DELETE CASCADE,
    flow_id TEXT NOT NULL,
    name TEXT NOT NULL,
    path TEXT NOT NULL,
    content_digest TEXT NOT NULL,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    PRIMARY KEY (workspace_id, flow_id),
    UNIQUE (workspace_id, name)
);

CREATE TABLE yoi_catalog.flow_source_contents (
    workspace_id TEXT NOT NULL,
    flow_id TEXT NOT NULL,
    content_digest TEXT NOT NULL,
    content BYTEA NOT NULL,
    definition_json TEXT NOT NULL,
    created_at TEXT NOT NULL,
    PRIMARY KEY (workspace_id, flow_id, content_digest),
    FOREIGN KEY (workspace_id, flow_id)
        REFERENCES yoi_catalog.flow_sources(workspace_id, flow_id) ON DELETE CASCADE
);

-- The source and its initial content are inserted in one transaction.
ALTER TABLE yoi_catalog.flow_sources ADD CONSTRAINT flow_source_current_content
    FOREIGN KEY (workspace_id, flow_id, content_digest)
    REFERENCES yoi_catalog.flow_source_contents(workspace_id, flow_id, content_digest)
    DEFERRABLE INITIALLY DEFERRED;
