-- Paired with postgres_mr_schema.sql in the same catalog update transaction.
-- This captures retained facts, not Worker delivery or publication authority.
-- Thread writers pass the actor from the typed event: even a JSON field lookup
-- can fail on an escaped NUL elsewhere in the preserved payload. The owner
-- lookup below reads only worker-assignment payloads, which have no free text.
CREATE FUNCTION emit_merge_request_notification(
    p_workspace_id text, p_merge_request_id text, p_source_id text,
    p_source_kind text, p_source_actor text
) RETURNS void LANGUAGE sql AS $$
    INSERT INTO notification_sources(workspace_id, ticket_id, input_event_id, role,
                                     mr_owner_operation_id, kind, actor, facts_json)
    SELECT p_workspace_id, rel.ticket_id, p_source_id, 'mr_worker',
           CASE WHEN owner.payload_json::jsonb #>> '{worker,worker_id}' IS NOT NULL
                THEN owner.operation_id ELSE '' END,
           p_source_kind, p_source_actor,
           jsonb_build_object('principal_kind', 'worker',
                'runtime_id', owner.payload_json::jsonb #>> '{worker,runtime_id}',
                'worker_id', owner.payload_json::jsonb #>> '{worker,worker_id}',
                'merge_request_id', p_merge_request_id)::text
    FROM merge_request_ticket_relations rel
    LEFT JOIN LATERAL (
        SELECT e.operation_id, e.payload_json FROM merge_request_thread_events e
        WHERE e.workspace_id = p_workspace_id AND e.merge_request_id = p_merge_request_id
          AND e.kind = 'worker_assigned'
        ORDER BY e.sequence DESC LIMIT 1
    ) owner ON true
    WHERE rel.workspace_id = p_workspace_id AND rel.merge_request_id = p_merge_request_id
    ON CONFLICT (workspace_id, ticket_id, input_event_id, role, mr_owner_operation_id) DO NOTHING;
$$;

CREATE FUNCTION capture_merge_request_notification() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    PERFORM emit_merge_request_notification(
        NEW.workspace_id, NEW.merge_request_id,
        'mr-source:' || NEW.merge_request_id || ':' || NEW.sequence,
        'mr_source_changed', NULL
    );
    RETURN NULL;
END;
$$;

CREATE TRIGGER notification_mr_source AFTER INSERT ON merge_request_source_observations
FOR EACH ROW WHEN (NEW.previous_subject_ref IS NOT NULL)
EXECUTE FUNCTION capture_merge_request_notification();
