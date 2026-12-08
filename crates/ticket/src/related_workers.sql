CREATE TABLE typed_ticket_related_workers (
    workspace_id TEXT NOT NULL,
    record_id TEXT NOT NULL,
    ticket_id TEXT NOT NULL,
    runtime_id TEXT NOT NULL,
    worker_id TEXT NOT NULL,
    actor TEXT NOT NULL,
    at TEXT NOT NULL,
    provenance_json TEXT NOT NULL CHECK(json_valid(provenance_json) AND json_type(provenance_json)='object'),
    operation_key TEXT,
    input_json TEXT,
    source_context_json TEXT,
    PRIMARY KEY(workspace_id, record_id),
    UNIQUE(workspace_id, operation_key),
    FOREIGN KEY(workspace_id, ticket_id) REFERENCES typed_tickets(workspace_id, ticket_id),
    CHECK((operation_key IS NULL AND input_json IS NULL AND source_context_json IS NULL
        AND COALESCE(json_extract(provenance_json,'$.kind')='legacy_assignment'
          AND json_type(provenance_json,'$.assignment_id')='text'
          AND json_type(provenance_json,'$.role')='text',0))
      OR (operation_key IS NOT NULL AND input_json IS NOT NULL AND source_context_json IS NOT NULL
        AND json_valid(input_json) AND json_valid(source_context_json)
        AND COALESCE(json_extract(provenance_json,'$.kind')='added'
          AND json_extract(provenance_json,'$.operation_key')=operation_key,0)))
);
CREATE INDEX typed_ticket_related_workers_page ON typed_ticket_related_workers(workspace_id,ticket_id,record_id);
CREATE TRIGGER typed_ticket_related_workers_no_replace BEFORE INSERT ON typed_ticket_related_workers
WHEN EXISTS(SELECT 1 FROM typed_ticket_related_workers r WHERE r.workspace_id=NEW.workspace_id
    AND (r.record_id=NEW.record_id OR (NEW.operation_key IS NOT NULL AND r.operation_key=NEW.operation_key)))
BEGIN SELECT RAISE(ABORT,'Ticket related Worker evidence cannot be replaced'); END;
CREATE TRIGGER typed_ticket_related_workers_no_update BEFORE UPDATE ON typed_ticket_related_workers
BEGIN SELECT RAISE(ABORT,'Ticket related Worker evidence is immutable'); END;
CREATE TRIGGER typed_ticket_related_workers_no_delete BEFORE DELETE ON typed_ticket_related_workers
BEGIN SELECT RAISE(ABORT,'Ticket related Worker evidence is immutable'); END;
CREATE TRIGGER typed_ticket_related_workers_capture_assignment AFTER INSERT ON ticket_worker_assignments
WHEN NEW.principal_kind='worker'
BEGIN
    INSERT INTO typed_ticket_related_workers(workspace_id,record_id,ticket_id,runtime_id,worker_id,actor,at,provenance_json)
    VALUES(NEW.workspace_id,'legacy-assignment:' || NEW.assignment_id,NEW.ticket_id,NEW.runtime_id,NEW.worker_id,NEW.assigned_by,NEW.assigned_at,
        json_object('kind','legacy_assignment','assignment_id',NEW.assignment_id,'role',NEW.role));
END;
