-- One retained receipt per Workspace operation, even across Ticket retargeting.
CREATE TABLE ticket_implementation_results (
    workspace_id TEXT NOT NULL,
    ticket_id TEXT COLLATE "C" NOT NULL,
    operation_key TEXT NOT NULL,
    result_id TEXT NOT NULL,
    runtime_id TEXT NOT NULL,
    worker_id TEXT NOT NULL,
    request_json TEXT NOT NULL CHECK (json_typeof(request_json::json) = 'object'),
    created_at TEXT NOT NULL,
    PRIMARY KEY (workspace_id, operation_key),
    UNIQUE (workspace_id, result_id),
    FOREIGN KEY (workspace_id, ticket_id) REFERENCES typed_tickets (workspace_id, ticket_id)
);

CREATE FUNCTION reject_implementation_result_mutation() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    RAISE EXCEPTION 'Implementation results are immutable' USING ERRCODE = '23514';
END;
$$;
CREATE TRIGGER implementation_result_immutable BEFORE UPDATE OR DELETE ON ticket_implementation_results
    FOR EACH ROW EXECUTE FUNCTION reject_implementation_result_mutation();
CREATE TRIGGER implementation_result_no_truncate BEFORE TRUNCATE ON ticket_implementation_results
    FOR EACH STATEMENT EXECUTE FUNCTION reject_implementation_result_mutation();

-- A result records a durable fact, not a request to deliver to a participant.
CREATE FUNCTION capture_implementation_result() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE
    source_key TEXT := 'implementation-result:' || NEW.result_id;
    source_sequence BIGINT;
BEGIN
    INSERT INTO yoi_catalog.notification_sources
        (workspace_id,ticket_id,input_event_id,role,mr_owner_operation_id,kind,actor,facts_json)
    VALUES (NEW.workspace_id,NEW.ticket_id,source_key,'implementation_result','','implementation_result',
        'worker:' || NEW.runtime_id || '/' || NEW.worker_id,
        json_build_object('result_id',NEW.result_id,
            'merge_request_id',NEW.request_json::json #> '{merge_request,merge_request_id}')::text)
    RETURNING sequence INTO source_sequence;
    INSERT INTO yoi_catalog.notification_decisions
        (source_sequence,workspace_id,delivery_id,disposition,reason,purpose)
    VALUES (source_sequence,NEW.workspace_id,source_key,'suppress','no_recipient','result');
    RETURN NULL;
END;
$$;
CREATE TRIGGER notification_implementation_result AFTER INSERT ON ticket_implementation_results
    FOR EACH ROW EXECUTE FUNCTION capture_implementation_result();
