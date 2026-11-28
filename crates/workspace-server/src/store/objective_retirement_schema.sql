-- Normal Ticket content plus immutable retirement evidence, not Objective CRUD.
CREATE TABLE ticket_objective_origins (
    workspace_id TEXT NOT NULL,
    objective_id TEXT NOT NULL,
    ticket_id TEXT NOT NULL,
    resource_key TEXT NOT NULL,
    state TEXT NOT NULL,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    PRIMARY KEY (workspace_id, objective_id),
    UNIQUE (workspace_id, ticket_id),
    UNIQUE (workspace_id, resource_key),
    FOREIGN KEY (workspace_id) REFERENCES workspaces(workspace_id) ON DELETE RESTRICT,
    FOREIGN KEY (workspace_id, ticket_id) REFERENCES typed_tickets(workspace_id, ticket_id) ON DELETE RESTRICT
);
CREATE TABLE typed_ticket_resources (
    workspace_id TEXT NOT NULL,
    ticket_id TEXT NOT NULL,
    resource_path TEXT NOT NULL,
    body TEXT NOT NULL,
    media_type TEXT,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    PRIMARY KEY (workspace_id, ticket_id, resource_path),
    FOREIGN KEY (workspace_id, ticket_id) REFERENCES typed_tickets(workspace_id, ticket_id) ON DELETE CASCADE
);
CREATE TABLE ticket_objective_link_origins (
    workspace_id TEXT NOT NULL,
    objective_id TEXT NOT NULL,
    ticket_id TEXT NOT NULL,
    kind TEXT NOT NULL,
    created_at TEXT NOT NULL,
    decision TEXT NOT NULL CHECK (decision IN ('parent', 'related_multiple', 'related_existing_parent')),
    previous_parent_ticket_id TEXT,
    previous_parent_operation_key TEXT,
    PRIMARY KEY (workspace_id, objective_id, ticket_id, kind),
    FOREIGN KEY (workspace_id, objective_id) REFERENCES ticket_objective_origins(workspace_id, objective_id) ON DELETE RESTRICT
);
CREATE TRIGGER ticket_objective_origins_no_update BEFORE UPDATE ON ticket_objective_origins
BEGIN SELECT RAISE(ABORT, 'Objective retirement origins are immutable'); END;
CREATE TRIGGER ticket_objective_origins_no_delete BEFORE DELETE ON ticket_objective_origins
BEGIN SELECT RAISE(ABORT, 'Objective retirement origins are immutable'); END;
CREATE TRIGGER ticket_objective_link_origins_no_update BEFORE UPDATE ON ticket_objective_link_origins
BEGIN SELECT RAISE(ABORT, 'Objective retirement link evidence is immutable'); END;
CREATE TRIGGER ticket_objective_link_origins_no_delete BEFORE DELETE ON ticket_objective_link_origins
BEGIN SELECT RAISE(ABORT, 'Objective retirement link evidence is immutable'); END;
