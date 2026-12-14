-- Source facts commit with the domain write; only MR ownership uses an operation fence.
CREATE TABLE notification_sources (
 sequence INTEGER PRIMARY KEY AUTOINCREMENT,
 workspace_id TEXT NOT NULL, ticket_id TEXT NOT NULL, input_event_id TEXT NOT NULL,
 role TEXT NOT NULL, mr_owner_operation_id TEXT NOT NULL, kind TEXT NOT NULL,
 actor TEXT, event_index INTEGER, facts_json TEXT NOT NULL CHECK(json_valid(facts_json)),
 UNIQUE(workspace_id,ticket_id,input_event_id,role,mr_owner_operation_id),
 FOREIGN KEY(workspace_id,ticket_id) REFERENCES typed_tickets(workspace_id,ticket_id)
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
CREATE INDEX notification_sources_unrouted ON notification_sources(workspace_id,sequence);
CREATE INDEX notification_decisions_pending ON notification_decisions(workspace_id,disposition,last_offered,source_sequence);
CREATE INDEX notification_failures_delivery ON notification_failures(workspace_id,delivery_id,sequence);
