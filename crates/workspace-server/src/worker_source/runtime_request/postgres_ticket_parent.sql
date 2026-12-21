WITH ordinary_candidates AS (
    SELECT ticket_id FROM typed_tickets WHERE workspace_id=$1 AND (ticket_id=$2 OR slug=$2)
    UNION SELECT resource_id FROM workspace_resource_keys
        WHERE workspace_id=$1 AND resource_kind='ticket' AND resource_key=$2
    LIMIT 2
), candidates AS (
    SELECT ticket_id FROM ordinary_candidates
    UNION ALL
    SELECT ticket_id FROM ticket_objective_origins
    WHERE workspace_id=$1 AND resource_key=$2
      AND NOT EXISTS (SELECT 1 FROM ordinary_candidates)
), selected AS (
    SELECT t.ticket_id FROM candidates c JOIN typed_tickets t ON t.ticket_id=c.ticket_id
    WHERE t.workspace_id=$1 AND (SELECT count(*) FROM candidates)=1
)
SELECT jsonb_build_object('ticket_id',t.ticket_id,
    'observation',jsonb_build_object('parent_ticket_id',p.parent_ticket_id,'last_operation_key',p.last_operation_key),
    'parent',(SELECT jsonb_build_object('id',parent.ticket_id,'title',parent.title,'state',parent.workflow_state,
        'resource_key', k.resource_key, 'closure_reason', CASE WHEN parent.workflow_state='closed'
            THEN h.judgment_json::jsonb #> '{action,reason}' ELSE NULL END)
        FROM typed_tickets parent
        LEFT JOIN workspace_resource_keys k
          ON k.workspace_id=$1 AND k.resource_kind='ticket' AND k.resource_id=parent.ticket_id
        LEFT JOIN typed_ticket_case_metadata m
          ON m.workspace_id=$1 AND m.ticket_id=parent.ticket_id
        LEFT JOIN typed_ticket_case_history h
          ON h.workspace_id=m.workspace_id AND h.ticket_id=m.ticket_id AND h.operation_key=m.closure_operation_key
        WHERE parent.workspace_id=$1 AND parent.ticket_id=p.parent_ticket_id))::text
FROM selected t LEFT JOIN typed_ticket_parent_links p ON p.workspace_id=$1 AND p.ticket_id=t.ticket_id
