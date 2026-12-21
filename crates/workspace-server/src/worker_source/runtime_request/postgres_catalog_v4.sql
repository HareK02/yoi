-- Comment operation keys are looked up across the Workspace, including keys
-- retained by other event kinds. Those other operations can be Ticket-local,
-- so this index must not impose a new Workspace-wide uniqueness rule on them.
CREATE INDEX typed_ticket_event_operation_keys
    ON typed_ticket_event_attributes USING hash (value) WHERE key='operation_key';

-- Case operation keys are not length-limited. Keep the full key but do not
-- place its bytes in a B-tree tuple. Hash exclusion rechecks exact composite
-- equality, so collisions neither alias different receipts nor reject them.
CREATE TYPE ticket_case_receipt_key AS (
    workspace_id TEXT COLLATE "C",
    ticket_id TEXT COLLATE "C",
    operation_key TEXT COLLATE "C"
);
ALTER TABLE typed_ticket_case_history
    DROP CONSTRAINT typed_ticket_case_history_pkey,
    DROP CONSTRAINT typed_ticket_case_history_workspace_id_ticket_id_ordinal_key,
    ADD PRIMARY KEY (workspace_id,ticket_id,ordinal),
    ADD CONSTRAINT typed_ticket_case_history_exact_operation
        EXCLUDE USING hash ((ROW(workspace_id,ticket_id,operation_key)::ticket_case_receipt_key) WITH =);

-- A conversation receipt is the post's original input and stable author, not
-- the mutable event body. These attributes are also the membership projection.
CREATE FUNCTION reject_conversation_attribute_update() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    RAISE EXCEPTION 'Conversation post input and stable author are immutable';
END;
$$;
CREATE TRIGGER typed_ticket_conversation_attributes_immutable
    BEFORE UPDATE ON typed_ticket_event_attributes FOR EACH ROW
    WHEN (OLD.key IN ('conversation_comment_input', 'conversation_author')
       OR NEW.key IN ('conversation_comment_input', 'conversation_author'))
    EXECUTE FUNCTION reject_conversation_attribute_update();

-- Retained notification source facts and their decisions. This slice only
-- records conversation_user; it does not run the Subject/Worker dispatcher.
CREATE TABLE notification_sources (
    sequence BIGINT GENERATED ALWAYS AS IDENTITY (CACHE 1) PRIMARY KEY,
    workspace_id TEXT NOT NULL,
    ticket_id TEXT NOT NULL,
    input_event_id TEXT NOT NULL,
    role TEXT NOT NULL,
    mr_owner_operation_id TEXT NOT NULL,
    kind TEXT NOT NULL,
    actor TEXT,
    event_index BIGINT,
    facts_json TEXT NOT NULL CHECK (jsonb_typeof(facts_json::jsonb) = 'object'),
    UNIQUE (workspace_id, ticket_id, input_event_id, role, mr_owner_operation_id),
    FOREIGN KEY (workspace_id, ticket_id) REFERENCES typed_tickets
);
CREATE INDEX notification_sources_unrouted ON notification_sources(workspace_id, sequence);
CREATE TABLE notification_decisions (
    source_sequence BIGINT PRIMARY KEY REFERENCES notification_sources(sequence),
    workspace_id TEXT NOT NULL,
    delivery_id TEXT NOT NULL,
    disposition TEXT NOT NULL CHECK (disposition IN ('deliver', 'suppress', 'defer')),
    reason TEXT NOT NULL,
    purpose TEXT NOT NULL,
    last_offered BIGINT NOT NULL DEFAULT 0,
    UNIQUE (workspace_id, delivery_id)
);
CREATE INDEX notification_decisions_pending
    ON notification_decisions(workspace_id, disposition, last_offered, source_sequence);

CREATE TABLE user_notifications (
    id BIGINT GENERATED ALWAYS AS IDENTITY (CACHE 1) PRIMARY KEY,
    workspace_id TEXT NOT NULL REFERENCES workspaces ON DELETE CASCADE,
    account_id TEXT NOT NULL,
    source_domain TEXT NOT NULL,
    source_event_id TEXT NOT NULL,
    target_json TEXT NOT NULL CHECK (jsonb_typeof(target_json::jsonb) = 'object'),
    at TEXT NOT NULL,
    read_at TEXT,
    UNIQUE (workspace_id, account_id, source_domain, source_event_id)
);
CREATE INDEX user_notifications_recipient ON user_notifications(workspace_id, account_id, id);
CREATE TABLE user_notification_changes (
    sequence BIGINT GENERATED ALWAYS AS IDENTITY (CACHE 1) PRIMARY KEY,
    notification_id BIGINT NOT NULL REFERENCES user_notifications(id) ON DELETE CASCADE,
    workspace_id TEXT NOT NULL,
    account_id TEXT NOT NULL
);
CREATE INDEX user_notification_changes_recipient ON user_notification_changes(workspace_id, account_id, sequence);

CREATE FUNCTION append_user_notification_change() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    -- Take this lock before allocating a cursor; changes in one Workspace
    -- must not commit out of cursor order (including future read receipts).
    PERFORM pg_advisory_xact_lock(hashtextextended(NEW.workspace_id, 6073457817536718164));
    INSERT INTO user_notification_changes(notification_id, workspace_id, account_id)
    VALUES (NEW.id, NEW.workspace_id, NEW.account_id);
    RETURN NEW;
END;
$$;
CREATE TRIGGER user_notification_created AFTER INSERT ON user_notifications
    FOR EACH ROW EXECUTE FUNCTION append_user_notification_change();
CREATE TRIGGER user_notification_read_changed AFTER UPDATE OF read_at ON user_notifications
    FOR EACH ROW WHEN (OLD.read_at IS NULL AND NEW.read_at IS NOT NULL)
    EXECUTE FUNCTION append_user_notification_change();

CREATE FUNCTION reject_user_notification_identity_update() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    RAISE EXCEPTION 'immutable personal notification identity/read receipt';
END;
$$;
CREATE TRIGGER user_notification_identity_immutable BEFORE UPDATE ON user_notifications
    FOR EACH ROW WHEN (
        (NEW.id, NEW.workspace_id, NEW.account_id, NEW.source_domain, NEW.source_event_id, NEW.target_json, NEW.at)
        IS DISTINCT FROM
        (OLD.id, OLD.workspace_id, OLD.account_id, OLD.source_domain, OLD.source_event_id, OLD.target_json, OLD.at)
        OR (OLD.read_at IS NOT NULL AND NEW.read_at IS DISTINCT FROM OLD.read_at)
    ) EXECUTE FUNCTION reject_user_notification_identity_update();

-- The changed outbox fact references this immutable edit audit, not a
-- mutable post or a copy of its text.
CREATE TABLE typed_ticket_content_changes (
    change_id TEXT PRIMARY KEY,
    workspace_id TEXT NOT NULL,
    ticket_id TEXT NOT NULL,
    kind TEXT NOT NULL CHECK (kind IN ('content_edit', 'comment_edit')),
    actor TEXT,
    at TEXT NOT NULL,
    title_changed BOOLEAN NOT NULL,
    body_changed BOOLEAN NOT NULL,
    targets_changed BOOLEAN NOT NULL,
    source_event_ref TEXT,
    FOREIGN KEY (workspace_id, ticket_id) REFERENCES typed_tickets ON DELETE CASCADE,
    CHECK (body_changed = (source_event_ref IS NOT NULL)),
    CHECK (title_changed OR body_changed OR targets_changed),
    CHECK (kind <> 'comment_edit' OR (body_changed AND NOT title_changed AND NOT targets_changed))
);
CREATE TRIGGER typed_ticket_content_change_immutable
    BEFORE UPDATE ON typed_ticket_content_changes FOR EACH ROW
    EXECUTE FUNCTION reject_conversation_attribute_update();
