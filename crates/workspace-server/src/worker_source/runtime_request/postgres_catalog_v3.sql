-- Shared Ticket creation facts. Installed only by the catalog owner transaction.
CREATE TABLE typed_tickets (
    workspace_id TEXT NOT NULL REFERENCES workspaces(workspace_id) ON DELETE CASCADE,
    ticket_id TEXT COLLATE "C" NOT NULL,
    slug TEXT NOT NULL,
    title TEXT NOT NULL,
    status TEXT NOT NULL,
    kind TEXT NOT NULL,
    priority TEXT NOT NULL,
    created_by TEXT,
    created_at TEXT,
    updated_at TEXT,
    readiness TEXT,
    workflow_state TEXT NOT NULL CHECK (workflow_state IN ('open', 'closed')),
    workflow_state_explicit BOOLEAN NOT NULL,
    queued_by TEXT,
    queued_at TEXT,
    resolution TEXT,
    PRIMARY KEY (workspace_id, ticket_id)
);
CREATE INDEX typed_tickets_workspace_slug ON typed_tickets(workspace_id, slug);

CREATE TABLE workspace_resource_keys (
    workspace_id TEXT NOT NULL REFERENCES workspaces(workspace_id) ON DELETE CASCADE,
    resource_kind TEXT NOT NULL CHECK (resource_kind IN ('ticket', 'objective', 'worker')),
    resource_id TEXT NOT NULL,
    sequence BIGINT NOT NULL CHECK (sequence > 0),
    resource_key TEXT NOT NULL,
    allocated_at TEXT NOT NULL,
    PRIMARY KEY (workspace_id, resource_kind, resource_id),
    UNIQUE (workspace_id, resource_kind, sequence),
    UNIQUE (workspace_id, resource_key)
);

CREATE TABLE typed_ticket_targets (
    workspace_id TEXT NOT NULL,
    ticket_id TEXT NOT NULL,
    ordinal BIGINT NOT NULL,
    repository_key TEXT NOT NULL,
    ref_selector TEXT,
    access TEXT NOT NULL CHECK (access IN ('read_only', 'read_write')),
    PRIMARY KEY (workspace_id, ticket_id, ordinal),
    UNIQUE (workspace_id, ticket_id, repository_key),
    FOREIGN KEY (workspace_id, ticket_id) REFERENCES typed_tickets ON DELETE CASCADE
);
CREATE TABLE typed_ticket_labels (
    workspace_id TEXT NOT NULL,
    ticket_id TEXT NOT NULL,
    ordinal BIGINT NOT NULL,
    label TEXT NOT NULL,
    PRIMARY KEY (workspace_id, ticket_id, ordinal),
    FOREIGN KEY (workspace_id, ticket_id) REFERENCES typed_tickets ON DELETE CASCADE
);
CREATE TABLE typed_ticket_risk_flags (
    workspace_id TEXT NOT NULL,
    ticket_id TEXT NOT NULL,
    ordinal BIGINT NOT NULL,
    risk_flag TEXT NOT NULL,
    PRIMARY KEY (workspace_id, ticket_id, ordinal),
    FOREIGN KEY (workspace_id, ticket_id) REFERENCES typed_tickets ON DELETE CASCADE
);
CREATE TABLE typed_ticket_events (
    workspace_id TEXT NOT NULL,
    ticket_id TEXT NOT NULL,
    event_index BIGINT NOT NULL,
    event_ref TEXT NOT NULL,
    kind TEXT NOT NULL,
    author TEXT,
    at TEXT,
    status TEXT,
    from_state TEXT,
    to_state TEXT,
    reason TEXT,
    state_field TEXT,
    heading TEXT,
    body TEXT NOT NULL,
    edited_at TEXT,
    edited_by TEXT,
    archived BOOLEAN NOT NULL DEFAULT FALSE,
    PRIMARY KEY (workspace_id, ticket_id, event_index),
    UNIQUE (workspace_id, ticket_id, event_ref),
    FOREIGN KEY (workspace_id, ticket_id) REFERENCES typed_tickets ON DELETE CASCADE
);
CREATE TABLE typed_ticket_event_attributes (
    workspace_id TEXT NOT NULL,
    ticket_id TEXT NOT NULL,
    event_index BIGINT NOT NULL,
    key TEXT NOT NULL,
    value TEXT NOT NULL,
    PRIMARY KEY (workspace_id, ticket_id, event_index, key),
    FOREIGN KEY (workspace_id, ticket_id, event_index) REFERENCES typed_ticket_events ON DELETE CASCADE
);
CREATE TABLE typed_ticket_case_metadata (
    workspace_id TEXT NOT NULL,
    ticket_id TEXT NOT NULL,
    closure_operation_key TEXT,
    PRIMARY KEY (workspace_id, ticket_id),
    FOREIGN KEY (workspace_id, ticket_id) REFERENCES typed_tickets ON DELETE CASCADE
);
CREATE TABLE typed_ticket_case_history (
    workspace_id TEXT NOT NULL,
    ticket_id TEXT NOT NULL,
    ordinal BIGINT NOT NULL,
    operation_key TEXT NOT NULL,
    request_fingerprint TEXT NOT NULL,
    judgment_json TEXT NOT NULL,
    PRIMARY KEY (workspace_id, ticket_id, operation_key),
    UNIQUE (workspace_id, ticket_id, ordinal),
    FOREIGN KEY (workspace_id, ticket_id) REFERENCES typed_tickets ON DELETE CASCADE
);
CREATE FUNCTION reject_ticket_case_history_mutation() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    RAISE EXCEPTION 'Ticket case history is immutable';
END;
$$;
CREATE TRIGGER typed_ticket_case_history_immutable BEFORE UPDATE OR DELETE ON typed_ticket_case_history
FOR EACH ROW EXECUTE FUNCTION reject_ticket_case_history_mutation();

-- No Ticket FK: the source fact must survive deletion. CACHE 1 is part of the
-- cursor guarantee together with the transactional, Workspace-local writer lock.
CREATE TABLE typed_ticket_service_outbox (
    sequence BIGINT GENERATED ALWAYS AS IDENTITY (CACHE 1) PRIMARY KEY,
    event_id TEXT NOT NULL UNIQUE CHECK (length(event_id) = 32 AND event_id COLLATE "C" !~ '[^0-9a-f]'),
    workspace_id TEXT NOT NULL CHECK (octet_length(workspace_id) BETWEEN 1 AND 256),
    ticket_id TEXT NOT NULL CHECK (octet_length(ticket_id) BETWEEN 1 AND 256),
    event_type TEXT NOT NULL CHECK (event_type IN ('changed', 'deleted')),
    occurred_at TEXT NOT NULL CHECK (octet_length(occurred_at) BETWEEN 1 AND 64),
    domain_event_ref TEXT NOT NULL CHECK (octet_length(domain_event_ref) BETWEEN 1 AND 512),
    content_digest TEXT NOT NULL CHECK (length(content_digest) = 64 AND content_digest COLLATE "C" !~ '[^0-9a-f]'),
    correlation_id TEXT NOT NULL CHECK (octet_length(correlation_id) BETWEEN 1 AND 512),
    causation_id TEXT NOT NULL CHECK (octet_length(causation_id) BETWEEN 1 AND 512)
);
CREATE INDEX typed_ticket_service_outbox_workspace_sequence ON typed_ticket_service_outbox(workspace_id, sequence);

-- Ticket-owned sources used by detail. Keep the forward relation only;
-- inverses, blockers and notices are projections, not persisted facts.
CREATE TABLE typed_ticket_relations (
    workspace_id TEXT NOT NULL,
    ticket_id TEXT COLLATE "C" NOT NULL,
    kind TEXT NOT NULL CHECK (kind IN ('depends_on', 'blocks', 'related', 'supersedes', 'duplicate_of')),
    target TEXT COLLATE "C" NOT NULL,
    note TEXT,
    author TEXT NOT NULL,
    at TEXT NOT NULL,
    PRIMARY KEY (workspace_id, ticket_id, kind, target),
    FOREIGN KEY (workspace_id, ticket_id) REFERENCES typed_tickets ON DELETE CASCADE
);
CREATE INDEX typed_ticket_relations_workspace_target_kind ON typed_ticket_relations(workspace_id, target, kind, ticket_id);

CREATE TABLE typed_ticket_parent_links (
    workspace_id TEXT NOT NULL,
    ticket_id TEXT COLLATE "C" NOT NULL,
    parent_ticket_id TEXT COLLATE "C",
    last_operation_key TEXT NOT NULL CHECK (length(last_operation_key) > 0),
    PRIMARY KEY (workspace_id, ticket_id),
    FOREIGN KEY (workspace_id, ticket_id) REFERENCES typed_tickets ON DELETE CASCADE,
    FOREIGN KEY (workspace_id, parent_ticket_id) REFERENCES typed_tickets (workspace_id, ticket_id),
    CHECK (parent_ticket_id IS NULL OR parent_ticket_id <> ticket_id)
);
CREATE INDEX typed_ticket_parent_links_children ON typed_ticket_parent_links(workspace_id, parent_ticket_id, ticket_id);

CREATE TABLE workspace_tags (
    workspace_id TEXT NOT NULL REFERENCES workspaces ON DELETE CASCADE,
    tag_id TEXT COLLATE "C" NOT NULL,
    name TEXT NOT NULL,
    normalized_name TEXT COLLATE "C" NOT NULL,
    last_operation_key TEXT NOT NULL,
    deleted BOOLEAN NOT NULL,
    PRIMARY KEY (workspace_id, tag_id)
);
CREATE UNIQUE INDEX workspace_tags_active_name ON workspace_tags(workspace_id, normalized_name) WHERE NOT deleted;

CREATE TABLE typed_ticket_tags (
    workspace_id TEXT NOT NULL,
    ticket_id TEXT COLLATE "C" NOT NULL,
    tag_id TEXT COLLATE "C" NOT NULL,
    PRIMARY KEY (workspace_id, ticket_id, tag_id),
    FOREIGN KEY (workspace_id, ticket_id) REFERENCES typed_tickets ON DELETE CASCADE,
    FOREIGN KEY (workspace_id, tag_id) REFERENCES workspace_tags ON DELETE RESTRICT
);
CREATE INDEX typed_ticket_tags_workspace_tag ON typed_ticket_tags(workspace_id, tag_id, ticket_id);

CREATE TABLE typed_ticket_event_references (
    workspace_id TEXT NOT NULL,
    ticket_id TEXT COLLATE "C" NOT NULL,
    event_index BIGINT NOT NULL,
    ordinal BIGINT NOT NULL,
    kind TEXT NOT NULL,
    target TEXT NOT NULL,
    PRIMARY KEY (workspace_id, ticket_id, event_index, ordinal),
    FOREIGN KEY (workspace_id, ticket_id, event_index) REFERENCES typed_ticket_events ON DELETE CASCADE
);

-- These are the bytes owned by the shared Ticket store, not Workdir files.
CREATE TABLE typed_ticket_artifacts (
    workspace_id TEXT NOT NULL,
    ticket_id TEXT COLLATE "C" NOT NULL,
    relative_path TEXT COLLATE "C" NOT NULL,
    content BYTEA NOT NULL,
    PRIMARY KEY (workspace_id, ticket_id, relative_path),
    FOREIGN KEY (workspace_id, ticket_id) REFERENCES typed_tickets ON DELETE CASCADE
);

-- Retained participation (and its immutable operation receipt) does not
-- depend on a Worker registry row or a live Runtime.
CREATE TABLE typed_ticket_related_workers (
    workspace_id TEXT NOT NULL,
    record_id TEXT COLLATE "C" NOT NULL,
    ticket_id TEXT COLLATE "C" NOT NULL,
    runtime_id TEXT NOT NULL,
    worker_id TEXT NOT NULL,
    actor TEXT NOT NULL,
    at TEXT NOT NULL,
    provenance_json TEXT NOT NULL CHECK (jsonb_typeof(provenance_json::jsonb) = 'object'),
    operation_key TEXT,
    input_json TEXT,
    source_context_json TEXT,
    PRIMARY KEY (workspace_id, record_id),
    UNIQUE (workspace_id, operation_key),
    FOREIGN KEY (workspace_id, ticket_id) REFERENCES typed_tickets,
    CHECK ((operation_key IS NULL AND input_json IS NULL AND source_context_json IS NULL
        AND provenance_json::jsonb = '{"kind":"historical"}'::jsonb)
      OR (operation_key IS NOT NULL AND input_json IS NOT NULL AND source_context_json IS NOT NULL
        AND jsonb_typeof(input_json::jsonb) IS NOT NULL AND jsonb_typeof(source_context_json::jsonb) IS NOT NULL
        AND COALESCE(provenance_json::jsonb->>'kind' = 'added'
            AND provenance_json::jsonb->>'operation_key' = operation_key, FALSE)))
);
CREATE INDEX typed_ticket_related_workers_page ON typed_ticket_related_workers(workspace_id,ticket_id,record_id);
CREATE FUNCTION reject_related_worker_mutation() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    RAISE EXCEPTION 'Ticket related Worker evidence is immutable';
END;
$$;
CREATE TRIGGER typed_ticket_related_workers_immutable BEFORE UPDATE OR DELETE ON typed_ticket_related_workers
FOR EACH ROW EXECUTE FUNCTION reject_related_worker_mutation();

-- Canonical MR rows consumed by Ticket detail. Read only in this slice; no
-- review grant, publication command, or replacement evidence store is created.
CREATE TABLE merge_requests (
    workspace_id TEXT NOT NULL,
    merge_request_id TEXT COLLATE "C" NOT NULL,
    repository_id TEXT NOT NULL,
    selector_from TEXT,
    selector_to TEXT NOT NULL,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    lifecycle TEXT NOT NULL DEFAULT '{"kind":"implementation"}',
    PRIMARY KEY (workspace_id, merge_request_id),
    FOREIGN KEY (workspace_id, repository_id) REFERENCES repositories (workspace_id, repository_id)
);
CREATE TABLE merge_request_ticket_relations (
    workspace_id TEXT NOT NULL,
    merge_request_id TEXT COLLATE "C" NOT NULL,
    ticket_id TEXT COLLATE "C" NOT NULL,
    relation_kind TEXT NOT NULL CHECK (relation_kind = 'implements'),
    created_at TEXT NOT NULL,
    PRIMARY KEY (workspace_id, merge_request_id, ticket_id),
    FOREIGN KEY (workspace_id, merge_request_id) REFERENCES merge_requests ON DELETE CASCADE,
    FOREIGN KEY (workspace_id, ticket_id) REFERENCES typed_tickets ON DELETE CASCADE
);
CREATE INDEX merge_request_ticket_relations_ticket ON merge_request_ticket_relations(workspace_id,ticket_id,merge_request_id);
CREATE TABLE merge_request_thread_events (
    workspace_id TEXT NOT NULL,
    merge_request_id TEXT COLLATE "C" NOT NULL,
    event_id TEXT NOT NULL,
    sequence BIGINT NOT NULL CHECK (sequence > 0),
    kind TEXT NOT NULL CHECK (kind IN ('review_requested','review','review_revoked','review_cancelled','comment','merge','worker_assigned')),
    payload_json TEXT NOT NULL,
    operation_id TEXT,
    created_at TEXT NOT NULL,
    PRIMARY KEY (workspace_id, merge_request_id, event_id),
    UNIQUE (workspace_id, merge_request_id, sequence),
    FOREIGN KEY (workspace_id, merge_request_id) REFERENCES merge_requests ON DELETE CASCADE
);
CREATE UNIQUE INDEX merge_request_merge_operations ON merge_request_thread_events(workspace_id,operation_id) WHERE operation_id IS NOT NULL;

-- Imported legacy evidence remains separate from current Ticket state.
CREATE TABLE typed_ticket_legacy_workflow_snapshot (
    workspace_id TEXT NOT NULL,
    ticket_id TEXT NOT NULL,
    snapshot_json TEXT NOT NULL,
    PRIMARY KEY (workspace_id,ticket_id),
    FOREIGN KEY (workspace_id,ticket_id) REFERENCES typed_tickets ON DELETE CASCADE
);
CREATE TABLE ticket_objective_origins (
    workspace_id TEXT NOT NULL REFERENCES workspaces ON DELETE RESTRICT,
    objective_id TEXT NOT NULL,
    ticket_id TEXT NOT NULL,
    resource_key TEXT NOT NULL,
    state TEXT NOT NULL,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    PRIMARY KEY (workspace_id,objective_id),
    UNIQUE (workspace_id,ticket_id),
    UNIQUE (workspace_id,resource_key),
    FOREIGN KEY (workspace_id,ticket_id) REFERENCES typed_tickets ON DELETE RESTRICT
);
