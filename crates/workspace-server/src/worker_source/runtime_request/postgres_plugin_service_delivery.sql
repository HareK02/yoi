-- Native delivery provenance and exact completion receipts; never synthesized
-- from SQLite invocation rows. The consumer lock precedes invocation/attempt.
CREATE TABLE plugin_service_delivery_attempts (
    workspace_id TEXT NOT NULL,
    consumer_id TEXT NOT NULL,
    event_id TEXT NOT NULL CHECK (event_id COLLATE "C" ~ '^[0-9a-f]{32}$'),
    attempt INTEGER NOT NULL CHECK (attempt > 0),
    invocation_id TEXT NOT NULL,
    lease_digest BYTEA NOT NULL CHECK (octet_length(lease_digest) = 32),
    completion_fingerprint BYTEA CHECK (octet_length(completion_fingerprint) = 32),
    -- Record the effective result (not just the requested one) with the
    -- completion fingerprint. A known rejection is not an unknown effect.
    disposition TEXT CHECK (disposition IN ('ack','retry_after','reject','indeterminate')),
    CHECK ((completion_fingerprint IS NULL) = (disposition IS NULL)),
    -- A successor can only reconcile an uncertain stop, not assume the
    -- delivery lease. Keep both proof identities for exact replay and audit.
    completion_lease_digest BYTEA CHECK (completion_lease_digest IS NULL OR
        (octet_length(completion_lease_digest) = 32 AND completion_fingerprint IS NOT NULL
            AND completion_lease_digest <> lease_digest AND disposition = 'indeterminate')),
    PRIMARY KEY (workspace_id, consumer_id, event_id, attempt),
    -- Complete names the event and lease but carries no separate attempt proof.
    UNIQUE (workspace_id, consumer_id, event_id, lease_digest),
    FOREIGN KEY (workspace_id, consumer_id) REFERENCES plugin_service_consumers ON DELETE CASCADE,
    FOREIGN KEY (workspace_id, invocation_id) REFERENCES plugin_invocations ON DELETE CASCADE
);

CREATE FUNCTION plugin_service_delivery_attempt_guard() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF TG_OP = 'DELETE' THEN
        IF EXISTS (SELECT 1 FROM workspaces WHERE workspace_id=OLD.workspace_id) THEN
            RAISE check_violation USING MESSAGE = 'Service attempt receipt must be retained';
        END IF;
        RETURN OLD;
    END IF;
    IF ROW(NEW.workspace_id,NEW.consumer_id,NEW.event_id,NEW.attempt,NEW.invocation_id,NEW.lease_digest)
       IS DISTINCT FROM ROW(OLD.workspace_id,OLD.consumer_id,OLD.event_id,OLD.attempt,OLD.invocation_id,OLD.lease_digest)
       OR OLD.completion_fingerprint IS NOT NULL OR NEW.completion_fingerprint IS NULL THEN
        RAISE check_violation USING MESSAGE = 'Service attempt receipt is immutable';
    END IF;
    RETURN NEW;
END $$;
CREATE TRIGGER plugin_service_delivery_attempt_guard BEFORE UPDATE OR DELETE ON plugin_service_delivery_attempts
    FOR EACH ROW EXECUTE FUNCTION plugin_service_delivery_attempt_guard();

-- Called only while holding the corresponding invocation lock.
CREATE FUNCTION plugin_service_has_uncertain_effect(w text, inv text) RETURNS boolean LANGUAGE sql VOLATILE AS $$
    SELECT EXISTS(SELECT 1 FROM plugin_effect_receipts WHERE workspace_id=w AND invocation_id=inv
        AND (state IN ('pending','expired') OR error_json::json->>'effect'='indeterminate'));
$$;
