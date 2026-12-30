-- Additive owner schema; register after the Ticket outbox and Plugin plan/catalog.
-- These are invoker-rights storage primitives, not principal authorization.
CREATE TABLE plugin_service_consumers (
    workspace_id TEXT NOT NULL REFERENCES workspaces(workspace_id) ON DELETE CASCADE,
    consumer_id TEXT NOT NULL,
    runtime_id TEXT NOT NULL,
    worker_id TEXT NOT NULL,
    installation_id TEXT NOT NULL,
    plan_id TEXT NOT NULL,
    service_name TEXT NOT NULL,
    subscriptions_json TEXT NOT NULL CHECK (jsonb_typeof(subscriptions_json::jsonb) = 'array'
        AND jsonb_array_length(subscriptions_json::jsonb) BETWEEN 1 AND 2),
    cursor BIGINT NOT NULL CHECK (cursor >= 0),
    drain_through BIGINT NOT NULL DEFAULT 0 CHECK (drain_through >= 0),
    lease_token TEXT,
    lease_until_ms BIGINT NOT NULL DEFAULT 0,
    pause_reason TEXT CHECK (pause_reason IN ('rejected','attempts_exhausted','queue_full','retention_gap','indeterminate','authorization')),
    -- The undisclosed pre-delivery stop is not an invocation or Worker receipt.
    blocked_event_id TEXT,
    blocked_sequence BIGINT,
    current_sequence BIGINT,
    current_event_id TEXT,
    invocation_id TEXT,
    -- Native ordinals never rewind within an event. Resume starts a new
    -- five-attempt budget without reusing any past receipt identity.
    attempt INTEGER NOT NULL DEFAULT 0 CHECK (attempt >= 0),
    retry_base INTEGER NOT NULL DEFAULT 0 CHECK (retry_base >= 0 AND attempt - retry_base BETWEEN 0 AND 5),
    next_attempt_ms BIGINT NOT NULL DEFAULT 0,
    last_ack_event_id TEXT,
    last_outcome_json TEXT,
    PRIMARY KEY (workspace_id, consumer_id),
    UNIQUE (workspace_id, runtime_id, worker_id, installation_id, plan_id, service_name),
    FOREIGN KEY (workspace_id, plan_id) REFERENCES plugin_execution_plans(workspace_id, plan_id),
    FOREIGN KEY (workspace_id, installation_id) REFERENCES plugin_installations(workspace_id, installation_id),
    CHECK ((current_sequence IS NULL AND current_event_id IS NULL AND invocation_id IS NULL)
        OR (current_sequence IS NOT NULL AND current_event_id IS NOT NULL)),
    CHECK ((blocked_event_id IS NULL AND blocked_sequence IS NULL)
        OR (blocked_event_id IS NOT NULL AND blocked_sequence IS NOT NULL AND blocked_sequence > cursor
            AND pause_reason IS NOT NULL AND pause_reason IN ('authorization','queue_full','indeterminate')
            AND current_event_id IS NULL))
);

CREATE TABLE plugin_service_retention (
    workspace_id TEXT PRIMARY KEY REFERENCES workspaces(workspace_id) ON DELETE CASCADE,
    removed_through BIGINT NOT NULL CHECK (removed_through >= 0)
);

CREATE TABLE plugin_service_released_proofs (
    workspace_id TEXT NOT NULL,
    consumer_id TEXT NOT NULL,
    lease_token TEXT NOT NULL CHECK (octet_length(lease_token) BETWEEN 1 AND 512),
    released_at_ms BIGINT NOT NULL,
    -- Keep SQLite's rowid ordering for retained proofs. Current release locks
    -- the consumer before allocating; within a consumer this is append order.
    release_sequence BIGINT GENERATED ALWAYS AS IDENTITY (CACHE 1) UNIQUE,
    PRIMARY KEY (workspace_id, consumer_id, lease_token),
    FOREIGN KEY (workspace_id, consumer_id) REFERENCES plugin_service_consumers(workspace_id, consumer_id) ON DELETE CASCADE
);

CREATE TABLE plugin_service_recovery_audit (
    workspace_id TEXT NOT NULL REFERENCES workspaces(workspace_id) ON DELETE CASCADE,
    operation_key TEXT NOT NULL CHECK (octet_length(operation_key) BETWEEN 1 AND 128),
    consumer_id TEXT NOT NULL,
    fingerprint TEXT NOT NULL,
    actor TEXT NOT NULL,
    reason TEXT NOT NULL CHECK (octet_length(reason) BETWEEN 1 AND 1024),
    action_json TEXT NOT NULL CHECK (json_typeof(action_json::json) IS NOT NULL),
    at_ms BIGINT NOT NULL,
    PRIMARY KEY (workspace_id, operation_key),
    FOREIGN KEY (workspace_id, consumer_id) REFERENCES plugin_service_consumers(workspace_id, consumer_id)
);

CREATE FUNCTION plugin_service_guard_consumer() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF ROW(NEW.workspace_id, NEW.consumer_id, NEW.runtime_id, NEW.worker_id, NEW.installation_id,
           NEW.plan_id, NEW.service_name, NEW.subscriptions_json) IS DISTINCT FROM
       ROW(OLD.workspace_id, OLD.consumer_id, OLD.runtime_id, OLD.worker_id, OLD.installation_id,
           OLD.plan_id, OLD.service_name, OLD.subscriptions_json) OR NEW.cursor < OLD.cursor THEN
        RAISE check_violation USING MESSAGE = 'Service consumer identity and cursor are protected';
    END IF;
    RETURN NEW;
END;
$$;
CREATE TRIGGER plugin_service_guard_consumer BEFORE UPDATE ON plugin_service_consumers
    FOR EACH ROW EXECUTE FUNCTION plugin_service_guard_consumer();

CREATE FUNCTION plugin_service_guard_retention() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF TG_OP = 'UPDATE' THEN
        IF NEW.workspace_id = OLD.workspace_id AND NEW.removed_through >= OLD.removed_through THEN
            RETURN NEW;
        END IF;
    ELSIF NOT EXISTS (SELECT 1 FROM workspaces w WHERE w.workspace_id = OLD.workspace_id) THEN
        RETURN OLD;
    END IF;
    RAISE check_violation USING MESSAGE = 'Service retention floor must not rewind';
END;
$$;
CREATE TRIGGER plugin_service_guard_retention BEFORE UPDATE OR DELETE ON plugin_service_retention
    FOR EACH ROW EXECUTE FUNCTION plugin_service_guard_retention();

CREATE FUNCTION plugin_service_guard_proof() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF TG_OP = 'UPDATE' OR EXISTS (SELECT 1 FROM plugin_service_consumers c
        WHERE (c.workspace_id, c.consumer_id) = (OLD.workspace_id, OLD.consumer_id)) THEN
        RAISE check_violation USING MESSAGE = 'Service release proof must be retained';
    END IF;
    RETURN OLD;
END;
$$;
CREATE TRIGGER plugin_service_guard_proof BEFORE UPDATE OR DELETE ON plugin_service_released_proofs
    FOR EACH ROW EXECUTE FUNCTION plugin_service_guard_proof();

CREATE FUNCTION plugin_service_guard_recovery() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF TG_OP = 'UPDATE' OR EXISTS (SELECT 1 FROM workspaces w WHERE w.workspace_id = OLD.workspace_id) THEN
        RAISE check_violation USING MESSAGE = 'Service recovery audit must be retained';
    END IF;
    RETURN OLD;
END;
$$;
CREATE TRIGGER plugin_service_guard_recovery BEFORE UPDATE OR DELETE ON plugin_service_recovery_audit
    FOR EACH ROW EXECUTE FUNCTION plugin_service_guard_recovery();

-- Ticket producers take this exact Workspace lock before allocating a sequence.
-- Acquire/recover/prune take it before a consumer lock; release only takes the
-- consumer row. Future staging must lock domain authority first, then follow
-- the same order. Use READ COMMITTED so a waiter sees a preceding commit.
CREATE FUNCTION plugin_service_lock_outbox(w text) RETURNS void LANGUAGE sql AS $$
    SELECT pg_advisory_xact_lock(hashtextextended(w, 6073457817536718164));
$$;

CREATE FUNCTION plugin_service_floor(w text) RETURNS bigint LANGUAGE sql STABLE AS $$
    SELECT COALESCE((SELECT removed_through FROM plugin_service_retention WHERE workspace_id = w), 0);
$$;

CREATE FUNCTION plugin_service_tail(w text) RETURNS bigint LANGUAGE sql STABLE AS $$
    SELECT GREATEST(plugin_service_floor(w), (SELECT MAX(sequence) FROM typed_ticket_service_outbox WHERE workspace_id = w));
$$;

CREATE FUNCTION plugin_service_now_ms() RETURNS bigint LANGUAGE sql VOLATILE AS $$
    SELECT floor(extract(epoch FROM clock_timestamp()) * 1000)::bigint;
$$;

-- Called only after transaction-local live Worker/plan/entry authority. No
-- product PG service principal currently provides that scope.
CREATE FUNCTION plugin_service_acquire(w text, r text, worker text, inst text, plan text,
    svc text, subscriptions text) RETURNS TABLE (consumer_id text, lease_token text) LANGUAGE plpgsql AS $$
DECLARE
    c plugin_service_consumers;
    token text := gen_random_uuid()::text;
    now_ms bigint;
    kinds jsonb := subscriptions::jsonb;
BEGIN
    IF svc IS NULL OR octet_length(svc) NOT BETWEEN 1 AND 512 OR svc ~ '[[:cntrl:]]'
       OR kinds IS NULL OR jsonb_typeof(kinds) <> 'array' THEN
        RAISE SQLSTATE 'YS400' USING MESSAGE = 'Invalid Service subscription';
    END IF;
    IF jsonb_array_length(kinds) NOT BETWEEN 1 AND 2
       OR EXISTS (SELECT 1 FROM jsonb_array_elements(kinds) k WHERE k NOT IN ('"changed"', '"deleted"'))
       OR (jsonb_array_length(kinds) = 2 AND kinds->0 = kinds->1) THEN
        RAISE SQLSTATE 'YS400' USING MESSAGE = 'Invalid Service subscription';
    END IF;
    PERFORM plugin_service_lock_outbox(w);
    SELECT pc.* INTO c FROM plugin_service_consumers pc
      WHERE (pc.workspace_id, pc.runtime_id, pc.worker_id, pc.installation_id, pc.plan_id, pc.service_name)
          = (w, r, worker, inst, plan, svc) FOR UPDATE;
    now_ms := plugin_service_now_ms();
    IF FOUND THEN
        IF c.subscriptions_json::jsonb <> kinds OR (c.lease_token IS NOT NULL AND c.lease_until_ms > now_ms) THEN
            RAISE SQLSTATE 'YS409' USING MESSAGE = 'Service subscription or current lease conflicts';
        END IF;
        UPDATE plugin_service_consumers pc SET lease_token = token, lease_until_ms = now_ms + 60000
          WHERE pc.workspace_id = w AND pc.consumer_id = c.consumer_id;
    ELSE
        IF (SELECT count(*) FROM plugin_service_consumers pc WHERE pc.workspace_id = w) >= 1024 THEN
            RAISE SQLSTATE 'YS429' USING MESSAGE = 'Service consumer quota';
        END IF;
        c.consumer_id := gen_random_uuid()::text;
        INSERT INTO plugin_service_consumers (workspace_id, consumer_id, runtime_id, worker_id, installation_id,
            plan_id, service_name, subscriptions_json, cursor, lease_token, lease_until_ms)
          VALUES (w, c.consumer_id, r, worker, inst, plan, svc, subscriptions, plugin_service_tail(w), token, now_ms + 60000);
    END IF;
    RETURN QUERY SELECT c.consumer_id, token;
END;
$$;

-- Must be combined with live authority, in the same transaction as the effect.
CREATE FUNCTION plugin_service_fence(w text, id text, token text) RETURNS plugin_service_consumers LANGUAGE plpgsql AS $$
DECLARE c plugin_service_consumers;
BEGIN
    SELECT pc.* INTO c FROM plugin_service_consumers pc WHERE pc.workspace_id = w AND pc.consumer_id = id FOR UPDATE;
    IF NOT FOUND THEN
        RAISE SQLSTATE 'YS404' USING MESSAGE = 'Service consumer missing';
    END IF;
    IF token IS NULL OR c.lease_token IS DISTINCT FROM token OR c.lease_until_ms <= plugin_service_now_ms() THEN
        RAISE SQLSTATE 'YS409' USING MESSAGE = 'Service lease is not current';
    END IF;
    RETURN c;
END;
$$;

-- The adapter supplies identity from the verified signed Worker request, never
-- from an operation body. Recheck its exact binding before even replaying a
-- release. Cleanup does not re-admit revoked Plugin grants or require a live lease.
CREATE FUNCTION plugin_service_release(w text, id text, token text, runtime text, worker text,
    verified_binding text) RETURNS void LANGUAGE plpgsql AS $$
DECLARE c plugin_service_consumers;
BEGIN
    PERFORM 1 FROM workspaces ws JOIN workspace_runtime_bindings b USING (workspace_id)
      WHERE ws.workspace_id = w AND ws.state = 'active' AND b.runtime_id = runtime
        AND b.binding_id = verified_binding AND b.revoked_at IS NULL AND b.authentication_mode = 'workspace_identity'
        AND NOT EXISTS (SELECT 1 FROM legacy_workspace_runtime_bindings l
            WHERE l.workspace_id = w AND l.runtime_id = runtime AND NOT l.reauthorized)
      FOR SHARE OF ws, b;
    IF NOT FOUND THEN
        RAISE SQLSTATE 'YS403' USING MESSAGE = 'Service release binding is not current';
    END IF;
    SELECT pc.* INTO c FROM plugin_service_consumers pc WHERE pc.workspace_id = w AND pc.consumer_id = id FOR UPDATE;
    IF NOT FOUND THEN
        RAISE SQLSTATE 'YS404' USING MESSAGE = 'Service consumer missing';
    END IF;
    IF ROW(c.runtime_id, c.worker_id) IS DISTINCT FROM ROW(runtime, worker) THEN
        RAISE SQLSTATE 'YS403' USING MESSAGE = 'Service release owner mismatch';
    END IF;
    IF EXISTS (SELECT 1 FROM plugin_service_released_proofs p
               WHERE p.workspace_id = w AND p.consumer_id = id AND p.lease_token = token) THEN
        RETURN;
    END IF;
    IF token IS NULL OR c.lease_token IS DISTINCT FROM token THEN
        RAISE SQLSTATE 'YS409' USING MESSAGE = 'Service release proof is not current or recorded';
    END IF;
    UPDATE plugin_service_consumers pc SET lease_token = NULL, lease_until_ms = 0
      WHERE pc.workspace_id = w AND pc.consumer_id = id;
    INSERT INTO plugin_service_released_proofs (workspace_id, consumer_id, lease_token, released_at_ms)
      VALUES (w, id, token, plugin_service_now_ms());
END;
$$;

-- No hole through a younger event, including when timestamps arrive out of
-- sequence. The removal watermark survives removal of the last source row.
CREATE FUNCTION plugin_service_prune(w text, through_sequence bigint) RETURNS bigint LANGUAGE plpgsql AS $$
DECLARE cutoff timestamptz;
DECLARE removed bigint;
DECLARE affected bigint;
BEGIN
    PERFORM plugin_service_lock_outbox(w);
    -- A fixed 30 x 24 hours, independent of transaction/session timezone.
    cutoff := clock_timestamp() - interval '720 hours';
    SELECT MAX(sequence) INTO removed FROM typed_ticket_service_outbox
      WHERE workspace_id = w AND sequence <= through_sequence AND occurred_at::timestamptz < cutoff;
    IF removed IS NULL THEN
        RETURN 0;
    END IF;
    IF EXISTS (SELECT 1 FROM typed_ticket_service_outbox
        WHERE workspace_id = w AND sequence <= removed AND occurred_at::timestamptz >= cutoff) THEN
        RAISE SQLSTATE 'YS409' USING MESSAGE = 'Service retention would create a hole';
    END IF;
    DELETE FROM typed_ticket_service_outbox WHERE workspace_id = w AND sequence <= removed;
    GET DIAGNOSTICS affected = ROW_COUNT;
    INSERT INTO plugin_service_retention VALUES (w, removed) ON CONFLICT (workspace_id)
      DO UPDATE SET removed_through = GREATEST(plugin_service_retention.removed_through, EXCLUDED.removed_through);
    RETURN affected;
END;
$$;

CREATE FUNCTION plugin_service_queue(w text, after_cursor bigint, kinds jsonb)
RETURNS TABLE (sequence bigint, event_id text) LANGUAGE sql STABLE AS $$
    SELECT o.sequence, o.event_id FROM typed_ticket_service_outbox o
      WHERE o.workspace_id = w AND o.sequence > after_cursor AND kinds ? o.event_type
      ORDER BY o.sequence LIMIT 257;
$$;

-- A staged delivery must take the outbox lock, fence the current consumer, then
-- check these bounds before using the next head. No successful check discloses it.
CREATE FUNCTION plugin_service_backpressure(c plugin_service_consumers) RETURNS text LANGUAGE sql STABLE AS $$
    SELECT CASE WHEN c.cursor < plugin_service_floor(c.workspace_id) THEN 'retention_gap'
        WHEN c.cursor >= c.drain_through AND (SELECT count(*) FROM plugin_service_queue(
            c.workspace_id, c.cursor, c.subscriptions_json::jsonb)) >= 256 THEN 'queue_full'
        ELSE NULL END;
$$;

-- The caller holds current Workspace management authority. A workspace-wide
-- operation key intentionally conflicts across consumers. Replay precedes the
-- mutable pause/lease CAS, but never the route's authority check.
CREATE FUNCTION plugin_service_recover(w text, id text, expected text, action text, key text,
    fp text, actor_id text, reason_text text) RETURNS void LANGUAGE plpgsql AS $$
DECLARE c plugin_service_consumers;
DECLARE saved text;
DECLARE action_json jsonb := action::jsonb;
DECLARE kind text := action_json->>'kind';
DECLARE skip_event text := action_json->>'event_id';
DECLARE new_cursor bigint;
DECLARE new_drain bigint;
DECLARE now_ms bigint;
DECLARE inv record;
DECLARE restart_budget boolean := false;
DECLARE keep_head boolean := false;
BEGIN
    PERFORM plugin_service_lock_outbox(w);
    SELECT a.fingerprint INTO saved FROM plugin_service_recovery_audit a WHERE a.workspace_id = w AND a.operation_key = key;
    IF FOUND THEN
        IF saved IS DISTINCT FROM fp THEN
            RAISE SQLSTATE 'YS409' USING MESSAGE = 'Service recovery operation key conflicts';
        END IF;
        RETURN;
    END IF;
    SELECT pc.* INTO c FROM plugin_service_consumers pc WHERE pc.workspace_id = w AND pc.consumer_id = id FOR UPDATE;
    IF NOT FOUND THEN
        RAISE SQLSTATE 'YS404' USING MESSAGE = 'Service consumer missing';
    END IF;
    now_ms := plugin_service_now_ms();
    IF expected IS NULL OR c.pause_reason IS DISTINCT FROM expected
       OR (c.lease_token IS NOT NULL AND c.lease_until_ms > now_ms) THEN
        RAISE SQLSTATE 'YS409' USING MESSAGE = 'Service recovery pause or lease conflicts';
    END IF;
    CASE kind
    WHEN 'resume' THEN
        IF expected IN ('retention_gap', 'indeterminate') OR c.cursor < plugin_service_floor(w) THEN
            RAISE SQLSTATE 'YS409' USING MESSAGE = 'Service requires explicit abandonment or a different recovery';
        END IF;
        IF expected = 'attempts_exhausted' OR c.current_event_id IS NOT NULL OR c.invocation_id IS NOT NULL THEN
            -- Only a matching, committed native disposition can start another
            -- budget. Neither a pause nor an imported outcome proves completion.
            IF c.attempt > 2147483642
               OR NOT EXISTS (SELECT 1 FROM plugin_service_delivery_attempts a
                   WHERE (a.workspace_id,a.consumer_id,a.event_id,a.attempt,a.invocation_id)
                     = (w,id,c.current_event_id,c.attempt,c.invocation_id)
                     AND a.completion_fingerprint IS NOT NULL
                     AND CASE expected
                         WHEN 'attempts_exhausted' THEN a.disposition='retry_after'
                            AND c.attempt - c.retry_base = 5
                         WHEN 'rejected' THEN a.disposition='reject'
                         WHEN 'queue_full' THEN a.disposition='retry_after'
                            OR (a.disposition='reject' AND c.attempt=c.retry_base)
                         WHEN 'authorization' THEN a.disposition='retry_after'
                            OR (a.disposition='reject' AND c.attempt=c.retry_base)
                         ELSE false END)
               OR NOT COALESCE((SELECT (q.sequence,q.event_id) = (c.current_sequence,c.current_event_id)
                   FROM plugin_service_queue(w,c.cursor,c.subscriptions_json::jsonb) q
                   ORDER BY q.sequence LIMIT 1), false) THEN
                RAISE SQLSTATE 'YS503' USING MESSAGE = 'Service invocation disposition unavailable';
            END IF;
            -- Consumer then invocation, the same fence as nested effects.
            SELECT i.* INTO inv FROM plugin_invocations i
              WHERE i.workspace_id=w AND i.invocation_id=c.invocation_id AND i.plan_id=c.plan_id
                AND i.installation_id=c.installation_id AND i.runtime_id=c.runtime_id AND i.worker_id=c.worker_id
              FOR UPDATE;
            IF NOT FOUND OR inv.cancelled OR inv.expired OR inv.expires_at_ms <= plugin_service_now_ms()
               OR plugin_service_has_uncertain_effect(w, c.invocation_id) THEN
                RAISE SQLSTATE 'YS503' USING MESSAGE = 'Service invocation disposition unavailable';
            END IF;
            restart_budget := true;
        END IF;
        -- A resumable stop and capacity pressure can coexist. An audited
        -- Resume can drain the bounded backlog, but cannot authorize a Ticket
        -- or bypass Poll's live checks on each delivery.
        new_drain := CASE WHEN expected = 'queue_full' OR plugin_service_backpressure(c) = 'queue_full'
            THEN plugin_service_tail(w) ELSE c.drain_through END;
    WHEN 'skip' THEN
        IF skip_event IS NOT NULL AND c.current_event_id = skip_event THEN
            new_cursor := c.current_sequence;
        ELSIF c.blocked_event_id = skip_event THEN
            -- Poll retained the exact head under the outbox/consumer fence.
            -- If it has since been pruned, a later Poll still detects any gap
            -- beyond this event; never jump to a newly exposed head here.
            new_cursor := c.blocked_sequence;
        END IF;
        IF new_cursor IS NULL OR new_cursor <= c.cursor THEN
            RAISE SQLSTATE 'YS409' USING MESSAGE = 'Service recovery must name the exact blocked event';
        END IF;
    WHEN 'accept_gap' THEN
        new_cursor := plugin_service_floor(w);
        -- Another consumer can prune while this one is already paused.
        -- Accept only the lost prefix, not a disposition of a retained head.
        keep_head := COALESCE(c.current_sequence,c.blocked_sequence,c.cursor) > new_cursor;
        IF new_cursor <= c.cursor
           OR (NOT keep_head AND expected NOT IN ('retention_gap','queue_full','authorization')) THEN
            RAISE SQLSTATE 'YS409' USING MESSAGE = 'Service has no matching retention gap';
        END IF;
    ELSE
        RAISE SQLSTATE 'YS400' USING MESSAGE = 'Invalid Service recovery action';
    END CASE;
    INSERT INTO plugin_service_recovery_audit (workspace_id, operation_key, consumer_id, fingerprint, actor, reason, action_json, at_ms)
      VALUES (w, key, id, fp, actor_id, reason_text, action, now_ms);
    IF kind = 'resume' THEN
        UPDATE plugin_service_consumers SET pause_reason = NULL, blocked_event_id = NULL, blocked_sequence = NULL,
            attempt = CASE WHEN restart_budget THEN c.attempt ELSE 0 END,
            retry_base = CASE WHEN restart_budget THEN c.attempt ELSE 0 END,
            next_attempt_ms = 0, drain_through = new_drain
          WHERE workspace_id = w AND consumer_id = id;
    ELSIF kind = 'accept_gap' AND keep_head THEN
        -- Clear only the gap stop. Any independent stop on the retained head
        -- still needs its own disposition; keep all delivery/retry evidence.
        UPDATE plugin_service_consumers SET cursor = new_cursor,
            pause_reason = CASE WHEN expected = 'retention_gap' THEN NULL ELSE c.pause_reason END
          WHERE workspace_id = w AND consumer_id = id;
    ELSE
        UPDATE plugin_service_consumers SET cursor = new_cursor, pause_reason = NULL, current_sequence = NULL,
            current_event_id = NULL, blocked_event_id = NULL, blocked_sequence = NULL, invocation_id = NULL,
            attempt = 0, retry_base = 0, next_attempt_ms = 0
          WHERE workspace_id = w AND consumer_id = id;
    END IF;
END;
$$;
