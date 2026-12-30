-- The body is SQLite UTF-8 text. BYTEA preserves its bytes even when it
-- contains U+0000, which PostgreSQL TEXT cannot represent.
CREATE TABLE yoi_catalog.typed_ticket_resources (
    workspace_id TEXT NOT NULL,
    ticket_id TEXT NOT NULL,
    resource_path TEXT NOT NULL,
    body BYTEA NOT NULL,
    media_type TEXT,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    PRIMARY KEY (workspace_id, ticket_id, resource_path),
    FOREIGN KEY (workspace_id, ticket_id)
        REFERENCES yoi_catalog.typed_tickets(workspace_id, ticket_id) ON DELETE CASCADE
);

-- These decisions are not current parent/related edges. Historical child and
-- previous-parent IDs need not still identify live Tickets.
CREATE TABLE yoi_catalog.ticket_objective_link_origins (
    workspace_id TEXT NOT NULL,
    objective_id TEXT NOT NULL,
    ticket_id TEXT NOT NULL,
    kind TEXT NOT NULL,
    created_at TEXT NOT NULL,
    decision TEXT NOT NULL CHECK (decision IN ('parent', 'related_multiple', 'related_existing_parent')),
    previous_parent_ticket_id TEXT,
    previous_parent_operation_key TEXT,
    PRIMARY KEY (workspace_id, objective_id, ticket_id, kind),
    FOREIGN KEY (workspace_id, objective_id)
        REFERENCES yoi_catalog.ticket_objective_origins(workspace_id, objective_id) ON DELETE RESTRICT
);

-- Legacy metadata and repository references, not typed_ticket_artifacts or a
-- grant to resolve/fetch the URI. Retain the original repository restriction.
CREATE TABLE yoi_catalog.artifacts (
    workspace_id TEXT NOT NULL REFERENCES yoi_catalog.workspaces(workspace_id) ON DELETE CASCADE,
    artifact_id TEXT NOT NULL,
    kind TEXT NOT NULL,
    uri TEXT NOT NULL,
    media_type TEXT,
    sha256 TEXT,
    size_bytes BIGINT,
    summary TEXT,
    created_at TEXT NOT NULL,
    created_by_kind TEXT NOT NULL,
    created_by_key TEXT NOT NULL,
    created_by_display TEXT NOT NULL,
    created_by_source_kind TEXT,
    created_by_source_key TEXT,
    ticket_id TEXT,
    objective_id TEXT,
    objective_ticket_id TEXT,
    event_id TEXT,
    worker_ref_kind TEXT,
    worker_ref_key TEXT,
    worker_display TEXT,
    repository_id TEXT,
    source_kind TEXT,
    source_reference TEXT,
    PRIMARY KEY (workspace_id, artifact_id),
    CHECK ((worker_ref_kind IS NULL) = (worker_ref_key IS NULL)),
    FOREIGN KEY (workspace_id, ticket_id)
        REFERENCES yoi_catalog.typed_tickets(workspace_id, ticket_id) ON DELETE CASCADE,
    FOREIGN KEY (workspace_id, objective_id)
        REFERENCES yoi_catalog.ticket_objective_origins(workspace_id, objective_id) ON DELETE RESTRICT,
    FOREIGN KEY (workspace_id, objective_ticket_id)
        REFERENCES yoi_catalog.typed_tickets(workspace_id, ticket_id) ON DELETE RESTRICT,
    FOREIGN KEY (workspace_id, repository_id)
        REFERENCES yoi_catalog.repositories(workspace_id, repository_id) ON DELETE RESTRICT
);
CREATE INDEX idx_artifacts_workspace_created ON yoi_catalog.artifacts(workspace_id, created_at DESC);
CREATE INDEX idx_artifacts_repository ON yoi_catalog.artifacts(workspace_id, repository_id);

-- Keep JSON spelling and order unchanged. Nothing in workdir recovery or
-- access resolution decodes these payloads. The parent is only a receipt.
CREATE TABLE yoi_catalog.workdir_create_legacy_ssh_archives (
    workspace_id TEXT NOT NULL,
    operation_id TEXT NOT NULL,
    operation_json TEXT NOT NULL CHECK (operation_json IS JSON),
    candidates_json TEXT NOT NULL CHECK (candidates_json IS JSON),
    PRIMARY KEY (workspace_id, operation_id),
    FOREIGN KEY (workspace_id, operation_id)
        REFERENCES yoi_catalog.workdir_create_operations(workspace_id, operation_id) ON DELETE CASCADE
);

CREATE FUNCTION yoi_catalog.reject_legacy_asset_history_rewrite() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    RAISE EXCEPTION 'Legacy asset history is immutable' USING ERRCODE = '23514';
END;
$$;
CREATE TRIGGER objective_link_origin_immutable BEFORE UPDATE OR DELETE OR TRUNCATE
    ON yoi_catalog.ticket_objective_link_origins
    FOR EACH STATEMENT EXECUTE FUNCTION yoi_catalog.reject_legacy_asset_history_rewrite();
CREATE TRIGGER workdir_ssh_archive_immutable BEFORE UPDATE OR TRUNCATE
    ON yoi_catalog.workdir_create_legacy_ssh_archives
    FOR EACH STATEMENT EXECUTE FUNCTION yoi_catalog.reject_legacy_asset_history_rewrite();

CREATE FUNCTION yoi_catalog.require_legacy_ssh_archive_receipt() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    PERFORM 1 FROM yoi_catalog.workdir_create_operations o
    WHERE (o.workspace_id, o.operation_id) = (NEW.workspace_id, NEW.operation_id)
      AND o.state = 'succeeded' AND o.failure IS NULL
      AND COALESCE(o.credential_id, o.credential_fingerprint, o.host_trust_id,
                   o.host_trust_fingerprint, o.repository_access_mode) IS NULL
    FOR NO KEY UPDATE;
    IF NOT FOUND OR EXISTS (
        SELECT 1 FROM yoi_catalog.workdir_create_credential_candidates c
        WHERE (c.workspace_id, c.operation_id) = (NEW.workspace_id, NEW.operation_id)
    ) THEN
        RAISE EXCEPTION 'Legacy SSH archive requires a completed nonauthorizing receipt' USING ERRCODE = '23514';
    END IF;
    RETURN NEW;
END;
$$;
CREATE TRIGGER workdir_ssh_archive_requires_receipt BEFORE INSERT
    ON yoi_catalog.workdir_create_legacy_ssh_archives
    FOR EACH ROW EXECUTE FUNCTION yoi_catalog.require_legacy_ssh_archive_receipt();

CREATE FUNCTION yoi_catalog.reject_archived_workdir_create_write() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    -- Candidate writes and archive registration serialize on the parent.
    IF TG_TABLE_NAME = 'workdir_create_credential_candidates' THEN
        PERFORM 1 FROM yoi_catalog.workdir_create_operations o
        WHERE (o.workspace_id, o.operation_id) = (NEW.workspace_id, NEW.operation_id)
        FOR NO KEY UPDATE;
    END IF;
    IF EXISTS (
        SELECT 1 FROM yoi_catalog.workdir_create_legacy_ssh_archives a
        WHERE (a.workspace_id, a.operation_id) = (NEW.workspace_id, NEW.operation_id)
    ) THEN
        RAISE EXCEPTION 'Archived Workdir create cannot authorize execution' USING ERRCODE = '23514';
    END IF;
    RETURN NEW;
END;
$$;
CREATE TRIGGER workdir_ssh_archive_blocks_transition BEFORE UPDATE
    ON yoi_catalog.workdir_create_operations
    FOR EACH ROW EXECUTE FUNCTION yoi_catalog.reject_archived_workdir_create_write();
CREATE TRIGGER workdir_ssh_archive_blocks_candidates BEFORE INSERT OR UPDATE
    ON yoi_catalog.workdir_create_credential_candidates
    FOR EACH ROW EXECUTE FUNCTION yoi_catalog.reject_archived_workdir_create_write();
