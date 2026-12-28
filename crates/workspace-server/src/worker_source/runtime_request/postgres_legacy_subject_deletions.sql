-- This ledger preserves SQLite progress and fences, not PostgreSQL authority.
-- A legacy Worker removal neither authorizes a new Runtime dispatch nor proves
-- a native dispatch completed. Catalog serving checks for these retained fences.
CREATE TABLE yoi_catalog.legacy_subject_deletions (
    workspace_id TEXT NOT NULL REFERENCES yoi_catalog.workspaces(workspace_id) ON DELETE CASCADE,
    subject_id TEXT NOT NULL,
    operation_id TEXT NOT NULL CHECK (length(operation_id) > 0),
    completed INTEGER NOT NULL CHECK (completed IN (0, 1)),
    jobs_erased INTEGER NOT NULL CHECK (jobs_erased IN (0, 1)),
    PRIMARY KEY (workspace_id, subject_id),
    UNIQUE (workspace_id, operation_id),
    CHECK (completed = 0 OR jobs_erased = 1)
);

CREATE TABLE yoi_catalog.legacy_subject_deletion_workers (
    workspace_id TEXT NOT NULL,
    subject_id TEXT NOT NULL,
    runtime_id TEXT NOT NULL,
    worker_id TEXT NOT NULL,
    is_job INTEGER NOT NULL CHECK (is_job IN (0, 1)),
    prior_removal_operation_id TEXT REFERENCES yoi_catalog.legacy_worker_removal_operations(operation_id),
    originals_absent INTEGER NOT NULL CHECK (originals_absent IN (0, 1)),
    PRIMARY KEY (workspace_id, subject_id, runtime_id, worker_id),
    FOREIGN KEY (workspace_id, subject_id)
        REFERENCES yoi_catalog.legacy_subject_deletions(workspace_id, subject_id) ON DELETE CASCADE
);

CREATE TABLE yoi_catalog.legacy_subject_deletion_removals (
    workspace_id TEXT NOT NULL,
    subject_id TEXT NOT NULL,
    runtime_id TEXT NOT NULL,
    worker_id TEXT NOT NULL,
    operation_id TEXT NOT NULL REFERENCES yoi_catalog.legacy_worker_removal_operations(operation_id),
    input_fingerprint TEXT NOT NULL,
    request_json TEXT NOT NULL CHECK (json_typeof(request_json::json) = 'object'),
    completed INTEGER NOT NULL CHECK (completed IN (0, 1)),
    job_purge_receipt_json TEXT CHECK (job_purge_receipt_json IS NULL OR json_typeof(job_purge_receipt_json::json) = 'object'),
    PRIMARY KEY (workspace_id, subject_id, runtime_id, worker_id),
    FOREIGN KEY (workspace_id, subject_id, runtime_id, worker_id)
        REFERENCES yoi_catalog.legacy_subject_deletion_workers(workspace_id, subject_id, runtime_id, worker_id) ON DELETE CASCADE,
    CHECK (completed = 1 OR job_purge_receipt_json IS NULL)
);

-- No FK to live Jobs or allocations: their payload and ownership can be gone.
CREATE TABLE yoi_catalog.legacy_subject_deletion_jobs (
    workspace_id TEXT NOT NULL,
    subject_id TEXT NOT NULL,
    job_id TEXT NOT NULL,
    PRIMARY KEY (workspace_id, job_id),
    FOREIGN KEY (workspace_id, subject_id)
        REFERENCES yoi_catalog.legacy_subject_deletions(workspace_id, subject_id) ON DELETE CASCADE
);

CREATE TABLE yoi_catalog.legacy_subject_deletion_allocations (
    workspace_id TEXT NOT NULL,
    subject_id TEXT NOT NULL,
    allocation_key TEXT NOT NULL,
    PRIMARY KEY (workspace_id, allocation_key),
    FOREIGN KEY (workspace_id, subject_id)
        REFERENCES yoi_catalog.legacy_subject_deletions(workspace_id, subject_id) ON DELETE CASCADE
);

-- No in-place updates, even to a progress bit. A future adoption must check
-- the source snapshot and actual Runtime receipts under the new owner.
CREATE FUNCTION yoi_catalog.reject_legacy_subject_deletion_update()
RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    RAISE EXCEPTION 'retained SQLite Subject deletion evidence is immutable';
END;
$$;

CREATE TRIGGER legacy_subject_deletions_immutable BEFORE UPDATE ON yoi_catalog.legacy_subject_deletions
    FOR EACH ROW EXECUTE FUNCTION yoi_catalog.reject_legacy_subject_deletion_update();
CREATE TRIGGER legacy_subject_deletion_workers_immutable BEFORE UPDATE ON yoi_catalog.legacy_subject_deletion_workers
    FOR EACH ROW EXECUTE FUNCTION yoi_catalog.reject_legacy_subject_deletion_update();
CREATE TRIGGER legacy_subject_deletion_removals_immutable BEFORE UPDATE ON yoi_catalog.legacy_subject_deletion_removals
    FOR EACH ROW EXECUTE FUNCTION yoi_catalog.reject_legacy_subject_deletion_update();
CREATE TRIGGER legacy_subject_deletion_jobs_immutable BEFORE UPDATE ON yoi_catalog.legacy_subject_deletion_jobs
    FOR EACH ROW EXECUTE FUNCTION yoi_catalog.reject_legacy_subject_deletion_update();
CREATE TRIGGER legacy_subject_deletion_allocations_immutable BEFORE UPDATE ON yoi_catalog.legacy_subject_deletion_allocations
    FOR EACH ROW EXECUTE FUNCTION yoi_catalog.reject_legacy_subject_deletion_update();
