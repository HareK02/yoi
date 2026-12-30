-- v23. Historical import and live admission deliberately use separate paths.
CREATE TABLE plugin_invocations (
    workspace_id TEXT NOT NULL CHECK (octet_length(workspace_id) BETWEEN 1 AND 512)
        REFERENCES workspaces(workspace_id) ON DELETE CASCADE,
    invocation_id TEXT NOT NULL CHECK (octet_length(invocation_id) BETWEEN 1 AND 512),
    plan_id TEXT NOT NULL,
    plan_fingerprint TEXT NOT NULL CHECK (plan_fingerprint COLLATE "C" ~ '^sha256:[0-9a-f]{64}$'),
    installation_id TEXT NOT NULL CHECK (octet_length(installation_id) BETWEEN 1 AND 512),
    runtime_id TEXT NOT NULL CHECK (octet_length(runtime_id) BETWEEN 1 AND 512),
    worker_id TEXT NOT NULL CHECK (octet_length(worker_id) BETWEEN 1 AND 512),
    execution_json TEXT NOT NULL CHECK (json_typeof(execution_json::json) = 'object' AND octet_length(execution_json) <= 16384),
    consumer_key TEXT NOT NULL CHECK (json_typeof(consumer_key::json) = 'array' AND octet_length(consumer_key) <= 8192),
    -- JSON escaping can exceed a btree index entry's byte limit. Index the
    -- digest; the owner checks the original key before accepting any replay.
    consumer_key_digest BYTEA NOT NULL,
    consumer_json TEXT NOT NULL CHECK (json_typeof(consumer_json::json) = 'object' AND octet_length(consumer_json) <= 16384),
    created_at_ms BIGINT NOT NULL CHECK (created_at_ms >= 0),
    expires_at_ms BIGINT NOT NULL CHECK (expires_at_ms > created_at_ms),
    cancelled BOOLEAN NOT NULL DEFAULT FALSE,
    expired BOOLEAN NOT NULL DEFAULT FALSE,
    PRIMARY KEY (workspace_id, invocation_id),
    UNIQUE (workspace_id, runtime_id, worker_id, installation_id, consumer_key_digest),
    FOREIGN KEY (workspace_id, plan_id) REFERENCES plugin_execution_plans(workspace_id, plan_id),
    FOREIGN KEY (workspace_id, installation_id) REFERENCES plugin_installations(workspace_id, installation_id)
);
CREATE INDEX plugin_invocation_expiry ON plugin_invocations(workspace_id, expires_at_ms) WHERE NOT expired;

CREATE FUNCTION plugin_invocation_guard() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF TG_OP = 'INSERT' THEN
        NEW.consumer_key_digest := sha256(convert_to(NEW.consumer_key, 'UTF8'));
        RETURN NEW;
    END IF;
    IF TG_OP = 'DELETE' THEN
        IF EXISTS (SELECT 1 FROM workspaces WHERE workspace_id = OLD.workspace_id) THEN
            RAISE EXCEPTION 'Plugin invocation tombstone must be retained';
        END IF;
        RETURN OLD;
    END IF;
    IF (to_jsonb(NEW) - 'cancelled' - 'expired') IS DISTINCT FROM
       (to_jsonb(OLD) - 'cancelled' - 'expired') OR
       (OLD.cancelled AND NOT NEW.cancelled) OR (OLD.expired AND NOT NEW.expired) THEN
        RAISE EXCEPTION 'Plugin invocation identity and terminal flags are immutable';
    END IF;
    RETURN NEW;
END $$;
CREATE TRIGGER plugin_invocation_guard BEFORE INSERT OR UPDATE OR DELETE ON plugin_invocations
    FOR EACH ROW EXECUTE FUNCTION plugin_invocation_guard();

CREATE TABLE plugin_effect_receipts (
    workspace_id TEXT NOT NULL,
    invocation_id TEXT NOT NULL,
    effect_key TEXT NOT NULL CHECK (octet_length(effect_key) BETWEEN 1 AND 128),
    fingerprint TEXT NOT NULL CHECK (fingerprint COLLATE "C" ~ '^sha256:[0-9a-f]{64}$'),
    admitted_at_ms BIGINT NOT NULL CHECK (admitted_at_ms >= 0),
    state TEXT NOT NULL CHECK (state IN ('pending', 'completed', 'expired')),
    -- Offline intake carries the saved result but never admits live dispatch.
    native_admission BOOLEAN NOT NULL DEFAULT FALSE,
    response_status INTEGER CHECK (response_status BETWEEN 100 AND 599),
    response_headers TEXT CHECK (CASE WHEN json_typeof(response_headers::json) = 'array'
        THEN json_array_length(response_headers::json) <= 128 AND octet_length(response_headers) <= 65536
        ELSE response_headers IS NULL END),
    response_body BYTEA CHECK (octet_length(response_body) <= 1048576),
    error_json TEXT CHECK (json_typeof(error_json::json) = 'object' AND octet_length(error_json) <= 4096),
    CHECK (
        (state = 'pending' AND response_status IS NULL AND response_headers IS NULL AND response_body IS NULL
            AND COALESCE(error_json::json->>'code', '') = 'indeterminate'
            AND COALESCE(error_json::json->>'effect', '') = 'indeterminate') OR
        (state = 'completed' AND ((response_status IS NOT NULL AND response_headers IS NOT NULL
            AND response_body IS NOT NULL AND error_json IS NULL) OR (response_status IS NULL
            AND response_headers IS NULL AND response_body IS NULL AND error_json IS NOT NULL))) OR
        (state = 'expired' AND response_status IS NULL AND response_headers IS NULL
            AND response_body IS NULL AND error_json IS NULL)
    ),
    PRIMARY KEY (workspace_id, invocation_id, effect_key),
    FOREIGN KEY (workspace_id, invocation_id) REFERENCES plugin_invocations(workspace_id, invocation_id) ON DELETE CASCADE
);

-- The validated archive may insert terminal rows. Only the live owner may
-- insert pending admissions; it locks the invocation and checks its state.
CREATE FUNCTION plugin_effect_receipt_guard() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF TG_OP = 'DELETE' THEN
        IF EXISTS (SELECT 1 FROM workspaces WHERE workspace_id = OLD.workspace_id) THEN
            RAISE EXCEPTION 'Plugin effect tombstone must be retained';
        END IF;
        RETURN OLD;
    END IF;
    IF ROW(NEW.workspace_id, NEW.invocation_id, NEW.effect_key, NEW.fingerprint, NEW.admitted_at_ms, NEW.native_admission)
       IS DISTINCT FROM ROW(OLD.workspace_id, OLD.invocation_id, OLD.effect_key, OLD.fingerprint, OLD.admitted_at_ms, OLD.native_admission)
       OR NOT ((OLD.state = 'pending' AND NEW.state = 'completed' AND OLD.native_admission) OR
          (OLD.state IN ('pending', 'completed') AND NEW.state = 'expired' AND EXISTS (
             SELECT 1 FROM plugin_invocations WHERE workspace_id = OLD.workspace_id
                 AND invocation_id = OLD.invocation_id AND expired))) THEN
        RAISE EXCEPTION 'Plugin effect receipt is immutable';
    END IF;
    RETURN NEW;
END $$;
CREATE TRIGGER plugin_effect_receipt_guard BEFORE UPDATE OR DELETE ON plugin_effect_receipts
    FOR EACH ROW EXECUTE FUNCTION plugin_effect_receipt_guard();
