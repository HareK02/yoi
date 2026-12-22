-- Exact replays compare the original serialized input, not a JSONB projection.
-- Both keys remain Workspace-scoped and separate from ordinary Ticket updates.
CREATE TABLE workspace_tag_operations (
    workspace_id TEXT NOT NULL,
    operation_key TEXT NOT NULL,
    kind TEXT NOT NULL,
    target_id TEXT NOT NULL,
    input_json TEXT NOT NULL,
    source_context_json TEXT NOT NULL,
    before_json TEXT NOT NULL,
    result_json TEXT NOT NULL,
    at TEXT NOT NULL,
    PRIMARY KEY (workspace_id, operation_key)
);

CREATE TABLE typed_ticket_parent_operations (
    workspace_id TEXT NOT NULL,
    operation_key TEXT NOT NULL CHECK (length(operation_key) > 0),
    ticket_id TEXT NOT NULL,
    input_json TEXT NOT NULL,
    before_json TEXT NOT NULL,
    result_json TEXT NOT NULL,
    source_context_json TEXT NOT NULL,
    at TEXT NOT NULL,
    PRIMARY KEY (workspace_id, operation_key)
);
