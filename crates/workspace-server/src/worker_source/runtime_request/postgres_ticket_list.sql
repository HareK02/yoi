WITH page AS MATERIALIZED (
    SELECT t.*, CASE t.workflow_state WHEN 'open' THEN 0 WHEN 'closed' THEN 1 ELSE 2 END AS state_rank
    FROM typed_tickets t
    WHERE t.workspace_id=$1 AND (cardinality($2::text[])=0 OR t.workflow_state=ANY($2))
      AND ($3::text IS NULL OR
        CASE t.workflow_state WHEN 'open' THEN 0 WHEN 'closed' THEN 1 ELSE 2 END > $4::bigint OR
        (CASE t.workflow_state WHEN 'open' THEN 0 WHEN 'closed' THEN 1 ELSE 2 END = $4 AND (
            t.updated_at COLLATE "C" < $5::text OR (t.updated_at IS NULL AND $5 IS NOT NULL)
            OR (t.updated_at IS NOT DISTINCT FROM $5 AND t.ticket_id COLLATE "C" > $3))))
    ORDER BY state_rank, t.updated_at COLLATE "C" DESC NULLS LAST, t.ticket_id COLLATE "C"
    LIMIT $6
)
SELECT jsonb_build_object(
    'id', t.ticket_id, 'resource_key', k.resource_key, 'title', t.title,
    'state', t.workflow_state, 'priority', t.priority, 'updated_at', t.updated_at,
    'queued_by', t.queued_by, 'queued_at', t.queued_at,
    'tags', COALESCE((SELECT jsonb_agg(jsonb_build_object('workspace_id',tag.workspace_id,
        'id',tag.tag_id,'name',tag.name,'last_operation_key',tag.last_operation_key,'deleted',tag.deleted)
        ORDER BY tag.tag_id COLLATE "C")
        FROM typed_ticket_tags x JOIN workspace_tags tag USING (workspace_id,tag_id)
        WHERE x.workspace_id=t.workspace_id AND x.ticket_id=t.ticket_id AND NOT tag.deleted), '[]'::jsonb),
    'closure_operation_key', m.closure_operation_key, 'closure', h.judgment_json::jsonb,
    'legacy_handoff', legacy.snapshot_json::jsonb
)::text
FROM page t
LEFT JOIN workspace_resource_keys k ON k.workspace_id=t.workspace_id
    AND k.resource_kind='ticket' AND k.resource_id=t.ticket_id
LEFT JOIN typed_ticket_case_metadata m ON m.workspace_id=t.workspace_id AND m.ticket_id=t.ticket_id
LEFT JOIN typed_ticket_case_history h ON h.workspace_id=t.workspace_id AND h.ticket_id=t.ticket_id
    AND h.operation_key=m.closure_operation_key AND t.workflow_state='closed'
LEFT JOIN typed_ticket_legacy_workflow_snapshot legacy ON legacy.workspace_id=t.workspace_id
    AND legacy.ticket_id=t.ticket_id
ORDER BY t.state_rank,t.updated_at COLLATE "C" DESC NULLS LAST,t.ticket_id COLLATE "C"
