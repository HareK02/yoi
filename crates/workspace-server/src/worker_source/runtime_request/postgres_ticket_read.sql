WITH ordinary_candidates AS (
    SELECT ticket_id FROM typed_tickets WHERE workspace_id=$1 AND (ticket_id=$2 OR slug=$2)
    UNION SELECT resource_id FROM workspace_resource_keys
        WHERE workspace_id=$1 AND resource_kind='ticket' AND resource_key=$2
    LIMIT 2
), candidates AS (
    SELECT ticket_id FROM ordinary_candidates
    UNION ALL
    -- A legacy public key is only a fallback. Ambiguous ordinary references
    -- still fail, and the retired internal Objective ID is not an alias here.
    SELECT ticket_id FROM ticket_objective_origins
    WHERE workspace_id=$1 AND resource_key=$2
      AND NOT EXISTS (SELECT 1 FROM ordinary_candidates)
), selected AS (
    SELECT t.* FROM candidates c JOIN typed_tickets t ON t.ticket_id=c.ticket_id
    WHERE t.workspace_id=$1 AND (SELECT count(*) FROM candidates)=1
), events AS (
    SELECT e.event_index, to_jsonb(e) || jsonb_build_object('attributes', COALESCE((
        SELECT jsonb_object_agg(a.key,a.value) FROM typed_ticket_event_attributes a
        WHERE a.workspace_id=$1 AND a.ticket_id=e.ticket_id AND a.event_index=e.event_index
    ), '{}'::jsonb), 'references', COALESCE((
        SELECT jsonb_agg(jsonb_build_object('kind', r.kind, 'target', r.target) ORDER BY r.ordinal)
        FROM typed_ticket_event_references r
        WHERE r.workspace_id=$1 AND r.ticket_id=e.ticket_id AND r.event_index=e.event_index
    ), '[]'::jsonb)) AS fact
    FROM selected t JOIN typed_ticket_events e ON e.ticket_id=t.ticket_id
    WHERE e.workspace_id=$1 AND NOT e.archived
), targets AS (
    SELECT x.ordinal, x.repository_key, x.ref_selector, x.access, r.repository_id
    FROM selected t JOIN typed_ticket_targets x ON x.ticket_id=t.ticket_id
    LEFT JOIN repositories r ON r.workspace_id=x.workspace_id AND r.repository_key=x.repository_key
    WHERE x.workspace_id=$1
), edges AS (
    SELECT r.*, CASE WHEN r.ticket_id=t.ticket_id THEN r.target ELSE r.ticket_id END AS peer_id
    FROM selected t JOIN typed_ticket_relations r
      ON r.workspace_id=$1 AND (r.ticket_id=t.ticket_id OR r.target=t.ticket_id)
), parent_fact AS (
    SELECT link.parent_ticket_id, link.last_operation_key
    FROM selected t JOIN typed_ticket_parent_links link
      ON link.workspace_id=$1 AND link.ticket_id=t.ticket_id
), worker_page AS (
    SELECT r.* FROM selected t JOIN typed_ticket_related_workers r
      ON r.workspace_id=$1 AND r.ticket_id=t.ticket_id
    ORDER BY r.record_id LIMIT ($3::bigint + 1)
)
SELECT jsonb_build_object(
    'id', t.ticket_id,
    'resource_key', (SELECT resource_key FROM workspace_resource_keys
        WHERE workspace_id=$1 AND resource_kind='ticket' AND resource_id=t.ticket_id),
    'slug',t.slug, 'kind',t.kind, 'status',t.status, 'workflow_state_explicit',t.workflow_state_explicit,
    'labels', COALESCE((SELECT jsonb_agg(label ORDER BY ordinal) FROM typed_ticket_labels
        WHERE workspace_id=$1 AND ticket_id=t.ticket_id), '[]'::jsonb),
    'meta_raw_json',t.meta_raw_json,
    'title',t.title, 'state',t.workflow_state, 'priority',t.priority, 'created_by',t.created_by,
    'created_at',t.created_at, 'updated_at',t.updated_at, 'readiness',t.readiness,
    'queued_by',t.queued_by, 'queued_at',t.queued_at, 'resolution',t.resolution,
    'risk_flags', COALESCE((SELECT jsonb_agg(risk_flag ORDER BY ordinal) FROM typed_ticket_risk_flags
        WHERE workspace_id=$1 AND ticket_id=t.ticket_id), '[]'::jsonb),
    'targets', COALESCE((SELECT jsonb_agg(jsonb_build_object(
        'repository_key',repository_key,'ref_selector',ref_selector,'access',access
    ) ORDER BY ordinal) FROM targets), '[]'::jsonb),
    'missing_repository', (SELECT repository_key FROM targets WHERE repository_id IS NULL ORDER BY ordinal LIMIT 1),
    'initial_post', (SELECT fact FROM events WHERE event_index=-1),
    'events', COALESCE((SELECT jsonb_agg(fact ORDER BY event_index) FROM events WHERE event_index>=0), '[]'::jsonb),
    'closure_operation_key', (SELECT closure_operation_key FROM typed_ticket_case_metadata
        WHERE workspace_id=$1 AND ticket_id=t.ticket_id),
    'legacy_handoff', (SELECT snapshot_json::jsonb FROM typed_ticket_legacy_workflow_snapshot
        WHERE workspace_id=$1 AND ticket_id=t.ticket_id),
    'migration_origin', (SELECT to_jsonb(o) - 'workspace_id' - 'ticket_id' FROM ticket_objective_origins o
        WHERE o.workspace_id=$1 AND o.ticket_id=t.ticket_id),
    'case_history', COALESCE((SELECT jsonb_agg(judgment_json::jsonb ORDER BY ordinal)
        FROM typed_ticket_case_history WHERE workspace_id=$1 AND ticket_id=t.ticket_id), '[]'::jsonb),
    'tags', COALESCE((SELECT jsonb_agg(jsonb_build_object('workspace_id',tag.workspace_id,
            'id',tag.tag_id,'name',tag.name,'last_operation_key',tag.last_operation_key,'deleted',tag.deleted)
            ORDER BY tag.tag_id)
        FROM typed_ticket_tags x JOIN workspace_tags tag USING (workspace_id,tag_id)
        WHERE x.workspace_id=$1 AND x.ticket_id=t.ticket_id AND NOT tag.deleted), '[]'::jsonb),
    'related_workers', jsonb_build_object('workspace_id',$1::text,'ticket_id',t.ticket_id,
        'items', COALESCE((SELECT jsonb_agg(jsonb_build_object(
            'workspace_id', r.workspace_id, 'ticket_id', r.ticket_id, 'record_id', r.record_id,
            'runtime_id', r.runtime_id, 'worker_id', r.worker_id, 'actor',r.actor, 'at',r.at,
            'provenance', r.provenance_json::jsonb, 'worker_resource_key', k.resource_key) ORDER BY r.record_id)
            FROM (SELECT * FROM worker_page ORDER BY record_id LIMIT $3) r
            LEFT JOIN workspace_resource_keys k ON k.workspace_id=r.workspace_id AND k.resource_kind='worker'
            -- Same retained identity encoding as store::worker_resource_id.
            AND k.resource_id=upper(encode(convert_to(r.runtime_id,'UTF8'),'hex')) || ':'
                           || upper(encode(convert_to(r.worker_id,'UTF8'),'hex'))), '[]'::jsonb),
        'next_cursor', CASE WHEN (SELECT count(*) FROM worker_page)>$3 THEN (
            SELECT jsonb_build_object('workspace_id',$1::text,'ticket_id',t.ticket_id,
                'after_record_id',record_id)::text FROM worker_page ORDER BY record_id OFFSET ($3-1) LIMIT 1
        ) ELSE NULL END),
    'merge_requests', COALESCE((SELECT jsonb_agg(jsonb_build_object(
        'repository_key',r.repository_key,
        'request', (to_jsonb(m) - 'lifecycle') || jsonb_build_object('state', m.lifecycle::jsonb, 'ticket_ids', (
            SELECT jsonb_agg(l.ticket_id ORDER BY l.ticket_id) FROM merge_request_ticket_relations l
            WHERE l.workspace_id=m.workspace_id AND l.merge_request_id=m.merge_request_id
        )),
        'thread', COALESCE((SELECT jsonb_agg(jsonb_build_object('kind',e.kind,'payload',e.payload_json,
            'sequence',e.sequence) ORDER BY e.sequence) FROM merge_request_thread_events e
            WHERE e.workspace_id=m.workspace_id AND e.merge_request_id=m.merge_request_id), '[]'::jsonb)
        ) ORDER BY m.updated_at COLLATE "C" DESC,m.merge_request_id)
        FROM (SELECT mr.* FROM merge_request_ticket_relations l JOIN merge_requests mr USING (workspace_id,merge_request_id)
              WHERE l.workspace_id=$1 AND l.ticket_id=t.ticket_id
              ORDER BY mr.updated_at COLLATE "C" DESC,mr.merge_request_id LIMIT 100) m
        LEFT JOIN repositories r ON r.workspace_id=m.workspace_id AND r.repository_id=m.repository_id
    ), '[]'::jsonb),
    'artifacts', COALESCE((SELECT jsonb_agg(relative_path ORDER BY relative_path) FROM typed_ticket_artifacts
        WHERE workspace_id=$1 AND ticket_id=t.ticket_id), '[]'::jsonb),
    'parent_link', jsonb_build_object('ticket_id',t.ticket_id,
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
            WHERE parent.workspace_id=$1 AND parent.ticket_id=p.parent_ticket_id)),
    'relation_facts', COALESCE((SELECT jsonb_agg(jsonb_build_object(
            'record', jsonb_build_object('ticket_id',r.ticket_id,'kind',r.kind,'target',r.target,
                'note',r.note,'author',r.author,'at',r.at),
            'peer_id',r.peer_id,'peer_state',peer.workflow_state,'peer_resource_key',rk.resource_key)
            ORDER BY r.ticket_id,r.kind,r.target)
        FROM edges r LEFT JOIN typed_tickets peer ON peer.workspace_id=$1 AND peer.ticket_id=r.peer_id
        LEFT JOIN workspace_resource_keys rk
          ON rk.workspace_id=$1 AND rk.resource_kind='ticket' AND rk.resource_id=r.peer_id), '[]'::jsonb)
)::text FROM selected t LEFT JOIN parent_fact p ON TRUE
