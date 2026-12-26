-- Requires the canonical MR tables from postgres_catalog_v3.sql. Keep lifecycle
-- as TEXT under the existing name used by the Ticket projection. The catalog
-- tracks schema versions; there is no separate SQLite-style MR schema marker.
CREATE FUNCTION merge_request_lifecycle_valid(lifecycle_text TEXT) RETURNS BOOLEAN
LANGUAGE plpgsql IMMUTABLE STRICT AS $$
DECLARE
    lifecycle_json JSON := lifecycle_text::json;
    phase TEXT;
    fields TEXT[];
    detail JSON;
BEGIN
    IF json_typeof(lifecycle_json) <> 'object' THEN
        RETURN FALSE;
    END IF;

    -- JSON (not JSONB) retains duplicate keys. Compare exact key lists so
    -- unknown, missing, and repeated keys are not silently normalized away.
    fields := ARRAY(SELECT key FROM json_object_keys(lifecycle_json) AS keys(key)
                    ORDER BY key COLLATE "C");
    phase := lifecycle_json->>'kind';
    CASE phase
        WHEN 'implementation' THEN
            RETURN fields = ARRAY['kind'];
        WHEN 'integration' THEN
            RETURN fields = ARRAY['kind','started_by']
                AND COALESCE(json_typeof(lifecycle_json->'started_by') = 'string', FALSE);
        WHEN 'completed' THEN
            IF fields <> ARRAY['completion','kind'] THEN RETURN FALSE; END IF;
            detail := lifecycle_json->'completion';
        WHEN 'canceled' THEN
            IF fields <> ARRAY['from','kind'] THEN RETURN FALSE; END IF;
            detail := lifecycle_json->'from';
        ELSE
            RETURN FALSE;
    END CASE;

    IF json_typeof(detail) IS DISTINCT FROM 'object' THEN
        RETURN FALSE;
    END IF;
    fields := ARRAY(SELECT key FROM json_object_keys(detail) AS keys(key)
                    ORDER BY key COLLATE "C");
    IF phase = 'completed' THEN
        RETURN CASE detail->>'kind'
            WHEN 'published' THEN fields = ARRAY['kind','merge_event_id','started_by']
                AND COALESCE(json_typeof(detail->'started_by') = 'string', FALSE)
                AND COALESCE(json_typeof(detail->'merge_event_id') = 'string', FALSE)
            WHEN 'legacy' THEN fields = ARRAY['kind']
                OR (fields = ARRAY['kind','merge_event_id']
                    AND COALESCE(json_typeof(detail->'merge_event_id') IN ('string','null'), FALSE))
            ELSE FALSE END;
    END IF;
    RETURN CASE detail->>'kind'
        WHEN 'implementation' THEN fields = ARRAY['kind']
        WHEN 'integration' THEN fields = ARRAY['kind','started_by']
            AND COALESCE(json_typeof(detail->'started_by') = 'string', FALSE)
        WHEN 'legacy' THEN fields = ARRAY['kind']
        ELSE FALSE END;
END;
$$;
ALTER TABLE merge_requests ADD CONSTRAINT merge_requests_lifecycle_valid
    CHECK (merge_request_lifecycle_valid(lifecycle));

CREATE FUNCTION enforce_merge_request_lifecycle() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE
    next_state JSON := NEW.lifecycle::json;
    prior_state JSON;
    started_by TEXT;
BEGIN
    IF TG_OP = 'UPDATE' THEN
        -- Compare stored text, not normalized JSON; terminal states cannot be rewritten.
        IF NEW.lifecycle COLLATE "C" IS DISTINCT FROM OLD.lifecycle COLLATE "C" THEN
            prior_state := OLD.lifecycle::json;
            IF NOT COALESCE(
                (prior_state->>'kind' = 'implementation' AND (
                    next_state->>'kind' = 'integration' OR
                    (next_state->>'kind' = 'canceled' AND next_state#>>'{from,kind}' = 'implementation'))) OR
                (prior_state->>'kind' = 'integration' AND (
                    (next_state->>'kind' = 'completed' AND next_state#>>'{completion,kind}' = 'published'
                        AND (next_state#>>'{completion,started_by}') COLLATE "C" = (prior_state->>'started_by') COLLATE "C") OR
                    (next_state->>'kind' = 'canceled' AND next_state#>>'{from,kind}' = 'integration'
                        AND (next_state#>>'{from,started_by}') COLLATE "C" = (prior_state->>'started_by') COLLATE "C"))), FALSE) THEN
                RAISE EXCEPTION 'invalid lifecycle transition' USING ERRCODE = '23514';
            END IF;
        END IF;
    END IF;

    started_by := COALESCE(next_state->>'started_by', next_state#>>'{completion,started_by}',
                          next_state#>>'{from,started_by}');
    IF started_by IS NOT NULL AND NOT EXISTS (
        SELECT 1 FROM merge_request_thread_events e
        WHERE e.workspace_id = NEW.workspace_id AND e.merge_request_id = NEW.merge_request_id
          AND e.event_id = started_by AND e.kind = 'review'
          -- SQLite json_extract uses the first occurrence of a member. Keep
          -- values as JSON and convert only the first decision string to text.
          -- Even json_each unescapes strings during parsing. Shield actual NUL
          -- escapes (not literal backslash-u0000) in this lookup only: U+0001
          -- cannot match either ASCII label, and the retained payload is unchanged.
          AND CASE WHEN json_typeof(e.payload_json::json) = 'object' THEN (
              SELECT CASE WHEN json_typeof(value) = 'string' THEN value #>> '{}' END
              FROM json_each(regexp_replace(
                  e.payload_json COLLATE "C", $pattern$(?<!\\)((?:\\\\)*)\\u0000$pattern$,
                  $replacement$\1\\u0001$replacement$, 'g')::json)
                  WITH ORDINALITY AS d(key,value,ordinal)
              WHERE key COLLATE "C" = 'decision' ORDER BY ordinal LIMIT 1
          ) END COLLATE "C" = 'approve'
    ) THEN
        RAISE EXCEPTION 'lifecycle requires retained evidence' USING ERRCODE = '23514';
    END IF;
    IF next_state#>>'{completion,kind}' = 'published' AND NOT EXISTS (
        SELECT 1 FROM merge_request_thread_events m JOIN merge_request_thread_events r
            ON r.workspace_id = m.workspace_id AND r.merge_request_id = m.merge_request_id
        WHERE m.workspace_id = NEW.workspace_id AND m.merge_request_id = NEW.merge_request_id
          AND m.event_id = next_state#>>'{completion,merge_event_id}' AND m.kind = 'merge'
          AND r.event_id = started_by AND r.sequence < m.sequence
    ) THEN
        RAISE EXCEPTION 'lifecycle requires retained evidence' USING ERRCODE = '23514';
    END IF;
    RETURN NEW;
END;
$$;
CREATE TRIGGER merge_request_lifecycle_guard BEFORE INSERT OR UPDATE OF lifecycle ON merge_requests
    FOR EACH ROW EXECUTE FUNCTION enforce_merge_request_lifecycle();

CREATE TABLE merge_request_reviewer_child_sessions (
    workspace_id TEXT NOT NULL,
    child_session_id TEXT NOT NULL,
    parent_runtime_id TEXT NOT NULL,
    parent_worker_id TEXT NOT NULL,
    reviewer_profile TEXT NOT NULL,
    registered_at TEXT NOT NULL,
    status TEXT NOT NULL CHECK (status IN ('active','consumed')),
    PRIMARY KEY (workspace_id, child_session_id)
);
CREATE TABLE merge_request_review_grants (
    workspace_id TEXT NOT NULL,
    merge_request_id TEXT COLLATE "C" NOT NULL,
    request_event_id TEXT NOT NULL,
    subject_ref TEXT NOT NULL,
    reviewer_runtime_id TEXT NOT NULL,
    reviewer_worker_id TEXT NOT NULL,
    capability_token TEXT PRIMARY KEY,
    issued_at TEXT NOT NULL,
    consumed_at TEXT,
    revoked_at TEXT,
    status TEXT NOT NULL CHECK (status IN ('issued','consumed','revoked')),
    FOREIGN KEY (workspace_id, merge_request_id, request_event_id)
        REFERENCES merge_request_thread_events (workspace_id, merge_request_id, event_id) ON DELETE CASCADE
);

-- SQLite v17 receipts are read-only evidence, not active reservations. Keep
-- the original payload text and a signed copy of the SQLite rowid for the
-- history API's ORDER BY rowid DESC LIMIT 100. T-1094 owns loading that data.
CREATE TABLE merge_request_publications (
    workspace_id TEXT NOT NULL,
    operation_id TEXT NOT NULL,
    merge_request_id TEXT COLLATE "C" NOT NULL,
    repository_id TEXT NOT NULL,
    target TEXT NOT NULL,
    approval_event_id TEXT NOT NULL,
    confirmed INTEGER NOT NULL CHECK (confirmed IN (0,1)),
    payload_json TEXT NOT NULL CHECK (json_typeof(payload_json::json) IS NOT NULL),
    legacy_rowid BIGINT NOT NULL UNIQUE,
    PRIMARY KEY (workspace_id, operation_id),
    FOREIGN KEY (workspace_id, merge_request_id) REFERENCES merge_requests (workspace_id, merge_request_id)
);
CREATE INDEX merge_request_publications_history
    ON merge_request_publications (workspace_id, merge_request_id, legacy_rowid DESC);
CREATE FUNCTION reject_merge_request_publication_mutation() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF TG_OP IN ('DELETE','TRUNCATE') THEN
        RAISE EXCEPTION 'publication evidence is retained' USING ERRCODE = '23514';
    END IF;
    RAISE EXCEPTION 'publication history is read-only' USING ERRCODE = '23514';
END;
$$;
CREATE TRIGGER merge_request_publication_history_read_only
    BEFORE INSERT OR UPDATE OR DELETE ON merge_request_publications
    FOR EACH ROW EXECUTE FUNCTION reject_merge_request_publication_mutation();
CREATE TRIGGER merge_request_publication_history_no_truncate
    BEFORE TRUNCATE ON merge_request_publications
    FOR EACH STATEMENT EXECUTE FUNCTION reject_merge_request_publication_mutation();

CREATE TABLE merge_request_source_observations (
    sequence BIGINT GENERATED ALWAYS AS IDENTITY (CACHE 1) PRIMARY KEY,
    workspace_id TEXT NOT NULL,
    merge_request_id TEXT COLLATE "C" NOT NULL,
    subject_ref TEXT NOT NULL,
    previous_subject_ref TEXT,
    observed_at TEXT NOT NULL,
    FOREIGN KEY (workspace_id, merge_request_id) REFERENCES merge_requests (workspace_id, merge_request_id)
);
CREATE INDEX mr_source_observation_latest
    ON merge_request_source_observations (workspace_id, merge_request_id, sequence);
CREATE FUNCTION reject_merge_request_source_observation_mutation() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    RAISE EXCEPTION 'Source observations are immutable' USING ERRCODE = '23514';
END;
$$;
CREATE TRIGGER mr_source_observations_immutable
    BEFORE UPDATE OR DELETE ON merge_request_source_observations
    FOR EACH ROW EXECUTE FUNCTION reject_merge_request_source_observation_mutation();
CREATE TRIGGER mr_source_observations_no_truncate
    BEFORE TRUNCATE ON merge_request_source_observations
    FOR EACH STATEMENT EXECUTE FUNCTION reject_merge_request_source_observation_mutation();
