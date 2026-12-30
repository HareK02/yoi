-- Existing catalogs did not store Workdir removal provenance. The migration
-- cannot distinguish a pre-v33 native pending row from a copied SQLite row.
-- Only a new PG admission or the stopped-source importer can assign origin.
ALTER TABLE yoi_catalog.workdir_removal_operations
    ADD COLUMN operation_origin TEXT NOT NULL DEFAULT 'unknown',
    ADD CONSTRAINT workdir_removal_operation_origin
        CHECK (operation_origin IN ('postgres', 'sqlite', 'unknown'));
ALTER TABLE yoi_catalog.workdir_removal_operations
    ALTER COLUMN operation_origin SET DEFAULT 'postgres';

CREATE FUNCTION yoi_catalog.guard_workdir_removal_origin()
RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF NEW.operation_origin <> OLD.operation_origin
       OR (OLD.state = 'pending' AND OLD.operation_origin <> 'postgres') THEN
        RAISE EXCEPTION 'retained Workdir removal provenance or pending evidence cannot change';
    END IF;
    RETURN NEW;
END;
$$;
CREATE TRIGGER workdir_removal_origin_guard
    BEFORE UPDATE ON yoi_catalog.workdir_removal_operations
    FOR EACH ROW EXECUTE FUNCTION yoi_catalog.guard_workdir_removal_origin();

-- Saved grants, source Worker and destination are limits, never a reason to
-- resume a Job pinned by deletion. Keep the same predicate for recovery scans
-- and per-attempt authority, including for Jobs with no executable payload.
CREATE FUNCTION yoi_catalog.is_legacy_subject_job(candidate_workspace TEXT, candidate_job TEXT, request TEXT)
RETURNS boolean LANGUAGE sql STABLE SET search_path = pg_catalog, yoi_catalog AS $$
    SELECT EXISTS (SELECT 1 FROM legacy_subject_deletion_jobs j
                   WHERE (j.workspace_id,j.job_id)=(candidate_workspace,candidate_job))
        OR EXISTS (SELECT 1 FROM legacy_subject_deletions d
                   WHERE d.workspace_id=candidate_workspace AND d.subject_id IN (
                       request::json #>> '{grants,subjektiv_consolidation,subject_id}',
                       request::json #>> '{grants,subjektiv_journal,subject_id}'))
        OR EXISTS (
            SELECT 1 FROM (VALUES (request::json -> 'source_worker'),
                                  (request::json -> 'notification_target')) AS ref(worker)
            WHERE EXISTS (SELECT 1 FROM legacy_subject_deletion_workers w
                WHERE (w.workspace_id,w.runtime_id,w.worker_id)=
                      (candidate_workspace,ref.worker->>'runtime_id',ref.worker->>'worker_id'))
               OR EXISTS (SELECT 1 FROM worker_create_reservations r
                WHERE (r.workspace_id,r.runtime_id,r.worker_id)=
                      (candidate_workspace,ref.worker->>'runtime_id',ref.worker->>'worker_id')
                  AND (EXISTS (SELECT 1 FROM legacy_subject_deletion_allocations a
                      WHERE (a.workspace_id,a.allocation_key)=(r.workspace_id,r.allocation_key))
                    OR EXISTS (SELECT 1 FROM legacy_subject_deletions d
                      WHERE d.workspace_id=r.workspace_id AND r.singleton_key IN
                         ('subjektiv:'||d.subject_id,'subjektiv-consolidation:'||d.subject_id)))));
$$;
