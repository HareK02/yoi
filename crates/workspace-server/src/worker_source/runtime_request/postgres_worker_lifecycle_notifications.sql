-- The original Job guard is unchanged. The only additional Ticket-less source
-- is a Runtime terminal fact. Its identity is independent of scan progress.
ALTER TABLE yoi_catalog.notification_sources DROP CONSTRAINT notification_source_job_ticket;
ALTER TABLE yoi_catalog.notification_sources ADD CONSTRAINT notification_source_job_ticket
    CHECK ((ticket_id IS NULL) = (role IN ('backend_job', 'worker_lifecycle')));
CREATE UNIQUE INDEX notification_worker_lifecycle_identity
    ON yoi_catalog.notification_sources(workspace_id, input_event_id)
    WHERE role = 'worker_lifecycle';

CREATE TABLE yoi_catalog.worker_lifecycle_scan_offers (
    workspace_id TEXT NOT NULL,
    grant_id TEXT NOT NULL,
    last_offered BIGINT NOT NULL CHECK (last_offered >= 0),
    -- A new offer has no checkpoint yet; validate JSON only when present.
    run_cursor_json TEXT CHECK (run_cursor_json IS NULL OR run_cursor_json::json IS NOT NULL),
    stop_after TEXT,
    PRIMARY KEY (workspace_id, grant_id),
    FOREIGN KEY (workspace_id, grant_id)
        REFERENCES yoi_catalog.worker_control_grants (workspace_id, grant_id) ON DELETE CASCADE
);

-- A prepared request is immutable and pinned to the exact Worker and Runtime
-- binding generation. Rechecking authority does not amend a prepared request.
-- A revoked binding/removed Worker may still own an unresolved acceptance;
-- neither is a foreign-key parent of this ledger.
CREATE TABLE yoi_catalog.worker_lifecycle_notification_requests (
    workspace_id TEXT NOT NULL,
    delivery_id TEXT NOT NULL,
    content TEXT NOT NULL CHECK (octet_length(content) BETWEEN 1 AND 8192),
    target_json TEXT NOT NULL CHECK (json_typeof(target_json::json) = 'object'),
    PRIMARY KEY (workspace_id, delivery_id),
    FOREIGN KEY (workspace_id, delivery_id)
        REFERENCES yoi_catalog.notification_decisions (workspace_id, delivery_id) ON DELETE CASCADE
);
CREATE TABLE yoi_catalog.worker_lifecycle_notification_acknowledgements (
    workspace_id TEXT NOT NULL,
    delivery_id TEXT NOT NULL,
    -- NULL for an original saved acknowledgement or normal send response.
    -- An offline recovered ack records the exact retained ledger checked.
    accepted_session_id TEXT,
    accepted_segment_id TEXT,
    CHECK ((accepted_session_id IS NULL) = (accepted_segment_id IS NULL)),
    PRIMARY KEY (workspace_id, delivery_id),
    FOREIGN KEY (workspace_id, delivery_id)
        REFERENCES yoi_catalog.worker_lifecycle_notification_requests (workspace_id, delivery_id) ON DELETE CASCADE
);
