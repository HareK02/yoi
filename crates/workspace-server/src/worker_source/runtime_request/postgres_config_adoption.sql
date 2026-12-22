-- Configuration adoption uses the existing materialized tree, provenance,
-- Subject policy and Plugin reference tables. Editing history is independent of
-- materialized evaluation history: even a repeated tree appends a new head.
CREATE TABLE content_objects (
    kind SMALLINT NOT NULL CHECK (kind IN (1,2,3)),
    hash BYTEA NOT NULL CHECK (octet_length(hash)=32),
    bytes BYTEA NOT NULL,
    PRIMARY KEY (kind,hash)
);
CREATE TABLE content_scopes (
    workspace TEXT NOT NULL REFERENCES workspaces(workspace_id) ON DELETE RESTRICT,
    target TEXT NOT NULL CHECK (target='configuration'),
    head BYTEA CHECK (head IS NULL OR octet_length(head)=32),
    erased SMALLINT NOT NULL DEFAULT 0 CHECK (erased IN (0,1)),
    PRIMARY KEY (workspace,target),
    CHECK (erased=0 OR head IS NULL)
);
CREATE TABLE content_scope_objects (
    workspace TEXT NOT NULL,
    target TEXT NOT NULL,
    kind SMALLINT NOT NULL,
    hash BYTEA NOT NULL,
    PRIMARY KEY (workspace,target,kind,hash),
    FOREIGN KEY (workspace,target) REFERENCES content_scopes(workspace,target),
    FOREIGN KEY (kind,hash) REFERENCES content_objects(kind,hash)
);
CREATE TABLE content_reachable (
    workspace TEXT NOT NULL,
    target TEXT NOT NULL,
    kind SMALLINT NOT NULL,
    hash BYTEA NOT NULL,
    PRIMARY KEY (workspace,target,kind,hash),
    FOREIGN KEY (workspace,target,kind,hash)
        REFERENCES content_scope_objects(workspace,target,kind,hash)
);

CREATE TABLE workspace_configuration_receipts (
    workspace_id TEXT NOT NULL REFERENCES workspaces(workspace_id) ON DELETE RESTRICT,
    operation_id TEXT NOT NULL,
    request_fingerprint TEXT NOT NULL,
    result_json TEXT NOT NULL,
    PRIMARY KEY (workspace_id,operation_id)
);
CREATE TABLE workspace_configuration_publication_observations (
    workspace_id TEXT NOT NULL,
    operation_id TEXT NOT NULL,
    stage TEXT NOT NULL CHECK (stage IN ('dispatch','projection','runtime')),
    runtime_id TEXT NOT NULL,
    projection_digest TEXT,
    outcome TEXT NOT NULL CHECK (outcome IN ('observed','unconfirmed')),
    failure_cause TEXT CHECK (octet_length(failure_cause)<=32768),
    PRIMARY KEY (workspace_id,operation_id,stage,runtime_id),
    FOREIGN KEY (workspace_id,operation_id) REFERENCES workspace_configuration_receipts(workspace_id,operation_id) ON DELETE RESTRICT,
    CHECK ((stage='runtime' AND length(runtime_id)>0 AND projection_digest IS NOT NULL) OR
           (stage!='runtime' AND runtime_id='')),
    CHECK ((outcome='observed' AND failure_cause IS NULL) OR
           (outcome='unconfirmed' AND failure_cause IS NOT NULL)),
    CHECK (stage!='dispatch' OR projection_digest IS NULL),
    CHECK (stage!='projection' OR ((outcome='observed')=(projection_digest IS NOT NULL)))
);
CREATE FUNCTION reject_configuration_evidence_change() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    RAISE EXCEPTION 'configuration evidence is immutable and retained';
END;
$$;
CREATE TRIGGER workspace_configuration_receipts_immutable
    BEFORE UPDATE OR DELETE ON workspace_configuration_receipts
    FOR EACH ROW EXECUTE FUNCTION reject_configuration_evidence_change();
CREATE TRIGGER workspace_configuration_publication_immutable
    BEFORE UPDATE OR DELETE ON workspace_configuration_publication_observations
    FOR EACH ROW EXECUTE FUNCTION reject_configuration_evidence_change();
