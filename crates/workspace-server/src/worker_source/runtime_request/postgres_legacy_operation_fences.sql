-- A retained candidate names an exact key version, not the current key or
-- permission to use it. Restrict both endpoints: deleting a Workdir operation
-- must not cascade away its active protection before reconciliation.
CREATE TABLE workdir_create_credential_retentions (
    workspace_id TEXT NOT NULL,
    operation_id TEXT NOT NULL,
    ordinal BIGINT NOT NULL,
    credential_id TEXT NOT NULL,
    credential_fingerprint TEXT NOT NULL,
    credential_operation_id TEXT NOT NULL,
    private_key_purpose TEXT GENERATED ALWAYS AS ('private_key'::TEXT) STORED,
    PRIMARY KEY (workspace_id, operation_id, ordinal),
    CONSTRAINT retained_ssh_candidate FOREIGN KEY (workspace_id, operation_id, ordinal, credential_id, credential_fingerprint)
        REFERENCES workdir_create_credential_candidates(
            workspace_id, operation_id, ordinal, credential_id, credential_fingerprint
        ) ON DELETE RESTRICT,
    CONSTRAINT retained_ssh_key_version FOREIGN KEY (workspace_id, credential_id, credential_operation_id, credential_fingerprint)
        REFERENCES repository_ssh_credential_keys(
            workspace_id, credential_id, operation_id, public_key_fingerprint
        ) ON DELETE RESTRICT,
    CONSTRAINT retained_ssh_private_key FOREIGN KEY (workspace_id, credential_id, credential_operation_id, private_key_purpose)
        REFERENCES server_secret_objects(workspace_id, secret_id, operation_id, purpose) ON DELETE RESTRICT
);
CREATE INDEX idx_workdir_create_retained_key_version
    ON workdir_create_credential_retentions(workspace_id, credential_id, credential_operation_id, credential_fingerprint);

-- No PostgreSQL SSH-resume/release owner has adopted these holds. In particular
-- ordinary Workdir completion paths cannot turn a failed or pending import
-- into a successful create and remove its protection.
CREATE FUNCTION reject_imported_ssh_create_transition() RETURNS trigger
LANGUAGE plpgsql SET search_path = yoi_catalog, pg_temp AS $$
BEGIN
    IF EXISTS (SELECT 1 FROM workdir_create_credential_retentions r
               WHERE (r.workspace_id, r.operation_id) = (OLD.workspace_id, OLD.operation_id)) THEN
        RAISE EXCEPTION 'imported SSH Workdir create requires reconciliation' USING ERRCODE = '23514';
    END IF;
    RETURN NEW;
END;
$$;
CREATE TRIGGER imported_ssh_create_transition_fence BEFORE UPDATE
    ON workdir_create_operations FOR EACH ROW EXECUTE FUNCTION reject_imported_ssh_create_transition();

CREATE FUNCTION reject_imported_ssh_retention_change() RETURNS trigger
LANGUAGE plpgsql AS $$
BEGIN
    RAISE EXCEPTION 'imported SSH Workdir key retention requires reconciliation' USING ERRCODE = '23514';
END;
$$;
CREATE TRIGGER imported_ssh_retention_change_fence BEFORE UPDATE OR DELETE
    ON workdir_create_credential_retentions FOR EACH ROW EXECUTE FUNCTION reject_imported_ssh_retention_change();

-- The mandatory object's foreign key proves presence, not immutability.
-- Freeze both sealed objects by exact version, including an optional passphrase.
-- Import loads the objects before installing their hold. Other versions remain
-- writable even when they belong to the same credential.
CREATE FUNCTION reject_imported_ssh_secret_change() RETURNS trigger
LANGUAGE plpgsql SET search_path = yoi_catalog, pg_temp AS $$
BEGIN
    IF TG_OP <> 'INSERT' AND EXISTS (
        SELECT 1 FROM workdir_create_credential_retentions r
        WHERE (r.workspace_id, r.credential_id, r.credential_operation_id) =
              (OLD.workspace_id, OLD.secret_id, OLD.operation_id)
    ) THEN
        RAISE EXCEPTION 'imported SSH Workdir key material requires reconciliation' USING ERRCODE = '23514';
    END IF;
    IF TG_OP <> 'DELETE' AND EXISTS (
        SELECT 1 FROM workdir_create_credential_retentions r
        WHERE (r.workspace_id, r.credential_id, r.credential_operation_id) =
              (NEW.workspace_id, NEW.secret_id, NEW.operation_id)
    ) THEN
        RAISE EXCEPTION 'imported SSH Workdir key material requires reconciliation' USING ERRCODE = '23514';
    END IF;
    IF TG_OP = 'DELETE' THEN RETURN OLD; END IF;
    RETURN NEW;
END;
$$;
CREATE TRIGGER imported_ssh_secret_change_fence BEFORE INSERT OR UPDATE OR DELETE
    ON server_secret_objects FOR EACH ROW EXECUTE FUNCTION reject_imported_ssh_secret_change();

-- This is the caller's journal, never a Runtime Controller owner, preparation,
-- or receipt. Keep retired Worker identities too: the source only requires a
-- Workspace. Settlement proves neither successful execution nor a receipt.
CREATE TABLE legacy_worker_restore_intents (
    workspace_id TEXT NOT NULL REFERENCES workspaces(workspace_id) ON DELETE CASCADE,
    runtime_id TEXT NOT NULL,
    worker_id TEXT NOT NULL,
    domain_key TEXT NOT NULL,
    request_id TEXT NOT NULL,
    expected_token TEXT NOT NULL,
    settled BOOLEAN NOT NULL,
    PRIMARY KEY (workspace_id, runtime_id, worker_id, request_id)
);
CREATE UNIQUE INDEX legacy_worker_restore_intent_pending_domain
    ON legacy_worker_restore_intents(workspace_id, runtime_id, worker_id, domain_key)
    WHERE NOT settled;
