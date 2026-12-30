-- v19: retained SQLite delivery evidence, never a PG queue or send authority.
-- Follow the old FK owners. SQLite explicitly purges children before their
-- parents; cascades here let an authorized ledger erase remove the same graph.
-- A saved target may outlive its Worker or binding; neither is an FK parent.
CREATE TABLE yoi_catalog.legacy_notification_requests (
    workspace_id TEXT NOT NULL,
    delivery_id TEXT NOT NULL,
    content TEXT NOT NULL,
    target_json TEXT NOT NULL CHECK (target_json::json IS NOT NULL),
    PRIMARY KEY (workspace_id, delivery_id),
    FOREIGN KEY (workspace_id, delivery_id)
        REFERENCES yoi_catalog.notification_decisions (workspace_id, delivery_id) ON DELETE CASCADE
);

CREATE TABLE yoi_catalog.legacy_notification_acknowledgements (
    workspace_id TEXT NOT NULL,
    delivery_id TEXT NOT NULL,
    target_json TEXT NOT NULL CHECK (target_json::json IS NOT NULL),
    PRIMARY KEY (workspace_id, delivery_id),
    FOREIGN KEY (workspace_id, delivery_id)
        REFERENCES yoi_catalog.legacy_notification_requests (workspace_id, delivery_id) ON DELETE CASCADE
);

CREATE TABLE yoi_catalog.legacy_notification_job_targets (
    workspace_id TEXT NOT NULL,
    delivery_id TEXT NOT NULL,
    target_json TEXT NOT NULL CHECK (target_json::json IS NOT NULL),
    PRIMARY KEY (workspace_id, delivery_id),
    FOREIGN KEY (workspace_id, delivery_id)
        REFERENCES yoi_catalog.legacy_notification_requests (workspace_id, delivery_id) ON DELETE CASCADE
);

-- Delivery failure can precede a request; preparation failure can precede
-- even a decision. Neither of these records implies a terminal disposition.
-- The importer restores each identity's SQLite watermark with ALTER SEQUENCE
-- RESTART in its data transaction. Never derive it from MAX of retained rows.
CREATE TABLE yoi_catalog.legacy_notification_failures (
    sequence BIGINT GENERATED ALWAYS AS IDENTITY (CACHE 1) PRIMARY KEY,
    workspace_id TEXT NOT NULL,
    delivery_id TEXT NOT NULL,
    code TEXT NOT NULL,
    recorded_at TEXT NOT NULL,
    FOREIGN KEY (workspace_id, delivery_id)
        REFERENCES yoi_catalog.notification_decisions (workspace_id, delivery_id) ON DELETE CASCADE
);
CREATE INDEX legacy_notification_failures_delivery
    ON yoi_catalog.legacy_notification_failures (workspace_id, delivery_id, sequence);

-- A source offer stores the last scheduling observation, not a receipt or
-- an AUTOINCREMENT value. Preserve it independently of decision.last_offered.
CREATE TABLE yoi_catalog.legacy_notification_source_offers (
    source_sequence BIGINT PRIMARY KEY
        REFERENCES yoi_catalog.notification_sources (sequence) ON DELETE CASCADE,
    last_offered BIGINT NOT NULL CHECK (last_offered > 0)
);

CREATE TABLE yoi_catalog.legacy_notification_source_preparation_failures (
    sequence BIGINT GENERATED ALWAYS AS IDENTITY (CACHE 1) PRIMARY KEY,
    source_sequence BIGINT NOT NULL
        REFERENCES yoi_catalog.notification_sources (sequence) ON DELETE CASCADE,
    code TEXT NOT NULL,
    recorded_at TEXT NOT NULL
);
CREATE INDEX legacy_notification_preparation_failures_source
    ON yoi_catalog.legacy_notification_source_preparation_failures (source_sequence, sequence);

-- Freeze the imported snapshot, including the former mutable offer clock.
-- No trigger queues work or generates history on INSERT. DELETE is left
-- available for erasure through the owners above.
CREATE FUNCTION yoi_catalog.reject_legacy_notification_history_rewrite()
RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    RAISE EXCEPTION 'Legacy notification history is immutable' USING ERRCODE = '23514';
END;
$$;
CREATE TRIGGER legacy_notification_history_immutable BEFORE UPDATE OR TRUNCATE
    ON yoi_catalog.legacy_notification_requests
    FOR EACH STATEMENT EXECUTE FUNCTION yoi_catalog.reject_legacy_notification_history_rewrite();
CREATE TRIGGER legacy_notification_history_immutable BEFORE UPDATE OR TRUNCATE
    ON yoi_catalog.legacy_notification_acknowledgements
    FOR EACH STATEMENT EXECUTE FUNCTION yoi_catalog.reject_legacy_notification_history_rewrite();
CREATE TRIGGER legacy_notification_history_immutable BEFORE UPDATE OR TRUNCATE
    ON yoi_catalog.legacy_notification_job_targets
    FOR EACH STATEMENT EXECUTE FUNCTION yoi_catalog.reject_legacy_notification_history_rewrite();
CREATE TRIGGER legacy_notification_history_immutable BEFORE UPDATE OR TRUNCATE
    ON yoi_catalog.legacy_notification_failures
    FOR EACH STATEMENT EXECUTE FUNCTION yoi_catalog.reject_legacy_notification_history_rewrite();
CREATE TRIGGER legacy_notification_history_immutable BEFORE UPDATE OR TRUNCATE
    ON yoi_catalog.legacy_notification_source_offers
    FOR EACH STATEMENT EXECUTE FUNCTION yoi_catalog.reject_legacy_notification_history_rewrite();
CREATE TRIGGER legacy_notification_history_immutable BEFORE UPDATE OR TRUNCATE
    ON yoi_catalog.legacy_notification_source_preparation_failures
    FOR EACH STATEMENT EXECUTE FUNCTION yoi_catalog.reject_legacy_notification_history_rewrite();
