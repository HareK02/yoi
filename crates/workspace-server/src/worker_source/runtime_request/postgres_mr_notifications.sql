-- Paired with postgres_mr_schema.sql in the same catalog update transaction.
-- This captures retained facts, not Worker delivery or publication authority.
CREATE FUNCTION capture_merge_request_notification() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE
    source_id text;
    source_kind text;
    source_actor text;
    principal jsonb;
BEGIN
    IF TG_TABLE_NAME = 'merge_request_thread_events' THEN
        source_id := 'mr-event:' || NEW.merge_request_id || ':' || NEW.event_id;
        source_kind := 'mr_' || NEW.kind;
        principal := NEW.payload_json::jsonb -> (CASE NEW.kind
            WHEN 'review_requested' THEN 'requested_by'
            WHEN 'review' THEN 'reviewer'
            WHEN 'review_revoked' THEN 'revoked_by'
            WHEN 'merge' THEN 'merged_by'
            WHEN 'comment' THEN 'author'
            WHEN 'worker_assigned' THEN 'assigned_by'
        END);
        source_actor := 'worker:' || (principal ->> 'runtime_id') || '/' || (principal ->> 'worker_id');
    ELSE
        source_id := 'mr-source:' || NEW.merge_request_id || ':' || NEW.sequence;
        source_kind := 'mr_source_changed';
    END IF;

    INSERT INTO notification_sources(workspace_id, ticket_id, input_event_id, role,
                                     mr_owner_operation_id, kind, actor, facts_json)
    SELECT NEW.workspace_id, rel.ticket_id, source_id, 'mr_worker',
           CASE WHEN owner.payload_json::jsonb #>> '{worker,worker_id}' IS NOT NULL
                THEN owner.operation_id ELSE '' END,
           source_kind, source_actor,
           jsonb_build_object('principal_kind', 'worker',
                'runtime_id', owner.payload_json::jsonb #>> '{worker,runtime_id}',
                'worker_id', owner.payload_json::jsonb #>> '{worker,worker_id}',
                'merge_request_id', NEW.merge_request_id)::text
    FROM merge_request_ticket_relations rel
    LEFT JOIN LATERAL (
        SELECT e.operation_id, e.payload_json FROM merge_request_thread_events e
        WHERE e.workspace_id = NEW.workspace_id AND e.merge_request_id = NEW.merge_request_id
          AND e.kind = 'worker_assigned'
        ORDER BY e.sequence DESC LIMIT 1
    ) owner ON true
    WHERE rel.workspace_id = NEW.workspace_id AND rel.merge_request_id = NEW.merge_request_id
    ON CONFLICT (workspace_id, ticket_id, input_event_id, role, mr_owner_operation_id) DO NOTHING;
    RETURN NULL;
END;
$$;

CREATE TRIGGER notification_mr_event AFTER INSERT ON merge_request_thread_events
FOR EACH ROW EXECUTE FUNCTION capture_merge_request_notification();

CREATE TRIGGER notification_mr_source AFTER INSERT ON merge_request_source_observations
FOR EACH ROW WHEN (NEW.previous_subject_ref IS NOT NULL)
EXECUTE FUNCTION capture_merge_request_notification();
