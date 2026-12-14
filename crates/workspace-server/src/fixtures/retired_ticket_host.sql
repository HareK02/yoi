-- Frozen Host-only DDL for pre-157 in-memory schema verification and upgrade tests.
CREATE TABLE ticket_assignment_ticket_tombstones (
    workspace_id TEXT NOT NULL,
    ticket_id TEXT NOT NULL,
    deleted_at TEXT NOT NULL,
    PRIMARY KEY (workspace_id, ticket_id),
    FOREIGN KEY (workspace_id) REFERENCES workspaces(workspace_id) ON DELETE CASCADE
);
CREATE TABLE ticket_assignment_worker_tombstones (
    workspace_id TEXT NOT NULL,
    runtime_id TEXT NOT NULL,
    worker_id TEXT NOT NULL,
    deleted_at TEXT NOT NULL,
    PRIMARY KEY (workspace_id, runtime_id, worker_id),
    FOREIGN KEY (workspace_id) REFERENCES workspaces(workspace_id) ON DELETE CASCADE
);
CREATE TABLE ticket_assignment_work_releases (
    workspace_id TEXT NOT NULL,
    assignment_id TEXT NOT NULL,
    released_at TEXT NOT NULL,
    PRIMARY KEY (workspace_id, assignment_id),
    FOREIGN KEY (workspace_id, assignment_id)
        REFERENCES ticket_worker_assignments(workspace_id, assignment_id) ON DELETE CASCADE
);
CREATE VIEW ticket_active_worker_assignments AS
    SELECT current.* FROM ticket_current_worker_assignments AS current
    JOIN typed_tickets AS ticket
      ON ticket.workspace_id = current.workspace_id AND ticket.ticket_id = current.ticket_id
    WHERE ticket.workflow_state = 'open'
      AND NOT EXISTS (SELECT 1 FROM ticket_assignment_work_releases AS released
        WHERE released.workspace_id = current.workspace_id
          AND released.assignment_id = current.assignment_id);
CREATE TABLE ticket_assignment_delivery_origins (
 workspace_id TEXT NOT NULL, ticket_id TEXT NOT NULL, assignment_id TEXT NOT NULL,
 input_event_id TEXT NOT NULL, after_ticket_event_index INTEGER NOT NULL,
 PRIMARY KEY(workspace_id,assignment_id),
 FOREIGN KEY(workspace_id,ticket_id,assignment_id) REFERENCES ticket_worker_assignments(workspace_id,ticket_id,assignment_id)
);
CREATE TABLE ticket_assignment_deliveries (
 workspace_id TEXT NOT NULL, assignment_id TEXT NOT NULL, input_event_id TEXT NOT NULL,
 delivery_id TEXT NOT NULL, payload_json TEXT NOT NULL CHECK(json_valid(payload_json)),
 reserved_source_json TEXT NOT NULL CHECK(json_valid(reserved_source_json)),
 PRIMARY KEY(workspace_id,assignment_id,input_event_id), UNIQUE(workspace_id,delivery_id),
 FOREIGN KEY(workspace_id,assignment_id) REFERENCES ticket_worker_assignments(workspace_id,assignment_id)
);
CREATE TABLE ticket_assignment_delivery_requests (
 workspace_id TEXT NOT NULL, delivery_id TEXT NOT NULL, content TEXT NOT NULL,
 PRIMARY KEY(workspace_id,delivery_id),
 FOREIGN KEY(workspace_id,delivery_id) REFERENCES ticket_assignment_deliveries(workspace_id,delivery_id)
);
CREATE TABLE ticket_assignment_delivery_acknowledgements (
 workspace_id TEXT NOT NULL, delivery_id TEXT NOT NULL,
 source_json TEXT NOT NULL CHECK(json_valid(source_json)), PRIMARY KEY(workspace_id,delivery_id),
 FOREIGN KEY(workspace_id,delivery_id) REFERENCES ticket_assignment_deliveries(workspace_id,delivery_id)
);
CREATE TABLE ticket_assignment_operation_fences (
 workspace_id TEXT NOT NULL, operation_id TEXT NOT NULL, orchestrator_assignment_id TEXT NOT NULL,
 runtime_id TEXT NOT NULL, worker_id TEXT NOT NULL, agent_key TEXT NOT NULL,
 authentication_binding_id TEXT NOT NULL, source_json TEXT NOT NULL CHECK(json_valid(source_json)),
 PRIMARY KEY(workspace_id,operation_id),
 FOREIGN KEY(workspace_id,operation_id) REFERENCES ticket_assignment_operations(workspace_id,operation_id),
 FOREIGN KEY(workspace_id,orchestrator_assignment_id) REFERENCES ticket_worker_assignments(workspace_id,assignment_id)
);
CREATE TABLE ticket_assignment_content_inputs (
    input_sequence INTEGER PRIMARY KEY AUTOINCREMENT,
    workspace_id TEXT NOT NULL,
    ticket_id TEXT NOT NULL,
    assignment_id TEXT NOT NULL,
    after_ticket_event_index INTEGER NOT NULL, actor TEXT, kind TEXT NOT NULL DEFAULT 'content_edit', source_change_id TEXT REFERENCES typed_ticket_content_changes(change_id),
    FOREIGN KEY(workspace_id,ticket_id,assignment_id)
        REFERENCES ticket_worker_assignments(workspace_id,ticket_id,assignment_id)
);
CREATE TABLE notification_decisions (
 source_sequence INTEGER PRIMARY KEY REFERENCES notification_sources(sequence),
 workspace_id TEXT NOT NULL, delivery_id TEXT NOT NULL,
 disposition TEXT NOT NULL CHECK(disposition IN ('deliver','suppress','defer')),
 reason TEXT NOT NULL, purpose TEXT NOT NULL,
 last_offered INTEGER NOT NULL DEFAULT 0,
 UNIQUE(workspace_id,delivery_id)
);
CREATE TABLE notification_requests (
 workspace_id TEXT NOT NULL, delivery_id TEXT NOT NULL, content TEXT NOT NULL,
 target_json TEXT NOT NULL CHECK(json_valid(target_json)),
 PRIMARY KEY(workspace_id,delivery_id),
 FOREIGN KEY(workspace_id,delivery_id) REFERENCES notification_decisions(workspace_id,delivery_id)
);
CREATE TABLE notification_acknowledgements (
 workspace_id TEXT NOT NULL, delivery_id TEXT NOT NULL,
 target_json TEXT NOT NULL CHECK(json_valid(target_json)),
 PRIMARY KEY(workspace_id,delivery_id),
 FOREIGN KEY(workspace_id,delivery_id) REFERENCES notification_requests(workspace_id,delivery_id)
);
CREATE TABLE notification_failures (
 sequence INTEGER PRIMARY KEY AUTOINCREMENT, workspace_id TEXT NOT NULL,
 delivery_id TEXT NOT NULL, code TEXT NOT NULL,
 recorded_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ','now')),
 FOREIGN KEY(workspace_id,delivery_id) REFERENCES notification_decisions(workspace_id,delivery_id)
);
CREATE TABLE notification_assignment_targets (
 workspace_id TEXT NOT NULL, delivery_id TEXT NOT NULL,
 runtime_id TEXT NOT NULL, worker_id TEXT NOT NULL, agent_key TEXT NOT NULL,
 authentication_binding_id TEXT NOT NULL,
 PRIMARY KEY(workspace_id,delivery_id,runtime_id,worker_id,agent_key,authentication_binding_id),
 FOREIGN KEY(workspace_id,delivery_id) REFERENCES ticket_assignment_deliveries(workspace_id,delivery_id)
);
CREATE INDEX notification_decisions_pending ON notification_decisions(workspace_id,disposition,last_offered,source_sequence);
CREATE INDEX notification_failures_delivery ON notification_failures(workspace_id,delivery_id,sequence);
CREATE TABLE merge_request_source_observations (
 sequence INTEGER PRIMARY KEY AUTOINCREMENT,
 workspace_id TEXT NOT NULL, merge_request_id TEXT NOT NULL,
 subject_ref TEXT NOT NULL, previous_subject_ref TEXT,
 observed_at TEXT NOT NULL,
 FOREIGN KEY(workspace_id,merge_request_id) REFERENCES merge_requests(workspace_id,merge_request_id)
);
CREATE INDEX mr_source_observation_latest ON merge_request_source_observations(workspace_id,merge_request_id,sequence);
CREATE TABLE ticket_implementation_delegations (
 workspace_id TEXT NOT NULL, assignment_id TEXT NOT NULL, orchestrator_assignment_id TEXT,
 PRIMARY KEY(workspace_id,assignment_id),
 FOREIGN KEY(workspace_id,assignment_id) REFERENCES ticket_worker_assignments(workspace_id,assignment_id),
 FOREIGN KEY(workspace_id,orchestrator_assignment_id) REFERENCES ticket_worker_assignments(workspace_id,assignment_id)
);
CREATE TABLE "ticket_implementation_results" (
 workspace_id TEXT NOT NULL, ticket_id TEXT NOT NULL, operation_key TEXT NOT NULL,
 result_id TEXT NOT NULL,
 runtime_id TEXT NOT NULL, worker_id TEXT NOT NULL, request_json TEXT NOT NULL CHECK(json_valid(request_json)),
 created_at TEXT NOT NULL,
 PRIMARY KEY(workspace_id,operation_key), UNIQUE(workspace_id,result_id),
 FOREIGN KEY(workspace_id,ticket_id) REFERENCES typed_tickets(workspace_id,ticket_id)
);
CREATE TABLE "notification_sources" (
        sequence INTEGER PRIMARY KEY AUTOINCREMENT,
        workspace_id TEXT NOT NULL, ticket_id TEXT, input_event_id TEXT NOT NULL,
        role TEXT NOT NULL, assignment_id TEXT NOT NULL, kind TEXT NOT NULL,
        actor TEXT, event_index INTEGER, facts_json TEXT NOT NULL CHECK(json_valid(facts_json)),
        CHECK(ticket_id IS NOT NULL OR role='backend_job'),
        UNIQUE(workspace_id,ticket_id,input_event_id,role,assignment_id),
        FOREIGN KEY(workspace_id,ticket_id) REFERENCES typed_tickets(workspace_id,ticket_id));
CREATE UNIQUE INDEX notification_job_identity ON notification_sources(workspace_id,input_event_id) WHERE role='backend_job';
CREATE TABLE notification_job_targets (
            workspace_id TEXT NOT NULL, delivery_id TEXT NOT NULL, target_json TEXT NOT NULL CHECK(json_valid(target_json)),
            PRIMARY KEY(workspace_id,delivery_id),
            FOREIGN KEY(workspace_id,delivery_id) REFERENCES notification_requests(workspace_id,delivery_id));
CREATE TABLE notification_source_preparation_failures (
        sequence INTEGER PRIMARY KEY AUTOINCREMENT,
        source_sequence INTEGER NOT NULL REFERENCES notification_sources(sequence),
        code TEXT NOT NULL,
        recorded_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ','now')));
CREATE INDEX notification_source_preparation_failures_source ON notification_source_preparation_failures(source_sequence,sequence);
CREATE TABLE notification_source_offers (
        source_sequence INTEGER PRIMARY KEY REFERENCES notification_sources(sequence),
        last_offered INTEGER NOT NULL CHECK(last_offered > 0));
CREATE TRIGGER worker_assignment_insert_blocked_by_runtime_removal
BEFORE INSERT ON ticket_current_worker_assignments FOR EACH ROW
WHEN EXISTS (
    SELECT 1 FROM runtime_removal_operations operation
    WHERE operation.runtime_id = NEW.runtime_id
      AND operation.state IN ('pending', 'cleanup_pending')
)
BEGIN SELECT RAISE(ABORT, 'runtime_removal_in_progress'); END;
CREATE TRIGGER worker_assignment_update_blocked_by_runtime_removal
BEFORE UPDATE ON ticket_current_worker_assignments FOR EACH ROW
WHEN EXISTS (
    SELECT 1 FROM runtime_removal_operations operation
    WHERE operation.runtime_id = NEW.runtime_id
      AND operation.state IN ('pending', 'cleanup_pending')
)
BEGIN SELECT RAISE(ABORT, 'runtime_removal_in_progress'); END;
CREATE TRIGGER ticket_assignment_operations_validate_insert
        BEFORE INSERT ON ticket_assignment_operations
        WHEN NOT EXISTS (
            SELECT 1 FROM typed_tickets AS ticket
            WHERE ticket.workspace_id = NEW.workspace_id AND ticket.ticket_id = NEW.ticket_id
        )
        BEGIN
            SELECT RAISE(ABORT, 'Ticket assignment operation must reference a Ticket in the same Workspace');
        END;
CREATE TRIGGER ticket_assignment_ticket_parent_tombstone
        BEFORE DELETE ON typed_tickets
        WHEN EXISTS (
            SELECT 1 FROM ticket_worker_assignments AS assignment
            WHERE assignment.workspace_id = OLD.workspace_id
              AND assignment.ticket_id = OLD.ticket_id
        )
        BEGIN
            INSERT OR IGNORE INTO ticket_assignment_ticket_tombstones (
                workspace_id, ticket_id, deleted_at
            ) VALUES (OLD.workspace_id, OLD.ticket_id, CURRENT_TIMESTAMP);
        END;
CREATE TRIGGER ticket_assignment_user_principal_insert
        BEFORE INSERT ON ticket_current_worker_assignments
        WHEN NEW.principal_kind = 'user'
        BEGIN
            SELECT CASE WHEN NOT EXISTS (
                SELECT 1 FROM accounts
                WHERE account_id = NEW.principal_id AND kind = 'user'
            ) THEN RAISE(ABORT, 'Ticket assignment user principal is not a valid Account user') END;
        END;
CREATE TRIGGER ticket_assignment_user_principal_update
        BEFORE UPDATE ON ticket_current_worker_assignments
        WHEN NEW.principal_kind = 'user'
        BEGIN
            SELECT CASE WHEN NOT EXISTS (
                SELECT 1 FROM accounts
                WHERE account_id = NEW.principal_id AND kind = 'user'
            ) THEN RAISE(ABORT, 'Ticket assignment user principal is not a valid Account user') END;
        END;
CREATE TRIGGER ticket_assignment_worker_parent_tombstone_delete
        BEFORE DELETE ON worker_registry
        WHEN EXISTS (
            SELECT 1 FROM ticket_worker_assignments AS assignment
            WHERE assignment.workspace_id = OLD.workspace_id
              AND assignment.principal_kind = 'worker'
              AND assignment.runtime_id = OLD.runtime_id
              AND assignment.worker_id = OLD.worker_id
        )
        BEGIN
            INSERT OR IGNORE INTO ticket_assignment_worker_tombstones (
                workspace_id, runtime_id, worker_id, deleted_at
            ) VALUES (OLD.workspace_id, OLD.runtime_id, OLD.worker_id, CURRENT_TIMESTAMP);
        END;
CREATE TRIGGER ticket_assignment_worker_parent_tombstone_move
        BEFORE UPDATE OF runtime_id ON worker_registry
        WHEN OLD.runtime_id != NEW.runtime_id
         AND EXISTS (
            SELECT 1 FROM ticket_worker_assignments AS assignment
            WHERE assignment.workspace_id = OLD.workspace_id
              AND assignment.principal_kind = 'worker'
              AND assignment.runtime_id = OLD.runtime_id
              AND assignment.worker_id = OLD.worker_id
        )
        BEGIN
            INSERT OR IGNORE INTO ticket_assignment_worker_tombstones (
                workspace_id, runtime_id, worker_id, deleted_at
            ) VALUES (OLD.workspace_id, OLD.runtime_id, OLD.worker_id, CURRENT_TIMESTAMP);
        END;
CREATE TRIGGER ticket_assignment_workspace_agent_insert
        BEFORE INSERT ON ticket_current_worker_assignments
        WHEN NEW.principal_kind = 'workspace_agent'
        BEGIN
            SELECT CASE WHEN NEW.principal_id != 'workspace-orchestrator'
                THEN RAISE(ABORT, 'Ticket assignment Workspace agent is not registered') END;
        END;
CREATE TRIGGER ticket_assignment_workspace_agent_update
        BEFORE UPDATE ON ticket_current_worker_assignments
        WHEN NEW.principal_kind = 'workspace_agent'
        BEGIN
            SELECT CASE WHEN NEW.principal_id != 'workspace-orchestrator'
                THEN RAISE(ABORT, 'Ticket assignment Workspace agent is not registered') END;
        END;
CREATE TRIGGER ticket_worker_assignment_events_validate_insert
        BEFORE INSERT ON ticket_worker_assignment_events
        WHEN (NEW.assignment_id IS NOT NULL AND NOT EXISTS (
                SELECT 1 FROM ticket_worker_assignments AS assignment
                WHERE assignment.workspace_id = NEW.workspace_id
                  AND assignment.ticket_id = NEW.ticket_id
                  AND assignment.role = NEW.role
                  AND assignment.assignment_id = NEW.assignment_id
            ))
            OR (NEW.previous_assignment_id IS NOT NULL AND NOT EXISTS (
                SELECT 1 FROM ticket_worker_assignments AS assignment
                WHERE assignment.workspace_id = NEW.workspace_id
                  AND assignment.ticket_id = NEW.ticket_id
                  AND assignment.role = NEW.role
                  AND assignment.assignment_id = NEW.previous_assignment_id
            ))
        BEGIN
            SELECT RAISE(ABORT, 'Ticket assignment event must reference the same Ticket role');
        END;
CREATE TRIGGER ticket_worker_assignments_validate_insert
        BEFORE INSERT ON ticket_worker_assignments
        WHEN NOT EXISTS (
                SELECT 1 FROM typed_tickets AS ticket
                WHERE ticket.workspace_id = NEW.workspace_id AND ticket.ticket_id = NEW.ticket_id
            )
            OR (NEW.principal_kind = 'worker' AND NOT EXISTS (
                SELECT 1 FROM worker_registry AS worker
                WHERE worker.workspace_id = NEW.workspace_id
                  AND worker.runtime_id = NEW.runtime_id
                  AND worker.worker_id = NEW.worker_id
            ))
            OR (NEW.principal_kind = 'user' AND NOT EXISTS (
                SELECT 1 FROM accounts
                WHERE account_id = NEW.principal_id AND kind = 'user'
            ))
            OR (NEW.principal_kind = 'workspace_agent' AND NEW.principal_id != 'workspace-orchestrator')
        BEGIN
            SELECT RAISE(ABORT, 'Ticket assignment principal is not valid in this Workspace');
        END;
CREATE TRIGGER ticket_worker_assignments_validate_update
        BEFORE UPDATE OF workspace_id, ticket_id, principal_kind, principal_id, runtime_id, worker_id
        ON ticket_worker_assignments
        WHEN NOT EXISTS (
                SELECT 1 FROM typed_tickets AS ticket
                WHERE ticket.workspace_id = NEW.workspace_id AND ticket.ticket_id = NEW.ticket_id
            )
            OR (NEW.principal_kind = 'worker' AND NOT EXISTS (
                SELECT 1 FROM worker_registry AS worker
                WHERE worker.workspace_id = NEW.workspace_id
                  AND worker.runtime_id = NEW.runtime_id
                  AND worker.worker_id = NEW.worker_id
            ))
            OR (NEW.principal_kind = 'user' AND NOT EXISTS (
                SELECT 1 FROM accounts
                WHERE account_id = NEW.principal_id AND kind = 'user'
            ))
            OR (NEW.principal_kind = 'workspace_agent' AND NEW.principal_id != 'workspace-orchestrator')
        BEGIN
            SELECT RAISE(ABORT, 'Ticket assignment principal is not valid in this Workspace');
        END;
CREATE TRIGGER ticket_terminal_releases_work
AFTER UPDATE OF workflow_state ON typed_tickets
WHEN NEW.workflow_state = 'closed'
BEGIN
    INSERT OR IGNORE INTO ticket_assignment_work_releases
        SELECT workspace_id, assignment_id, COALESCE(NEW.updated_at, updated_at)
        FROM ticket_current_worker_assignments
        WHERE workspace_id = NEW.workspace_id AND ticket_id = NEW.ticket_id;
END;
CREATE TRIGGER ticket_terminal_assignment_releases_work_insert
AFTER INSERT ON ticket_current_worker_assignments
WHEN EXISTS (SELECT 1 FROM typed_tickets WHERE workspace_id = NEW.workspace_id
    AND ticket_id = NEW.ticket_id AND workflow_state = 'closed')
BEGIN
    INSERT OR IGNORE INTO ticket_assignment_work_releases
        VALUES (NEW.workspace_id, NEW.assignment_id, NEW.updated_at);
END;
CREATE TRIGGER ticket_terminal_assignment_releases_work_update
AFTER UPDATE ON ticket_current_worker_assignments
WHEN EXISTS (SELECT 1 FROM typed_tickets WHERE workspace_id = NEW.workspace_id
    AND ticket_id = NEW.ticket_id AND workflow_state = 'closed')
BEGIN
    INSERT OR IGNORE INTO ticket_assignment_work_releases
        VALUES (NEW.workspace_id, NEW.assignment_id, NEW.updated_at);
END;
CREATE TRIGGER ticket_active_worker_role_insert
BEFORE INSERT ON ticket_current_worker_assignments
WHEN NEW.principal_kind = 'worker'
 AND EXISTS (SELECT 1 FROM typed_tickets WHERE workspace_id = NEW.workspace_id
    AND ticket_id = NEW.ticket_id AND workflow_state = 'open')
 AND NOT EXISTS (SELECT 1 FROM ticket_assignment_work_releases
    WHERE workspace_id = NEW.workspace_id AND assignment_id = NEW.assignment_id)
 AND EXISTS (SELECT 1 FROM ticket_active_worker_assignments
    WHERE workspace_id = NEW.workspace_id AND role = NEW.role
      AND runtime_id = NEW.runtime_id AND worker_id = NEW.worker_id
      AND assignment_id != NEW.assignment_id)
BEGIN SELECT RAISE(ABORT, 'Worker already has unfinished Ticket work in this role'); END;
CREATE TRIGGER ticket_active_worker_role_update
BEFORE UPDATE ON ticket_current_worker_assignments
WHEN NEW.principal_kind = 'worker'
 AND EXISTS (SELECT 1 FROM typed_tickets WHERE workspace_id = NEW.workspace_id
    AND ticket_id = NEW.ticket_id AND workflow_state = 'open')
 AND NOT EXISTS (SELECT 1 FROM ticket_assignment_work_releases
    WHERE workspace_id = NEW.workspace_id AND assignment_id = NEW.assignment_id)
 AND EXISTS (SELECT 1 FROM ticket_active_worker_assignments
    WHERE workspace_id = NEW.workspace_id AND role = NEW.role
      AND runtime_id = NEW.runtime_id AND worker_id = NEW.worker_id
      AND assignment_id != OLD.assignment_id)
BEGIN SELECT RAISE(ABORT, 'Worker already has unfinished Ticket work in this role'); END;
CREATE TRIGGER ticket_active_worker_principal_insert
BEFORE INSERT ON ticket_current_worker_assignments
WHEN NEW.principal_kind = 'worker' AND (
 NOT EXISTS (SELECT 1 FROM worker_registry WHERE workspace_id = NEW.workspace_id
    AND runtime_id = NEW.runtime_id AND worker_id = NEW.worker_id)
 OR EXISTS (SELECT 1 FROM worker_removal_operations WHERE workspace_id = NEW.workspace_id
    AND runtime_id = NEW.runtime_id AND worker_id = NEW.worker_id
    AND state IN ('executing', 'failed', 'succeeded')))
BEGIN SELECT RAISE(ABORT, 'Worker is missing or removal is reserved'); END;
CREATE TRIGGER ticket_active_worker_principal_update
BEFORE UPDATE ON ticket_current_worker_assignments
WHEN NEW.principal_kind = 'worker' AND (
 NOT EXISTS (SELECT 1 FROM worker_registry WHERE workspace_id = NEW.workspace_id
    AND runtime_id = NEW.runtime_id AND worker_id = NEW.worker_id)
 OR EXISTS (SELECT 1 FROM worker_removal_operations WHERE workspace_id = NEW.workspace_id
    AND runtime_id = NEW.runtime_id AND worker_id = NEW.worker_id
    AND state IN ('executing', 'failed', 'succeeded')))
BEGIN SELECT RAISE(ABORT, 'Worker is missing or removal is reserved'); END;
CREATE TRIGGER ticket_assignment_delivery_request_no_update BEFORE UPDATE ON ticket_assignment_delivery_requests
BEGIN SELECT RAISE(ABORT,'Assignment delivery request is immutable'); END;
CREATE TRIGGER ticket_assignment_delivery_request_no_delete BEFORE DELETE ON ticket_assignment_delivery_requests
BEGIN SELECT RAISE(ABORT,'Assignment delivery request is immutable'); END;
CREATE TRIGGER ticket_assignment_delivery_origin_insert
AFTER INSERT ON typed_ticket_assignment_tracking_history
WHEN json_extract(NEW.source_context_json,'$.kind')='assignment'
BEGIN
 INSERT INTO ticket_assignment_delivery_origins
 VALUES(NEW.workspace_id,NEW.ticket_id,NEW.assignment_id,'assignment-event:' || NEW.event_id,
 COALESCE((SELECT MAX(event_index) FROM typed_ticket_events
 WHERE workspace_id=NEW.workspace_id AND ticket_id=NEW.ticket_id),-1));
END;
CREATE TRIGGER ticket_assignment_delivery_payload_no_update BEFORE UPDATE ON ticket_assignment_deliveries
BEGIN SELECT RAISE(ABORT,'Assignment delivery payload is immutable'); END;
CREATE TRIGGER ticket_assignment_delivery_payload_no_delete BEFORE DELETE ON ticket_assignment_deliveries
BEGIN SELECT RAISE(ABORT,'Assignment delivery payload is immutable'); END;
CREATE TRIGGER ticket_assignment_delivery_ack_no_update BEFORE UPDATE ON ticket_assignment_delivery_acknowledgements
BEGIN SELECT RAISE(ABORT,'Assignment delivery acknowledgement is immutable'); END;
CREATE TRIGGER ticket_assignment_delivery_ack_no_delete BEFORE DELETE ON ticket_assignment_delivery_acknowledgements
BEGIN SELECT RAISE(ABORT,'Assignment delivery acknowledgement is immutable'); END;
CREATE TRIGGER ticket_assignment_operation_fence_no_update BEFORE UPDATE ON ticket_assignment_operation_fences
BEGIN SELECT RAISE(ABORT,'Assignment startup fence is immutable'); END;
CREATE TRIGGER ticket_assignment_operation_fence_no_delete BEFORE DELETE ON ticket_assignment_operation_fences
BEGIN SELECT RAISE(ABORT,'Assignment startup fence is immutable'); END;
CREATE TRIGGER ticket_assignment_delivery_origin_no_update BEFORE UPDATE ON ticket_assignment_delivery_origins
BEGIN SELECT RAISE(ABORT,'Assignment input origin is immutable'); END;
CREATE TRIGGER ticket_assignment_delivery_origin_no_delete BEFORE DELETE ON ticket_assignment_delivery_origins
BEGIN SELECT RAISE(ABORT,'Assignment input origin is immutable'); END;
CREATE TRIGGER ticket_assignment_content_input_no_update
BEFORE UPDATE ON ticket_assignment_content_inputs
BEGIN SELECT RAISE(ABORT,'Assignment content input is immutable'); END;
CREATE TRIGGER ticket_assignment_content_input_no_delete
BEFORE DELETE ON ticket_assignment_content_inputs
BEGIN SELECT RAISE(ABORT,'Assignment content input is immutable'); END;
CREATE TRIGGER ticket_legacy_orchestrator_delivery_no_insert
BEFORE INSERT ON ticket_assignment_deliveries
WHEN EXISTS(SELECT 1 FROM ticket_worker_assignments a
 WHERE a.workspace_id=NEW.workspace_id AND a.assignment_id=NEW.assignment_id
 AND a.role='orchestrator' AND a.principal_kind!='subject')
BEGIN SELECT RAISE(ABORT,'Legacy Orchestrator responsibility is nonoperational'); END;
CREATE TRIGGER ticket_legacy_orchestrator_start_no_insert
BEFORE INSERT ON ticket_assignment_operation_fences
WHEN NOT EXISTS(SELECT 1 FROM ticket_worker_assignments a
 WHERE a.workspace_id=NEW.workspace_id AND a.assignment_id=NEW.orchestrator_assignment_id
 AND a.role='orchestrator' AND a.principal_kind='subject')
BEGIN SELECT RAISE(ABORT,'Ticket startup fence requires Subject responsibility'); END;
CREATE TRIGGER ticket_assignment_title_input AFTER INSERT ON typed_ticket_content_changes
WHEN NEW.title_changed=1 BEGIN
 INSERT INTO ticket_assignment_content_inputs(workspace_id,ticket_id,assignment_id,after_ticket_event_index,actor,kind,source_change_id)
 SELECT NEW.workspace_id,NEW.ticket_id,c.assignment_id,
 COALESCE((SELECT MAX(event_index) FROM typed_ticket_events WHERE workspace_id=NEW.workspace_id AND ticket_id=NEW.ticket_id),-1),NEW.actor,NEW.kind,NEW.change_id
 FROM ticket_current_worker_assignments c WHERE c.workspace_id=NEW.workspace_id AND c.ticket_id=NEW.ticket_id;
END;
CREATE TRIGGER ticket_assignment_initial_post_input AFTER INSERT ON typed_ticket_content_changes
WHEN NEW.title_changed=0 BEGIN
 INSERT INTO ticket_assignment_content_inputs(workspace_id,ticket_id,assignment_id,after_ticket_event_index,actor,kind,source_change_id)
 SELECT NEW.workspace_id,NEW.ticket_id,c.assignment_id,
 COALESCE((SELECT MAX(event_index) FROM typed_ticket_events WHERE workspace_id=NEW.workspace_id AND ticket_id=NEW.ticket_id),-1),NEW.actor,NEW.kind,NEW.change_id
 FROM ticket_current_worker_assignments c WHERE c.workspace_id=NEW.workspace_id AND c.ticket_id=NEW.ticket_id;
END;
CREATE TRIGGER notification_ticket_event AFTER INSERT ON typed_ticket_events WHEN NEW.event_index>=0 BEGIN INSERT OR IGNORE INTO notification_sources(workspace_id,ticket_id,input_event_id,role,assignment_id,kind,actor,event_index,facts_json)
 SELECT NEW.workspace_id,NEW.ticket_id,'ticket-event:' || NEW.event_index,roles.role,COALESCE(a.assignment_id,''),CASE WHEN NEW.state_field='case' THEN 'case' WHEN NEW.state_field='tags' THEN 'tags' ELSE NEW.kind END,NEW.author,NEW.event_index,json_object('principal_kind',a.principal_kind,'principal_id',a.principal_id,'runtime_id',CASE WHEN a.principal_kind='subject' THEN (SELECT runtime_id FROM worker_singleton_owners WHERE workspace_id=a.workspace_id AND singleton_key='subjektiv:' || a.principal_id) ELSE a.runtime_id END,'worker_id',CASE WHEN a.principal_kind='subject' THEN (SELECT worker_id FROM worker_singleton_owners WHERE workspace_id=a.workspace_id AND singleton_key='subjektiv:' || a.principal_id) ELSE a.worker_id END,'status',json_extract(a.tracking_json,'$.status'),'case_state',t.workflow_state,'released',json(CASE WHEN EXISTS(SELECT 1 FROM ticket_assignment_work_releases r WHERE r.workspace_id=a.workspace_id AND r.assignment_id=a.assignment_id) THEN 'true' ELSE 'false' END))
 FROM (SELECT 'orchestrator' role UNION ALL SELECT 'worker') roles
 JOIN typed_tickets t ON t.workspace_id=NEW.workspace_id AND t.ticket_id=NEW.ticket_id
 LEFT JOIN ticket_current_worker_assignments c ON c.workspace_id=t.workspace_id AND c.ticket_id=t.ticket_id AND c.role=roles.role
 LEFT JOIN ticket_worker_assignments a ON a.workspace_id=c.workspace_id AND a.assignment_id=c.assignment_id; END;
CREATE TRIGGER notification_assignment_history AFTER INSERT ON typed_ticket_assignment_tracking_history BEGIN INSERT OR IGNORE INTO notification_sources(workspace_id,ticket_id,input_event_id,role,assignment_id,kind,actor,event_index,facts_json)
 SELECT NEW.workspace_id,NEW.ticket_id,'assignment-event:' || NEW.event_id,roles.role,COALESCE(a.assignment_id,''),CASE WHEN json_extract(NEW.source_context_json,'$.kind')='assignment' THEN 'assignment' ELSE 'tracking' END,json_extract(NEW.source_context_json,'$.actor'),NULL,json_object('principal_kind',a.principal_kind,'principal_id',a.principal_id,'runtime_id',CASE WHEN a.principal_kind='subject' THEN (SELECT runtime_id FROM worker_singleton_owners WHERE workspace_id=a.workspace_id AND singleton_key='subjektiv:' || a.principal_id) ELSE a.runtime_id END,'worker_id',CASE WHEN a.principal_kind='subject' THEN (SELECT worker_id FROM worker_singleton_owners WHERE workspace_id=a.workspace_id AND singleton_key='subjektiv:' || a.principal_id) ELSE a.worker_id END,'status',json_extract(a.tracking_json,'$.status'),'case_state',t.workflow_state,'released',json(CASE WHEN EXISTS(SELECT 1 FROM ticket_assignment_work_releases r WHERE r.workspace_id=a.workspace_id AND r.assignment_id=a.assignment_id) THEN 'true' ELSE 'false' END))
 FROM (SELECT 'orchestrator' role UNION ALL SELECT 'worker') roles
 JOIN typed_tickets t ON t.workspace_id=NEW.workspace_id AND t.ticket_id=NEW.ticket_id
 LEFT JOIN ticket_current_worker_assignments c ON c.workspace_id=t.workspace_id AND c.ticket_id=t.ticket_id AND c.role=roles.role
 LEFT JOIN ticket_worker_assignments a ON a.workspace_id=c.workspace_id AND a.assignment_id=c.assignment_id; END;
CREATE TRIGGER notification_assignment_change AFTER INSERT ON ticket_worker_assignment_events BEGIN INSERT OR IGNORE INTO notification_sources(workspace_id,ticket_id,input_event_id,role,assignment_id,kind,actor,event_index,facts_json)
 SELECT NEW.workspace_id,NEW.ticket_id,'assignment-change:' || NEW.event_id,roles.role,COALESCE(a.assignment_id,''),'assignment_changed',NEW.actor,NULL,json_object('principal_kind',a.principal_kind,'principal_id',a.principal_id,'runtime_id',CASE WHEN a.principal_kind='subject' THEN (SELECT runtime_id FROM worker_singleton_owners WHERE workspace_id=a.workspace_id AND singleton_key='subjektiv:' || a.principal_id) ELSE a.runtime_id END,'worker_id',CASE WHEN a.principal_kind='subject' THEN (SELECT worker_id FROM worker_singleton_owners WHERE workspace_id=a.workspace_id AND singleton_key='subjektiv:' || a.principal_id) ELSE a.worker_id END,'status',json_extract(a.tracking_json,'$.status'),'case_state',t.workflow_state,'released',json(CASE WHEN EXISTS(SELECT 1 FROM ticket_assignment_work_releases r WHERE r.workspace_id=a.workspace_id AND r.assignment_id=a.assignment_id) THEN 'true' ELSE 'false' END))
 FROM (SELECT 'orchestrator' role UNION ALL SELECT 'worker') roles
 JOIN typed_tickets t ON t.workspace_id=NEW.workspace_id AND t.ticket_id=NEW.ticket_id
 LEFT JOIN ticket_current_worker_assignments c ON c.workspace_id=t.workspace_id AND c.ticket_id=t.ticket_id AND c.role=roles.role
 LEFT JOIN ticket_worker_assignments a ON a.workspace_id=c.workspace_id AND a.assignment_id=c.assignment_id;
 INSERT OR IGNORE INTO notification_sources(workspace_id,ticket_id,input_event_id,role,assignment_id,kind,actor,event_index,facts_json)
 SELECT a.workspace_id,a.ticket_id,'assignment-change:' || NEW.event_id,a.role,a.assignment_id,'release',NEW.actor,NULL,json_set(json_object('principal_kind',a.principal_kind,'principal_id',a.principal_id,'runtime_id',CASE WHEN a.principal_kind='subject' THEN (SELECT runtime_id FROM worker_singleton_owners WHERE workspace_id=a.workspace_id AND singleton_key='subjektiv:' || a.principal_id) ELSE a.runtime_id END,'worker_id',CASE WHEN a.principal_kind='subject' THEN (SELECT worker_id FROM worker_singleton_owners WHERE workspace_id=a.workspace_id AND singleton_key='subjektiv:' || a.principal_id) ELSE a.worker_id END,'status',json_extract(a.tracking_json,'$.status'),'case_state',t.workflow_state,'released',json(CASE WHEN EXISTS(SELECT 1 FROM ticket_assignment_work_releases r WHERE r.workspace_id=a.workspace_id AND r.assignment_id=a.assignment_id) THEN 'true' ELSE 'false' END)),'$.released',json('true'))
 FROM ticket_worker_assignments a JOIN typed_tickets t ON t.workspace_id=a.workspace_id AND t.ticket_id=a.ticket_id
 WHERE a.workspace_id=NEW.workspace_id AND a.assignment_id=NEW.previous_assignment_id AND NEW.previous_assignment_id IS NOT NEW.assignment_id;
 END;
CREATE TRIGGER notification_assignment_release AFTER INSERT ON ticket_assignment_work_releases BEGIN INSERT OR IGNORE INTO notification_sources(workspace_id,ticket_id,input_event_id,role,assignment_id,kind,actor,event_index,facts_json)
 SELECT NEW.workspace_id,(SELECT ticket_id FROM ticket_worker_assignments WHERE workspace_id=NEW.workspace_id AND assignment_id=NEW.assignment_id),'assignment-release:' || NEW.assignment_id,roles.role,COALESCE(a.assignment_id,''),'release',NULL,NULL,json_object('principal_kind',a.principal_kind,'principal_id',a.principal_id,'runtime_id',CASE WHEN a.principal_kind='subject' THEN (SELECT runtime_id FROM worker_singleton_owners WHERE workspace_id=a.workspace_id AND singleton_key='subjektiv:' || a.principal_id) ELSE a.runtime_id END,'worker_id',CASE WHEN a.principal_kind='subject' THEN (SELECT worker_id FROM worker_singleton_owners WHERE workspace_id=a.workspace_id AND singleton_key='subjektiv:' || a.principal_id) ELSE a.worker_id END,'status',json_extract(a.tracking_json,'$.status'),'case_state',t.workflow_state,'released',json(CASE WHEN EXISTS(SELECT 1 FROM ticket_assignment_work_releases r WHERE r.workspace_id=a.workspace_id AND r.assignment_id=a.assignment_id) THEN 'true' ELSE 'false' END))
 FROM (SELECT 'orchestrator' role UNION ALL SELECT 'worker') roles
 JOIN typed_tickets t ON t.workspace_id=NEW.workspace_id AND t.ticket_id=(SELECT ticket_id FROM ticket_worker_assignments WHERE workspace_id=NEW.workspace_id AND assignment_id=NEW.assignment_id)
 LEFT JOIN ticket_current_worker_assignments c ON c.workspace_id=t.workspace_id AND c.ticket_id=t.ticket_id AND c.role=roles.role
 LEFT JOIN ticket_worker_assignments a ON a.workspace_id=c.workspace_id AND a.assignment_id=c.assignment_id; END;
CREATE TRIGGER notification_content_input AFTER INSERT ON ticket_assignment_content_inputs BEGIN
 INSERT INTO notification_sources(workspace_id,ticket_id,input_event_id,role,assignment_id,kind,actor,event_index,facts_json)
 SELECT NEW.workspace_id,NEW.ticket_id,'ticket-edit:' || printf('%020d',NEW.input_sequence),a.role,a.assignment_id,NEW.kind,NEW.actor,NULL,json_set(json_object('principal_kind',a.principal_kind,'principal_id',a.principal_id,'runtime_id',CASE WHEN a.principal_kind='subject' THEN (SELECT runtime_id FROM worker_singleton_owners WHERE workspace_id=a.workspace_id AND singleton_key='subjektiv:' || a.principal_id) ELSE a.runtime_id END,'worker_id',CASE WHEN a.principal_kind='subject' THEN (SELECT worker_id FROM worker_singleton_owners WHERE workspace_id=a.workspace_id AND singleton_key='subjektiv:' || a.principal_id) ELSE a.worker_id END,'status',json_extract(a.tracking_json,'$.status'),'case_state',t.workflow_state,'released',json(CASE WHEN EXISTS(SELECT 1 FROM ticket_assignment_work_releases r WHERE r.workspace_id=a.workspace_id AND r.assignment_id=a.assignment_id) THEN 'true' ELSE 'false' END)),'$.content_change_id',NEW.source_change_id)
 FROM ticket_worker_assignments a JOIN typed_tickets t ON t.workspace_id=a.workspace_id AND t.ticket_id=a.ticket_id
 WHERE a.workspace_id=NEW.workspace_id AND a.assignment_id=NEW.assignment_id;
 END;
CREATE TRIGGER notification_unassigned_content AFTER INSERT ON typed_ticket_content_changes BEGIN INSERT OR IGNORE INTO notification_sources(workspace_id,ticket_id,input_event_id,role,assignment_id,kind,actor,event_index,facts_json)
 SELECT NEW.workspace_id,NEW.ticket_id,'ticket-content:' || NEW.change_id,roles.role,COALESCE(a.assignment_id,''),NEW.kind,NEW.actor,NULL,json_object('principal_kind',a.principal_kind,'principal_id',a.principal_id,'runtime_id',CASE WHEN a.principal_kind='subject' THEN (SELECT runtime_id FROM worker_singleton_owners WHERE workspace_id=a.workspace_id AND singleton_key='subjektiv:' || a.principal_id) ELSE a.runtime_id END,'worker_id',CASE WHEN a.principal_kind='subject' THEN (SELECT worker_id FROM worker_singleton_owners WHERE workspace_id=a.workspace_id AND singleton_key='subjektiv:' || a.principal_id) ELSE a.worker_id END,'status',json_extract(a.tracking_json,'$.status'),'case_state',t.workflow_state,'released',json(CASE WHEN EXISTS(SELECT 1 FROM ticket_assignment_work_releases r WHERE r.workspace_id=a.workspace_id AND r.assignment_id=a.assignment_id) THEN 'true' ELSE 'false' END))
 FROM (SELECT 'orchestrator' role UNION ALL SELECT 'worker') roles
 JOIN typed_tickets t ON t.workspace_id=NEW.workspace_id AND t.ticket_id=NEW.ticket_id
 LEFT JOIN ticket_current_worker_assignments c ON c.workspace_id=t.workspace_id AND c.ticket_id=t.ticket_id AND c.role=roles.role
 LEFT JOIN ticket_worker_assignments a ON a.workspace_id=c.workspace_id AND a.assignment_id=c.assignment_id WHERE a.assignment_id IS NULL; END;
CREATE TRIGGER notification_assignment_targets_no_update BEFORE update ON notification_assignment_targets BEGIN SELECT RAISE(ABORT,'Notification evidence is immutable'); END;
CREATE TRIGGER notification_assignment_targets_no_delete BEFORE delete ON notification_assignment_targets BEGIN SELECT RAISE(ABORT,'Notification evidence is immutable'); END;
CREATE TRIGGER notification_requests_no_update BEFORE update ON notification_requests BEGIN SELECT RAISE(ABORT,'Notification evidence is immutable'); END;
CREATE TRIGGER notification_requests_no_delete BEFORE delete ON notification_requests BEGIN SELECT RAISE(ABORT,'Notification evidence is immutable'); END;
CREATE TRIGGER notification_acknowledgements_no_update BEFORE update ON notification_acknowledgements BEGIN SELECT RAISE(ABORT,'Notification evidence is immutable'); END;
CREATE TRIGGER notification_acknowledgements_no_delete BEFORE delete ON notification_acknowledgements BEGIN SELECT RAISE(ABORT,'Notification evidence is immutable'); END;
CREATE TRIGGER notification_failures_no_update BEFORE update ON notification_failures BEGIN SELECT RAISE(ABORT,'Notification evidence is immutable'); END;
CREATE TRIGGER notification_failures_no_delete BEFORE delete ON notification_failures BEGIN SELECT RAISE(ABORT,'Notification evidence is immutable'); END;
CREATE TRIGGER notification_decisions_no_delete BEFORE DELETE ON notification_decisions BEGIN SELECT RAISE(ABORT,'Notification decision is retained'); END;
CREATE TRIGGER notification_decisions_identity_no_update BEFORE UPDATE OF source_sequence,workspace_id,delivery_id,disposition,reason,purpose ON notification_decisions BEGIN SELECT RAISE(ABORT,'Notification decision is immutable'); END;
CREATE TRIGGER mr_source_observations_no_update BEFORE UPDATE ON merge_request_source_observations BEGIN SELECT RAISE(ABORT,'Source observations are immutable'); END;
CREATE TRIGGER mr_source_observations_no_delete BEFORE DELETE ON merge_request_source_observations BEGIN SELECT RAISE(ABORT,'Source observations are immutable'); END;
CREATE TRIGGER implementation_delegations_no_update BEFORE UPDATE ON ticket_implementation_delegations BEGIN SELECT RAISE(ABORT,'Implementation delegation is immutable'); END;
CREATE TRIGGER implementation_delegations_no_delete BEFORE DELETE ON ticket_implementation_delegations BEGIN SELECT RAISE(ABORT,'Implementation delegation is immutable'); END;
CREATE TRIGGER implementation_results_no_update BEFORE UPDATE ON ticket_implementation_results BEGIN SELECT RAISE(ABORT,'Implementation results are immutable'); END;
CREATE TRIGGER implementation_results_no_delete BEFORE DELETE ON ticket_implementation_results BEGIN SELECT RAISE(ABORT,'Implementation results are immutable'); END;
CREATE TRIGGER notification_implementation_result AFTER INSERT ON ticket_implementation_results BEGIN
 INSERT INTO notification_sources(workspace_id,ticket_id,input_event_id,role,assignment_id,kind,actor,event_index,facts_json)
 SELECT NEW.workspace_id,NEW.ticket_id,'implementation-result:' || NEW.result_id,'orchestrator',COALESCE(a.assignment_id,''),'implementation_result','worker:' || NEW.runtime_id || '/' || NEW.worker_id,NULL,
 json_set(json_object('principal_kind',a.principal_kind,'principal_id',a.principal_id,'runtime_id',CASE WHEN a.principal_kind='subject' THEN (SELECT runtime_id FROM worker_singleton_owners WHERE workspace_id=a.workspace_id AND singleton_key='subjektiv:' || a.principal_id) ELSE a.runtime_id END,'worker_id',CASE WHEN a.principal_kind='subject' THEN (SELECT worker_id FROM worker_singleton_owners WHERE workspace_id=a.workspace_id AND singleton_key='subjektiv:' || a.principal_id) ELSE a.worker_id END,'status',json_extract(a.tracking_json,'$.status'),'case_state',t.workflow_state,'released',json(CASE WHEN EXISTS(SELECT 1 FROM ticket_assignment_work_releases r WHERE r.workspace_id=a.workspace_id AND r.assignment_id=a.assignment_id) THEN 'true' ELSE 'false' END)),'$.result_id',NEW.result_id,'$.merge_request_id',json_extract(NEW.request_json,'$.merge_request.merge_request_id'))
 FROM typed_tickets t
 LEFT JOIN ticket_current_worker_assignments c ON c.workspace_id=t.workspace_id AND c.ticket_id=t.ticket_id AND c.role='orchestrator'
 LEFT JOIN ticket_worker_assignments a ON a.workspace_id=c.workspace_id AND a.assignment_id=c.assignment_id
 WHERE t.workspace_id=NEW.workspace_id AND t.ticket_id=NEW.ticket_id;
 END;
CREATE TRIGGER notification_mr_event AFTER INSERT ON merge_request_thread_events BEGIN INSERT OR IGNORE INTO notification_sources(workspace_id,ticket_id,input_event_id,role,assignment_id,kind,actor,event_index,facts_json)
 SELECT NEW.workspace_id,r.ticket_id,'mr-event:' || NEW.merge_request_id || ':' || NEW.event_id,roles.role,
 CASE roles.role WHEN 'orchestrator' THEN COALESCE(a.assignment_id,'') ELSE CASE WHEN json_extract(owner.payload_json,'$.worker.worker_id') IS NOT NULL THEN owner.operation_id ELSE '' END END,
 'mr_' || NEW.kind,'worker:' || json_extract(NEW.payload_json,(CASE NEW.kind WHEN 'review_requested' THEN '$.requested_by' WHEN 'review' THEN '$.reviewer' WHEN 'review_revoked' THEN '$.revoked_by' WHEN 'merge' THEN '$.merged_by' WHEN 'comment' THEN '$.author' WHEN 'worker_assigned' THEN '$.assigned_by' END) || '.runtime_id') || '/' || json_extract(NEW.payload_json,(CASE NEW.kind WHEN 'review_requested' THEN '$.requested_by' WHEN 'review' THEN '$.reviewer' WHEN 'review_revoked' THEN '$.revoked_by' WHEN 'merge' THEN '$.merged_by' WHEN 'comment' THEN '$.author' WHEN 'worker_assigned' THEN '$.assigned_by' END) || '.worker_id'),NULL,json_set(CASE roles.role WHEN 'orchestrator' THEN json_object('principal_kind',a.principal_kind,'principal_id',a.principal_id,'runtime_id',CASE WHEN a.principal_kind='subject' THEN (SELECT runtime_id FROM worker_singleton_owners WHERE workspace_id=a.workspace_id AND singleton_key='subjektiv:' || a.principal_id) ELSE a.runtime_id END,'worker_id',CASE WHEN a.principal_kind='subject' THEN (SELECT worker_id FROM worker_singleton_owners WHERE workspace_id=a.workspace_id AND singleton_key='subjektiv:' || a.principal_id) ELSE a.worker_id END,'status',json_extract(a.tracking_json,'$.status'),'case_state',t.workflow_state,'released',json(CASE WHEN EXISTS(SELECT 1 FROM ticket_assignment_work_releases r WHERE r.workspace_id=a.workspace_id AND r.assignment_id=a.assignment_id) THEN 'true' ELSE 'false' END)) ELSE json_object('principal_kind','worker','runtime_id',json_extract(owner.payload_json,'$.worker.runtime_id'),'worker_id',json_extract(owner.payload_json,'$.worker.worker_id'),'case_state',t.workflow_state,'released',json('false')) END,'$.merge_request_id',NEW.merge_request_id)
 FROM merge_request_ticket_relations r JOIN typed_tickets t ON t.workspace_id=r.workspace_id AND t.ticket_id=r.ticket_id
 CROSS JOIN (SELECT 'orchestrator' role UNION ALL SELECT 'mr_worker') roles
 LEFT JOIN ticket_current_worker_assignments c ON c.workspace_id=t.workspace_id AND c.ticket_id=t.ticket_id AND c.role='orchestrator'
 LEFT JOIN ticket_worker_assignments a ON a.workspace_id=c.workspace_id AND a.assignment_id=c.assignment_id
 LEFT JOIN merge_request_thread_events owner ON owner.workspace_id=r.workspace_id AND owner.merge_request_id=r.merge_request_id AND owner.sequence=(SELECT MAX(e.sequence) FROM merge_request_thread_events e WHERE e.workspace_id=r.workspace_id AND e.merge_request_id=r.merge_request_id AND e.kind='worker_assigned')
 WHERE r.workspace_id=NEW.workspace_id AND r.merge_request_id=NEW.merge_request_id; END;
CREATE TRIGGER notification_mr_source AFTER INSERT ON merge_request_source_observations WHEN NEW.previous_subject_ref IS NOT NULL BEGIN INSERT OR IGNORE INTO notification_sources(workspace_id,ticket_id,input_event_id,role,assignment_id,kind,actor,event_index,facts_json)
 SELECT NEW.workspace_id,r.ticket_id,'mr-source:' || NEW.merge_request_id || ':' || NEW.sequence,roles.role,
 CASE roles.role WHEN 'orchestrator' THEN COALESCE(a.assignment_id,'') ELSE CASE WHEN json_extract(owner.payload_json,'$.worker.worker_id') IS NOT NULL THEN owner.operation_id ELSE '' END END,
 'mr_source_changed',NULL,NULL,json_set(CASE roles.role WHEN 'orchestrator' THEN json_object('principal_kind',a.principal_kind,'principal_id',a.principal_id,'runtime_id',CASE WHEN a.principal_kind='subject' THEN (SELECT runtime_id FROM worker_singleton_owners WHERE workspace_id=a.workspace_id AND singleton_key='subjektiv:' || a.principal_id) ELSE a.runtime_id END,'worker_id',CASE WHEN a.principal_kind='subject' THEN (SELECT worker_id FROM worker_singleton_owners WHERE workspace_id=a.workspace_id AND singleton_key='subjektiv:' || a.principal_id) ELSE a.worker_id END,'status',json_extract(a.tracking_json,'$.status'),'case_state',t.workflow_state,'released',json(CASE WHEN EXISTS(SELECT 1 FROM ticket_assignment_work_releases r WHERE r.workspace_id=a.workspace_id AND r.assignment_id=a.assignment_id) THEN 'true' ELSE 'false' END)) ELSE json_object('principal_kind','worker','runtime_id',json_extract(owner.payload_json,'$.worker.runtime_id'),'worker_id',json_extract(owner.payload_json,'$.worker.worker_id'),'case_state',t.workflow_state,'released',json('false')) END,'$.merge_request_id',NEW.merge_request_id)
 FROM merge_request_ticket_relations r JOIN typed_tickets t ON t.workspace_id=r.workspace_id AND t.ticket_id=r.ticket_id
 CROSS JOIN (SELECT 'orchestrator' role UNION ALL SELECT 'mr_worker') roles
 LEFT JOIN ticket_current_worker_assignments c ON c.workspace_id=t.workspace_id AND c.ticket_id=t.ticket_id AND c.role='orchestrator'
 LEFT JOIN ticket_worker_assignments a ON a.workspace_id=c.workspace_id AND a.assignment_id=c.assignment_id
 LEFT JOIN merge_request_thread_events owner ON owner.workspace_id=r.workspace_id AND owner.merge_request_id=r.merge_request_id AND owner.sequence=(SELECT MAX(e.sequence) FROM merge_request_thread_events e WHERE e.workspace_id=r.workspace_id AND e.merge_request_id=r.merge_request_id AND e.kind='worker_assigned')
 WHERE r.workspace_id=NEW.workspace_id AND r.merge_request_id=NEW.merge_request_id; END;
CREATE TRIGGER notification_job_source_guard BEFORE INSERT ON notification_sources WHEN NEW.role='backend_job' BEGIN
        SELECT CASE WHEN NOT EXISTS(SELECT 1 FROM backend_jobs j JOIN backend_job_attempts a USING(workspace_id,job_id)
        WHERE j.workspace_id=NEW.workspace_id AND j.job_id=json_extract(NEW.facts_json,'$.backend_job.job_id') AND a.attempt_id=json_extract(NEW.facts_json,'$.backend_job.attempt_id')
        AND j.state='completed' AND a.state='completed' AND a.attempt=j.current_attempt AND j.result_digest=json_extract(NEW.facts_json,'$.result_digest'))
        THEN RAISE(ABORT,'Job notification requires a committed current result') END;
        END;
CREATE TRIGGER notification_job_targets_no_update BEFORE UPDATE ON notification_job_targets BEGIN SELECT RAISE(ABORT,'Job notification target is immutable'); END;
CREATE TRIGGER notification_job_targets_no_delete BEFORE DELETE ON notification_job_targets BEGIN SELECT RAISE(ABORT,'Job notification target is immutable'); END;
CREATE TRIGGER notification_source_preparation_failures_no_update BEFORE UPDATE ON notification_source_preparation_failures BEGIN SELECT RAISE(ABORT,'Source preparation evidence is immutable'); END;
CREATE TRIGGER notification_source_preparation_failures_no_delete BEFORE DELETE ON notification_source_preparation_failures BEGIN SELECT RAISE(ABORT,'Source preparation evidence is immutable'); END;
CREATE INDEX notification_sources_assignment ON notification_sources(workspace_id,ticket_id,assignment_id,role,sequence);
CREATE INDEX notification_sources_unrouted ON notification_sources(workspace_id,sequence);
CREATE TRIGGER notification_sources_no_update BEFORE update ON notification_sources BEGIN SELECT RAISE(ABORT,'Notification evidence is immutable'); END;
CREATE TRIGGER notification_sources_no_delete BEFORE delete ON notification_sources BEGIN SELECT RAISE(ABORT,'Notification evidence is immutable'); END;
