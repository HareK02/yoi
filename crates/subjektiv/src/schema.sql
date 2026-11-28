CREATE TABLE store_scope (
    singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
    workspace_id TEXT NOT NULL UNIQUE
);

CREATE TABLE subjects (
    subject_id TEXT PRIMARY KEY,
    role TEXT NOT NULL,
    behavior_md TEXT NOT NULL DEFAULT '',
    state TEXT NOT NULL CHECK (state IN ('active', 'retired')),
    record_json TEXT NOT NULL,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL
);

CREATE TABLE staging_records (
    subject_id TEXT NOT NULL,
    candidate_id TEXT NOT NULL,
    kind TEXT NOT NULL CHECK (
        kind IN (
            'preference', 'working_assumption', 'constraint',
            'decision', 'open_question', 'lesson'
        )
    ),
    record_json TEXT NOT NULL,
    created_at TEXT NOT NULL,
    PRIMARY KEY (subject_id, candidate_id),
    FOREIGN KEY (subject_id) REFERENCES subjects(subject_id) ON DELETE RESTRICT
);

CREATE TABLE memory_records (
    subject_id TEXT NOT NULL,
    memory_id TEXT NOT NULL,
    current_change_id TEXT NOT NULL CHECK (length(current_change_id) > 0),
    kind TEXT NOT NULL CHECK (
        kind IN (
            'preference', 'working_assumption', 'constraint',
            'decision', 'open_question', 'lesson'
        )
    ),
    state TEXT NOT NULL CHECK (state IN ('active', 'resolved', 'retracted')),
    record_json TEXT NOT NULL,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    PRIMARY KEY (subject_id, memory_id),
    FOREIGN KEY (subject_id) REFERENCES subjects(subject_id) ON DELETE RESTRICT,
    FOREIGN KEY (subject_id, memory_id, current_change_id)
        REFERENCES memory_changes(subject_id, memory_id, change_id)
        DEFERRABLE INITIALLY DEFERRED
);

CREATE TABLE memory_changes (
    subject_id TEXT NOT NULL,
    memory_id TEXT NOT NULL,
    change_id TEXT NOT NULL CHECK (length(change_id) > 0),
    previous_change_id TEXT,
    kind TEXT NOT NULL CHECK (
        kind IN (
            'preference', 'working_assumption', 'constraint',
            'decision', 'open_question', 'lesson'
        )
    ),
    state TEXT NOT NULL CHECK (state IN ('active', 'resolved', 'retracted')),
    record_json TEXT NOT NULL,
    created_at TEXT NOT NULL,
    PRIMARY KEY (subject_id, memory_id, change_id),
    FOREIGN KEY (subject_id, memory_id)
        REFERENCES memory_records(subject_id, memory_id)
        ON DELETE RESTRICT DEFERRABLE INITIALLY DEFERRED,
    FOREIGN KEY (subject_id, memory_id, previous_change_id)
        REFERENCES memory_changes(subject_id, memory_id, change_id)
        ON DELETE RESTRICT DEFERRABLE INITIALLY DEFERRED,
    CHECK (previous_change_id IS NULL OR previous_change_id <> change_id)
);

CREATE TABLE memory_change_candidates (
    subject_id TEXT NOT NULL,
    memory_id TEXT NOT NULL,
    change_id TEXT NOT NULL CHECK (length(change_id) > 0),
    candidate_id TEXT NOT NULL,
    PRIMARY KEY (subject_id, memory_id, change_id, candidate_id),
    FOREIGN KEY (subject_id, memory_id, change_id)
        REFERENCES memory_changes(subject_id, memory_id, change_id) ON DELETE RESTRICT,
    FOREIGN KEY (subject_id, candidate_id)
        REFERENCES staging_records(subject_id, candidate_id) ON DELETE RESTRICT
);

CREATE TABLE memory_change_derivations (
    subject_id TEXT NOT NULL,
    memory_id TEXT NOT NULL,
    change_id TEXT NOT NULL CHECK (length(change_id) > 0),
    source_memory_id TEXT NOT NULL,
    source_change_id TEXT NOT NULL CHECK (length(source_change_id) > 0),
    PRIMARY KEY (
        subject_id, memory_id, change_id, source_memory_id, source_change_id
    ),
    FOREIGN KEY (subject_id, memory_id, change_id)
        REFERENCES memory_changes(subject_id, memory_id, change_id) ON DELETE RESTRICT,
    FOREIGN KEY (subject_id, source_memory_id, source_change_id)
        REFERENCES memory_changes(subject_id, memory_id, change_id) ON DELETE RESTRICT
);

CREATE TABLE staging_resolutions (
    subject_id TEXT NOT NULL,
    candidate_id TEXT NOT NULL,
    resolution_id TEXT NOT NULL,
    action TEXT NOT NULL CHECK (
        action IN ('applied', 'discarded', 'invalid', 'duplicate', 'already_covered')
    ),
    reason TEXT NOT NULL,
    affected_refs_json TEXT NOT NULL,
    staging_raw_json TEXT NOT NULL,
    resolution_json TEXT NOT NULL,
    resolved_at TEXT NOT NULL,
    PRIMARY KEY (subject_id, candidate_id),
    UNIQUE (resolution_id),
    FOREIGN KEY (subject_id, candidate_id)
        REFERENCES staging_records(subject_id, candidate_id) ON DELETE RESTRICT
);

CREATE TABLE staging_resolution_targets (
    subject_id TEXT NOT NULL,
    candidate_id TEXT NOT NULL,
    memory_id TEXT NOT NULL,
    change_id TEXT NOT NULL CHECK (length(change_id) > 0),
    PRIMARY KEY (subject_id, candidate_id, memory_id, change_id),
    FOREIGN KEY (subject_id, candidate_id)
        REFERENCES staging_resolutions(subject_id, candidate_id) ON DELETE RESTRICT,
    FOREIGN KEY (subject_id, memory_id, change_id)
        REFERENCES memory_changes(subject_id, memory_id, change_id) ON DELETE RESTRICT
);

CREATE TABLE surface_snapshots (
    subject_id TEXT NOT NULL,
    snapshot_id TEXT NOT NULL,
    built_from_memory_fingerprint TEXT NOT NULL,
    snapshot_json TEXT NOT NULL,
    created_at TEXT NOT NULL,
    PRIMARY KEY (subject_id, snapshot_id),
    FOREIGN KEY (subject_id) REFERENCES subjects(subject_id) ON DELETE RESTRICT
);

CREATE TABLE surface_snapshot_refs (
    subject_id TEXT NOT NULL,
    snapshot_id TEXT NOT NULL,
    memory_id TEXT NOT NULL,
    change_id TEXT NOT NULL CHECK (length(change_id) > 0),
    PRIMARY KEY (subject_id, snapshot_id, memory_id),
    FOREIGN KEY (subject_id, snapshot_id)
        REFERENCES surface_snapshots(subject_id, snapshot_id) ON DELETE RESTRICT,
    FOREIGN KEY (subject_id, memory_id, change_id)
        REFERENCES memory_changes(subject_id, memory_id, change_id) ON DELETE RESTRICT
);

CREATE TABLE memory_change_seals (
    subject_id TEXT NOT NULL,
    memory_id TEXT NOT NULL,
    change_id TEXT NOT NULL CHECK (length(change_id) > 0),
    PRIMARY KEY (subject_id, memory_id, change_id),
    FOREIGN KEY (subject_id, memory_id, change_id)
        REFERENCES memory_changes(subject_id, memory_id, change_id) ON DELETE RESTRICT
);

CREATE TABLE staging_resolution_seals (
    subject_id TEXT NOT NULL,
    candidate_id TEXT NOT NULL,
    PRIMARY KEY (subject_id, candidate_id),
    FOREIGN KEY (subject_id, candidate_id)
        REFERENCES staging_resolutions(subject_id, candidate_id) ON DELETE RESTRICT
);

CREATE TABLE surface_snapshot_seals (
    subject_id TEXT NOT NULL,
    snapshot_id TEXT NOT NULL,
    PRIMARY KEY (subject_id, snapshot_id),
    FOREIGN KEY (subject_id, snapshot_id)
        REFERENCES surface_snapshots(subject_id, snapshot_id) ON DELETE RESTRICT
);

CREATE TRIGGER memory_change_candidates_no_late_insert
BEFORE INSERT ON memory_change_candidates
WHEN EXISTS (
    SELECT 1 FROM memory_change_seals
    WHERE subject_id = NEW.subject_id
      AND memory_id = NEW.memory_id
      AND change_id = NEW.change_id
) BEGIN
    SELECT RAISE(ABORT, 'subjektiv change_id evidence is sealed');
END;

CREATE TRIGGER memory_change_derivations_no_late_insert
BEFORE INSERT ON memory_change_derivations
WHEN EXISTS (
    SELECT 1 FROM memory_change_seals
    WHERE subject_id = NEW.subject_id
      AND memory_id = NEW.memory_id
      AND change_id = NEW.change_id
) BEGIN
    SELECT RAISE(ABORT, 'subjektiv derivations are sealed');
END;

CREATE TRIGGER staging_resolution_targets_no_late_insert
BEFORE INSERT ON staging_resolution_targets
WHEN EXISTS (
    SELECT 1 FROM staging_resolution_seals
    WHERE subject_id = NEW.subject_id
      AND candidate_id = NEW.candidate_id
) BEGIN
    SELECT RAISE(ABORT, 'subjektiv resolution targets are sealed');
END;

CREATE TRIGGER surface_snapshot_refs_no_late_insert
BEFORE INSERT ON surface_snapshot_refs
WHEN EXISTS (
    SELECT 1 FROM surface_snapshot_seals
    WHERE subject_id = NEW.subject_id
      AND snapshot_id = NEW.snapshot_id
) BEGIN
    SELECT RAISE(ABORT, 'subjektiv surface references are sealed');
END;

CREATE TRIGGER memory_change_seals_no_update
BEFORE UPDATE ON memory_change_seals BEGIN
    SELECT RAISE(ABORT, 'subjektiv change_id seals are immutable');
END;

CREATE TRIGGER staging_resolution_seals_no_update
BEFORE UPDATE ON staging_resolution_seals BEGIN
    SELECT RAISE(ABORT, 'subjektiv resolution seals are immutable');
END;

CREATE TRIGGER surface_snapshot_seals_no_update
BEFORE UPDATE ON surface_snapshot_seals BEGIN
    SELECT RAISE(ABORT, 'subjektiv snapshot seals are immutable');
END;

CREATE TRIGGER memory_changes_no_update
BEFORE UPDATE ON memory_changes BEGIN
    SELECT RAISE(ABORT, 'subjektiv memory changes are immutable');
END;

CREATE TRIGGER memory_change_candidates_no_update
BEFORE UPDATE ON memory_change_candidates BEGIN
    SELECT RAISE(ABORT, 'subjektiv change_id evidence is immutable');
END;

CREATE TRIGGER memory_change_derivations_no_update
BEFORE UPDATE ON memory_change_derivations BEGIN
    SELECT RAISE(ABORT, 'subjektiv derivations are immutable');
END;

CREATE TRIGGER staging_records_no_update
BEFORE UPDATE ON staging_records BEGIN
    SELECT RAISE(ABORT, 'subjektiv staging records are immutable');
END;

CREATE TRIGGER staging_resolutions_no_update
BEFORE UPDATE ON staging_resolutions BEGIN
    SELECT RAISE(ABORT, 'subjektiv staging resolutions are immutable');
END;

CREATE TRIGGER staging_resolution_targets_no_update
BEFORE UPDATE ON staging_resolution_targets BEGIN
    SELECT RAISE(ABORT, 'subjektiv resolution targets are immutable');
END;

CREATE TRIGGER surface_snapshots_no_update
BEFORE UPDATE ON surface_snapshots BEGIN
    SELECT RAISE(ABORT, 'subjektiv surface snapshots are immutable');
END;

CREATE TRIGGER surface_snapshot_refs_no_update
BEFORE UPDATE ON surface_snapshot_refs BEGIN
    SELECT RAISE(ABORT, 'subjektiv surface references are immutable');
END;

CREATE TABLE subject_session_attributions (
    session_id TEXT PRIMARY KEY,
    subject_id TEXT NOT NULL,
    runtime_id TEXT NOT NULL,
    worker_id TEXT NOT NULL,
    record_json TEXT NOT NULL,
    attributed_at TEXT NOT NULL,
    FOREIGN KEY (subject_id) REFERENCES subjects(subject_id) ON DELETE RESTRICT
);

CREATE INDEX subject_session_attributions_by_subject
ON subject_session_attributions(subject_id, attributed_at, session_id);

CREATE TRIGGER subject_session_attributions_no_update
BEFORE UPDATE ON subject_session_attributions BEGIN
    SELECT RAISE(ABORT, 'subjektiv session attribution is immutable');
END;

CREATE TABLE candidate_decision_receipts (
    subject_id TEXT NOT NULL,
    request_id TEXT NOT NULL,
    candidate_id TEXT NOT NULL,
    request_json TEXT NOT NULL,
    receipt_json TEXT NOT NULL,
    created_at TEXT NOT NULL,
    PRIMARY KEY (subject_id, request_id),
    UNIQUE (subject_id, candidate_id),
    FOREIGN KEY (subject_id, candidate_id)
        REFERENCES staging_resolutions(subject_id, candidate_id) ON DELETE RESTRICT
);

CREATE TRIGGER candidate_decision_receipts_no_update
BEFORE UPDATE ON candidate_decision_receipts BEGIN
    SELECT RAISE(ABORT, 'subjektiv candidate decision receipts are immutable');
END;

CREATE TABLE surface_generation_state (
    subject_id TEXT PRIMARY KEY,
    memory_fingerprint TEXT NOT NULL,
    status TEXT NOT NULL CHECK (status IN ('dirty', 'failed', 'ready')),
    snapshot_id TEXT,
    reason_code TEXT,
    updated_at TEXT NOT NULL,
    FOREIGN KEY (subject_id) REFERENCES subjects(subject_id) ON DELETE RESTRICT,
    FOREIGN KEY (subject_id, snapshot_id)
        REFERENCES surface_snapshots(subject_id, snapshot_id) ON DELETE RESTRICT
);

CREATE TABLE surface_generation_runs (
    subject_id TEXT NOT NULL,
    generation_id TEXT NOT NULL,
    memory_fingerprint TEXT NOT NULL,
    active_memory_count INTEGER NOT NULL CHECK (active_memory_count >= 0),
    materials_json TEXT NOT NULL,
    job_id TEXT,
    attempt_id TEXT,
    created_at TEXT NOT NULL,
    PRIMARY KEY (subject_id, generation_id),
    FOREIGN KEY (subject_id) REFERENCES subjects(subject_id) ON DELETE RESTRICT
);

CREATE INDEX surface_generation_runs_by_change
ON surface_generation_runs(subject_id, memory_fingerprint, created_at, generation_id);

CREATE TRIGGER surface_generation_runs_no_update
BEFORE UPDATE ON surface_generation_runs BEGIN
    SELECT RAISE(ABORT, 'subjektiv surface generation inputs are immutable');
END;

CREATE TABLE legacy_record_archive (source_table TEXT NOT NULL, row_position INTEGER NOT NULL, row_json TEXT NOT NULL, PRIMARY KEY(source_table, row_position));

CREATE TRIGGER legacy_record_archive_no_update BEFORE UPDATE ON legacy_record_archive BEGIN SELECT RAISE(ABORT, 'legacy records are immutable'); END;

CREATE TABLE journals (
    id TEXT PRIMARY KEY,
    subject_id TEXT NOT NULL REFERENCES subjects(subject_id) ON DELETE RESTRICT,
    source_session_id TEXT NOT NULL UNIQUE,
    title TEXT NOT NULL,
    current_position TEXT NOT NULL,
    process_order INTEGER NOT NULL DEFAULT 0 CHECK (process_order >= 0),
    process_byte INTEGER NOT NULL DEFAULT 0 CHECK (process_byte >= 0),
    state_token TEXT NOT NULL,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    UNIQUE(subject_id, id)
);

CREATE TABLE journal_entries (
    id TEXT PRIMARY KEY,
    subject_id TEXT NOT NULL,
    journal_id TEXT NOT NULL,
    position INTEGER NOT NULL CHECK (position >= 0),
    state TEXT NOT NULL CHECK (state IN ('open', 'fixed')),
    title TEXT NOT NULL,
    body TEXT NOT NULL,
    ongoing TEXT NOT NULL,
    source_end_json TEXT,
    source_order INTEGER,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    fixed_at TEXT,
    UNIQUE(journal_id, position),
    UNIQUE(subject_id, id),
    FOREIGN KEY(subject_id, journal_id) REFERENCES journals(subject_id, id) ON DELETE RESTRICT,
    CHECK ((state = 'open' AND source_end_json IS NULL AND source_order IS NULL AND fixed_at IS NULL)
        OR (state = 'fixed' AND source_end_json IS NOT NULL AND source_order IS NOT NULL AND source_order >= 0 AND fixed_at IS NOT NULL AND ongoing = ''))
);

CREATE UNIQUE INDEX journal_one_open ON journal_entries(journal_id) WHERE state = 'open';

CREATE TRIGGER journal_append_after_open BEFORE INSERT ON journal_entries
WHEN EXISTS (SELECT 1 FROM journal_entries WHERE journal_id = NEW.journal_id AND state = 'open')
BEGIN SELECT RAISE(ABORT, 'journal open must be the tail'); END;

CREATE TRIGGER journal_fixed_immutable BEFORE UPDATE ON journal_entries WHEN OLD.state = 'fixed'
BEGIN SELECT RAISE(ABORT, 'journal fixed entries are immutable'); END;

CREATE TRIGGER journal_entry_identity BEFORE UPDATE ON journal_entries
WHEN OLD.id <> NEW.id OR OLD.subject_id <> NEW.subject_id OR OLD.journal_id <> NEW.journal_id
    OR OLD.position <> NEW.position OR OLD.created_at <> NEW.created_at
BEGIN SELECT RAISE(ABORT, 'journal entry identity is immutable'); END;

CREATE TABLE journal_corrections (
    subject_id TEXT NOT NULL,
    entry_id TEXT NOT NULL,
    target_id TEXT NOT NULL,
    PRIMARY KEY(entry_id, target_id),
    FOREIGN KEY(subject_id, entry_id) REFERENCES journal_entries(subject_id, id) ON DELETE RESTRICT,
    FOREIGN KEY(subject_id, target_id) REFERENCES journal_entries(subject_id, id) ON DELETE RESTRICT,
    CHECK(entry_id <> target_id)
);

CREATE TABLE journal_sources (
    journal_id TEXT NOT NULL REFERENCES journals(id) ON DELETE RESTRICT,
    source_order INTEGER NOT NULL CHECK(source_order >= 0),
    pointer_json TEXT NOT NULL,
    entry_ref TEXT NOT NULL,
    source_json TEXT NOT NULL,
    accepted_json TEXT NOT NULL,
    unavailable_json TEXT NOT NULL,
    reflected_bytes INTEGER NOT NULL DEFAULT 0 CHECK(reflected_bytes >= 0),
    PRIMARY KEY(journal_id, source_order),
    UNIQUE(journal_id, pointer_json),
    UNIQUE(journal_id, entry_ref)
);

CREATE TABLE journal_generations (
    id TEXT PRIMARY KEY,
    journal_id TEXT NOT NULL REFERENCES journals(id) ON DELETE RESTRICT,
    job_id TEXT NOT NULL,
    attempt_id TEXT NOT NULL,
    request_json TEXT NOT NULL,
    snapshot_json TEXT NOT NULL,
    active INTEGER NOT NULL CHECK(active IN (0, 1)), completion_json TEXT,
    UNIQUE(journal_id, job_id, attempt_id)
);

CREATE UNIQUE INDEX journal_one_generation ON journal_generations(journal_id) WHERE active = 1;

CREATE TABLE journal_operations (
    journal_id TEXT NOT NULL REFERENCES journals(id) ON DELETE RESTRICT,
    request_id TEXT NOT NULL,
    generation_id TEXT NOT NULL REFERENCES journal_generations(id) ON DELETE RESTRICT,
    request_json TEXT NOT NULL,
    receipt_json TEXT NOT NULL,
    PRIMARY KEY(journal_id, request_id)
);

CREATE TRIGGER journal_operations_no_update BEFORE UPDATE ON journal_operations
BEGIN SELECT RAISE(ABORT, 'journal operation receipts are immutable'); END;

CREATE TABLE journal_generation_deliveries (
            generation_id TEXT NOT NULL REFERENCES journal_generations(id) ON DELETE CASCADE,
            source_order INTEGER NOT NULL,
            ranges_json TEXT NOT NULL,
            PRIMARY KEY(generation_id, source_order)
        );

CREATE TABLE journal_erased_sessions (
            session_id TEXT PRIMARY KEY,
            subject_id TEXT NOT NULL,
            request_id TEXT NOT NULL UNIQUE,
            erased_at TEXT NOT NULL
        );

CREATE TABLE journal_writer_bindings (
        binding_id TEXT PRIMARY KEY,
        subject_id TEXT NOT NULL REFERENCES subjects(subject_id) ON DELETE RESTRICT,
        runtime_id TEXT NOT NULL,
        worker_id TEXT NOT NULL,
        active INTEGER NOT NULL CHECK(active IN (0,1))
    );

CREATE UNIQUE INDEX journal_one_body_binding ON journal_writer_bindings(subject_id) WHERE active=1;

CREATE TABLE journal_session_bindings (
        session_id TEXT PRIMARY KEY REFERENCES subject_session_attributions(session_id) ON DELETE RESTRICT,
        binding_id TEXT NOT NULL REFERENCES journal_writer_bindings(binding_id) ON DELETE RESTRICT
    );

CREATE INDEX journal_body_history ON journal_writer_bindings(subject_id,active);

CREATE INDEX journal_body_sessions ON journal_session_bindings(binding_id);

CREATE INDEX journal_recent_subject ON journals(subject_id,updated_at DESC,id DESC);

CREATE TABLE memory_journal_links (
    subject_id TEXT NOT NULL,
    candidate_id TEXT NOT NULL,
    source_index INTEGER NOT NULL CHECK(source_index >= 0),
    reason TEXT NOT NULL CHECK(reason IN (
        'insufficient_source', 'source_not_admitted', 'ambiguous_source',
        'journal_not_fixed', 'linked'
    )),
    journal_id TEXT,
    entry_id TEXT,
    source_session_id TEXT,
    source_order INTEGER,
    PRIMARY KEY(subject_id, candidate_id, source_index),
    FOREIGN KEY(subject_id, candidate_id)
        REFERENCES staging_records(subject_id, candidate_id) ON DELETE RESTRICT,
    CHECK((reason = 'linked' AND journal_id IS NOT NULL AND entry_id IS NOT NULL
            AND source_session_id IS NOT NULL AND source_order IS NOT NULL AND source_order >= 0)
        OR (reason <> 'linked' AND journal_id IS NULL AND entry_id IS NULL
            AND source_session_id IS NULL AND source_order IS NULL))
);

CREATE INDEX memory_journal_links_reverse
    ON memory_journal_links(subject_id, journal_id, entry_id, candidate_id, source_index);

CREATE TRIGGER memory_journal_links_identity BEFORE UPDATE ON memory_journal_links
    WHEN OLD.subject_id <> NEW.subject_id OR OLD.candidate_id <> NEW.candidate_id
        OR OLD.source_index <> NEW.source_index
    BEGIN SELECT RAISE(ABORT, 'Journal source reference identity is immutable'); END;

CREATE TRIGGER memory_journal_links_connected_immutable BEFORE UPDATE ON memory_journal_links
    WHEN OLD.reason = 'linked'
    BEGIN SELECT RAISE(ABORT, 'connected Journal references are immutable'); END;

CREATE TABLE subject_permission_changes (
    subject_id TEXT NOT NULL REFERENCES subjects(subject_id) ON DELETE RESTRICT,
    change_id TEXT NOT NULL CHECK (length(change_id) > 0),
    record_json TEXT NOT NULL,
    PRIMARY KEY (subject_id, change_id)
);

CREATE TABLE subject_permissions (
    subject_id TEXT PRIMARY KEY REFERENCES subjects(subject_id) ON DELETE RESTRICT,
    change_id TEXT NOT NULL,
    FOREIGN KEY (subject_id, change_id) REFERENCES subject_permission_changes(subject_id, change_id) ON DELETE RESTRICT
);

CREATE TABLE subject_permission_receipts (
    operation_id TEXT PRIMARY KEY CHECK (length(operation_id) > 0),
    subject_id TEXT NOT NULL,
    request_fingerprint TEXT NOT NULL,
    change_id TEXT NOT NULL,
    FOREIGN KEY (subject_id, change_id) REFERENCES subject_permission_changes(subject_id, change_id) ON DELETE RESTRICT
);

CREATE TABLE worker_execution_grants (
    runtime_id TEXT NOT NULL,
    worker_id TEXT NOT NULL,
    subject_id TEXT NOT NULL,
    source_change_id TEXT NOT NULL,
    record_json TEXT NOT NULL,
    PRIMARY KEY (runtime_id, worker_id),
    FOREIGN KEY (subject_id, source_change_id) REFERENCES subject_permission_changes(subject_id, change_id) ON DELETE RESTRICT
);

CREATE TRIGGER subject_permission_changes_no_update BEFORE UPDATE ON subject_permission_changes BEGIN
    SELECT RAISE(ABORT, 'Subject permission changes are immutable');
END;

CREATE TRIGGER subject_permission_receipts_no_update BEFORE UPDATE ON subject_permission_receipts BEGIN
    SELECT RAISE(ABORT, 'Subject permission receipts are immutable');
END;

CREATE TRIGGER worker_execution_grants_no_update BEFORE UPDATE ON worker_execution_grants BEGIN
    SELECT RAISE(ABORT, 'Worker execution grants are immutable');
END;

CREATE TABLE subject_permission_enrollment_sources (
    subject_id TEXT PRIMARY KEY,
    policy_json TEXT NOT NULL
);

CREATE TRIGGER subject_permission_enrollment_sources_no_update BEFORE UPDATE ON subject_permission_enrollment_sources BEGIN
    SELECT RAISE(ABORT, 'Subject creation enrollment is immutable');
END;

CREATE TRIGGER subject_permission_enrollment_sources_no_delete BEFORE DELETE ON subject_permission_enrollment_sources BEGIN
    SELECT RAISE(ABORT, 'Subject creation enrollment is retained');
END;

CREATE TRIGGER subject_permission_enrollment_sources_no_replace BEFORE INSERT ON subject_permission_enrollment_sources
WHEN EXISTS(SELECT 1 FROM subject_permission_enrollment_sources WHERE subject_id=NEW.subject_id)
BEGIN SELECT RAISE(ABORT, 'Subject creation enrollment already exists'); END;

CREATE TABLE canonical_worker_execution_grants (
    runtime_id TEXT NOT NULL,
    worker_id TEXT NOT NULL,
    subject_id TEXT NOT NULL REFERENCES subjects(subject_id) ON DELETE RESTRICT,
    source_change_id TEXT NOT NULL,
    record_json TEXT NOT NULL,
    PRIMARY KEY(runtime_id,worker_id)
);

CREATE TRIGGER canonical_worker_execution_grants_no_replace BEFORE INSERT ON canonical_worker_execution_grants
WHEN EXISTS(SELECT 1 FROM canonical_worker_execution_grants WHERE runtime_id=NEW.runtime_id AND worker_id=NEW.worker_id)
 OR EXISTS(SELECT 1 FROM worker_execution_grants WHERE runtime_id=NEW.runtime_id AND worker_id=NEW.worker_id)
BEGIN SELECT RAISE(ABORT, 'Worker execution grant already exists'); END;

CREATE TRIGGER canonical_worker_execution_grants_no_update BEFORE UPDATE ON canonical_worker_execution_grants
BEGIN SELECT RAISE(ABORT, 'Worker execution grants are immutable'); END;

CREATE TRIGGER canonical_worker_execution_grants_no_delete BEFORE DELETE ON canonical_worker_execution_grants
WHEN NOT EXISTS(SELECT 1 FROM subject_deletions WHERE subject_id=OLD.subject_id)
BEGIN SELECT RAISE(ABORT, 'Worker execution grants are retained'); END;

CREATE TRIGGER canonical_worker_execution_grants_insert_guard BEFORE INSERT ON canonical_worker_execution_grants
WHEN EXISTS(SELECT 1 FROM subject_deletions WHERE subject_id=NEW.subject_id)
 OR EXISTS(SELECT 1 FROM subject_deleted_workers WHERE
    (runtime_id=NEW.runtime_id AND worker_id=NEW.worker_id)
    OR (runtime_id=json_extract(NEW.record_json,'$.origin_runtime_id')
        AND worker_id=json_extract(NEW.record_json,'$.origin_worker_id')))
BEGIN SELECT RAISE(ABORT, 'Worker grant requires live Subject execution identities'); END;

CREATE TABLE journal_generation_input_deliveries (
            generation_id TEXT PRIMARY KEY NOT NULL REFERENCES journal_generations(id) ON DELETE CASCADE,
            input_digest TEXT NOT NULL CHECK(length(input_digest)=71 AND substr(input_digest,1,7)='sha256:' AND substr(input_digest,8) NOT GLOB '*[^0-9a-f]*')
        );

CREATE TRIGGER journal_generation_input_delivery_no_update
        BEFORE UPDATE ON journal_generation_input_deliveries
        BEGIN SELECT RAISE(ABORT, 'Journal input delivery bindings are immutable'); END;

CREATE TABLE subject_deletions (
        subject_id TEXT PRIMARY KEY,
        operation_id TEXT NOT NULL UNIQUE,
        completed INTEGER NOT NULL CHECK(completed IN (0,1)),
        started_at TEXT NOT NULL
    );

CREATE TABLE subject_deleted_workers (
        subject_id TEXT NOT NULL REFERENCES subject_deletions(subject_id) ON DELETE RESTRICT,
        runtime_id TEXT NOT NULL,
        worker_id TEXT NOT NULL,
        PRIMARY KEY(subject_id,runtime_id,worker_id)
    );

CREATE TABLE subject_deleted_sessions (
        subject_id TEXT NOT NULL REFERENCES subject_deletions(subject_id) ON DELETE RESTRICT,
        session_id TEXT NOT NULL UNIQUE,
        PRIMARY KEY(subject_id,session_id)
    );

CREATE TRIGGER subject_deleted_sessions_retained BEFORE DELETE ON subject_deleted_sessions
        BEGIN SELECT RAISE(ABORT, 'deleted Session fences are permanent'); END;

CREATE TRIGGER subject_deleted_sessions_immutable BEFORE UPDATE ON subject_deleted_sessions
        BEGIN SELECT RAISE(ABORT, 'deleted Session fences are immutable'); END;

CREATE INDEX subject_deleted_worker_identity ON subject_deleted_workers(runtime_id,worker_id);

CREATE TRIGGER subject_deletions_retained BEFORE DELETE ON subject_deletions
        BEGIN SELECT RAISE(ABORT, 'Subject deletion fences are permanent'); END;

CREATE TRIGGER subject_deletions_identity BEFORE UPDATE ON subject_deletions
        WHEN OLD.subject_id<>NEW.subject_id OR OLD.operation_id<>NEW.operation_id
            OR OLD.started_at<>NEW.started_at OR OLD.completed>NEW.completed
        BEGIN SELECT RAISE(ABORT, 'Subject deletion identity is permanent'); END;

CREATE TRIGGER subject_deleted_workers_retained BEFORE DELETE ON subject_deleted_workers
        BEGIN SELECT RAISE(ABORT, 'deleted Worker fences are permanent'); END;

CREATE TRIGGER subject_deleted_workers_immutable BEFORE UPDATE ON subject_deleted_workers
        BEGIN SELECT RAISE(ABORT, 'deleted Worker fences are immutable'); END;

CREATE TRIGGER memory_change_seals_no_delete
BEFORE DELETE ON memory_change_seals  WHEN NOT EXISTS(SELECT 1 FROM subject_deletions WHERE subject_id=OLD.subject_id) BEGIN
    SELECT RAISE(ABORT, 'subjektiv change_id seals are retained');
END;

CREATE TRIGGER staging_resolution_seals_no_delete
BEFORE DELETE ON staging_resolution_seals  WHEN NOT EXISTS(SELECT 1 FROM subject_deletions WHERE subject_id=OLD.subject_id) BEGIN
    SELECT RAISE(ABORT, 'subjektiv resolution seals are retained');
END;

CREATE TRIGGER surface_snapshot_seals_no_delete
BEFORE DELETE ON surface_snapshot_seals  WHEN NOT EXISTS(SELECT 1 FROM subject_deletions WHERE subject_id=OLD.subject_id) BEGIN
    SELECT RAISE(ABORT, 'subjektiv snapshot seals are retained');
END;

CREATE TRIGGER memory_changes_no_delete
BEFORE DELETE ON memory_changes  WHEN NOT EXISTS(SELECT 1 FROM subject_deletions WHERE subject_id=OLD.subject_id) BEGIN
    SELECT RAISE(ABORT, 'subjektiv memory changes are retained');
END;

CREATE TRIGGER memory_change_candidates_no_delete
BEFORE DELETE ON memory_change_candidates  WHEN NOT EXISTS(SELECT 1 FROM subject_deletions WHERE subject_id=OLD.subject_id) BEGIN
    SELECT RAISE(ABORT, 'subjektiv change_id evidence is retained');
END;

CREATE TRIGGER memory_change_derivations_no_delete
BEFORE DELETE ON memory_change_derivations  WHEN NOT EXISTS(SELECT 1 FROM subject_deletions WHERE subject_id=OLD.subject_id) BEGIN
    SELECT RAISE(ABORT, 'subjektiv derivations are retained');
END;

CREATE TRIGGER staging_records_no_delete
BEFORE DELETE ON staging_records  WHEN NOT EXISTS(SELECT 1 FROM subject_deletions WHERE subject_id=OLD.subject_id) BEGIN
    SELECT RAISE(ABORT, 'subjektiv staging records are retained');
END;

CREATE TRIGGER staging_resolutions_no_delete
BEFORE DELETE ON staging_resolutions  WHEN NOT EXISTS(SELECT 1 FROM subject_deletions WHERE subject_id=OLD.subject_id) BEGIN
    SELECT RAISE(ABORT, 'subjektiv staging resolutions are retained');
END;

CREATE TRIGGER staging_resolution_targets_no_delete
BEFORE DELETE ON staging_resolution_targets  WHEN NOT EXISTS(SELECT 1 FROM subject_deletions WHERE subject_id=OLD.subject_id) BEGIN
    SELECT RAISE(ABORT, 'subjektiv resolution targets are retained');
END;

CREATE TRIGGER surface_snapshots_no_delete
BEFORE DELETE ON surface_snapshots  WHEN NOT EXISTS(SELECT 1 FROM subject_deletions WHERE subject_id=OLD.subject_id) BEGIN
    SELECT RAISE(ABORT, 'subjektiv surface snapshots are retained');
END;

CREATE TRIGGER surface_snapshot_refs_no_delete
BEFORE DELETE ON surface_snapshot_refs  WHEN NOT EXISTS(SELECT 1 FROM subject_deletions WHERE subject_id=OLD.subject_id) BEGIN
    SELECT RAISE(ABORT, 'subjektiv surface references are retained');
END;

CREATE TRIGGER subject_session_attributions_no_delete
BEFORE DELETE ON subject_session_attributions  WHEN NOT EXISTS(SELECT 1 FROM subject_deletions WHERE subject_id=OLD.subject_id) BEGIN
    SELECT RAISE(ABORT, 'subjektiv session attribution is retained');
END;

CREATE TRIGGER candidate_decision_receipts_no_delete
BEFORE DELETE ON candidate_decision_receipts  WHEN NOT EXISTS(SELECT 1 FROM subject_deletions WHERE subject_id=OLD.subject_id) BEGIN
    SELECT RAISE(ABORT, 'subjektiv candidate decision receipts are retained');
END;

CREATE TRIGGER surface_generation_runs_no_delete
BEFORE DELETE ON surface_generation_runs  WHEN NOT EXISTS(SELECT 1 FROM subject_deletions WHERE subject_id=OLD.subject_id) BEGIN
    SELECT RAISE(ABORT, 'subjektiv surface generation inputs are retained');
END;

CREATE TRIGGER legacy_record_archive_no_delete BEFORE DELETE ON legacy_record_archive  WHEN NOT EXISTS(SELECT 1 FROM subject_deletions WHERE subject_id=json_extract(OLD.row_json, '$.subject_id')) BEGIN SELECT RAISE(ABORT, 'legacy records are retained'); END;

CREATE TRIGGER journal_operations_no_delete BEFORE DELETE ON journal_operations
         WHEN (NOT EXISTS (
            SELECT 1 FROM journals j JOIN journal_erased_sessions e
                ON e.session_id=j.source_session_id AND e.subject_id=j.subject_id
            WHERE j.id=OLD.journal_id
        )) AND NOT EXISTS(SELECT 1 FROM subject_deletions WHERE subject_id=(SELECT subject_id FROM journals WHERE id=OLD.journal_id)) BEGIN SELECT RAISE(ABORT, 'journal operation receipts are retained'); END;

CREATE TRIGGER memory_journal_links_retained BEFORE DELETE ON memory_journal_links
     WHEN NOT EXISTS(SELECT 1 FROM subject_deletions WHERE subject_id=OLD.subject_id) BEGIN SELECT RAISE(ABORT, 'Journal references are retained'); END;

CREATE TRIGGER subject_permission_changes_no_delete BEFORE DELETE ON subject_permission_changes  WHEN NOT EXISTS(SELECT 1 FROM subject_deletions WHERE subject_id=OLD.subject_id) BEGIN
    SELECT RAISE(ABORT, 'Subject permission changes are retained');
END;

CREATE TRIGGER subject_permission_receipts_no_delete BEFORE DELETE ON subject_permission_receipts  WHEN NOT EXISTS(SELECT 1 FROM subject_deletions WHERE subject_id=OLD.subject_id) BEGIN
    SELECT RAISE(ABORT, 'Subject permission receipts are retained');
END;

CREATE TRIGGER worker_execution_grants_no_delete BEFORE DELETE ON worker_execution_grants  WHEN NOT EXISTS(SELECT 1 FROM subject_deletions WHERE subject_id=OLD.subject_id) BEGIN
    SELECT RAISE(ABORT, 'Worker execution grants are retained');
END;

CREATE TRIGGER deletion_fence_memory_journal_links_INSERT BEFORE INSERT ON memory_journal_links
                WHEN EXISTS(SELECT 1 FROM subject_deletions WHERE subject_id=NEW.subject_id)
                BEGIN SELECT RAISE(ABORT, 'Subject deletion has begun'); END;

CREATE TRIGGER deletion_fence_memory_journal_links_UPDATE BEFORE UPDATE ON memory_journal_links
                WHEN EXISTS(SELECT 1 FROM subject_deletions WHERE subject_id=NEW.subject_id OR subject_id=OLD.subject_id)
                BEGIN SELECT RAISE(ABORT, 'Subject deletion has begun'); END;

CREATE TRIGGER deletion_fence_journal_corrections_INSERT BEFORE INSERT ON journal_corrections
                WHEN EXISTS(SELECT 1 FROM subject_deletions WHERE subject_id=NEW.subject_id)
                BEGIN SELECT RAISE(ABORT, 'Subject deletion has begun'); END;

CREATE TRIGGER deletion_fence_journal_corrections_UPDATE BEFORE UPDATE ON journal_corrections
                WHEN EXISTS(SELECT 1 FROM subject_deletions WHERE subject_id=NEW.subject_id OR subject_id=OLD.subject_id)
                BEGIN SELECT RAISE(ABORT, 'Subject deletion has begun'); END;

CREATE TRIGGER deletion_fence_journal_entries_INSERT BEFORE INSERT ON journal_entries
                WHEN EXISTS(SELECT 1 FROM subject_deletions WHERE subject_id=NEW.subject_id)
                BEGIN SELECT RAISE(ABORT, 'Subject deletion has begun'); END;

CREATE TRIGGER deletion_fence_journal_entries_UPDATE BEFORE UPDATE ON journal_entries
                WHEN EXISTS(SELECT 1 FROM subject_deletions WHERE subject_id=NEW.subject_id OR subject_id=OLD.subject_id)
                BEGIN SELECT RAISE(ABORT, 'Subject deletion has begun'); END;

CREATE TRIGGER deletion_fence_journals_INSERT BEFORE INSERT ON journals
                WHEN EXISTS(SELECT 1 FROM subject_deletions WHERE subject_id=NEW.subject_id)
                BEGIN SELECT RAISE(ABORT, 'Subject deletion has begun'); END;

CREATE TRIGGER deletion_fence_journals_UPDATE BEFORE UPDATE ON journals
                WHEN EXISTS(SELECT 1 FROM subject_deletions WHERE subject_id=NEW.subject_id OR subject_id=OLD.subject_id)
                BEGIN SELECT RAISE(ABORT, 'Subject deletion has begun'); END;

CREATE TRIGGER deletion_fence_journal_writer_bindings_INSERT BEFORE INSERT ON journal_writer_bindings
                WHEN EXISTS(SELECT 1 FROM subject_deletions WHERE subject_id=NEW.subject_id)
                BEGIN SELECT RAISE(ABORT, 'Subject deletion has begun'); END;

CREATE TRIGGER deletion_fence_journal_writer_bindings_UPDATE BEFORE UPDATE ON journal_writer_bindings
                WHEN EXISTS(SELECT 1 FROM subject_deletions WHERE subject_id=NEW.subject_id OR subject_id=OLD.subject_id)
                BEGIN SELECT RAISE(ABORT, 'Subject deletion has begun'); END;

CREATE TRIGGER deletion_fence_subject_session_attributions_INSERT BEFORE INSERT ON subject_session_attributions
                WHEN EXISTS(SELECT 1 FROM subject_deletions WHERE subject_id=NEW.subject_id)
                BEGIN SELECT RAISE(ABORT, 'Subject deletion has begun'); END;

CREATE TRIGGER deletion_fence_subject_session_attributions_UPDATE BEFORE UPDATE ON subject_session_attributions
                WHEN EXISTS(SELECT 1 FROM subject_deletions WHERE subject_id=NEW.subject_id OR subject_id=OLD.subject_id)
                BEGIN SELECT RAISE(ABORT, 'Subject deletion has begun'); END;

CREATE TRIGGER deletion_fence_worker_execution_grants_INSERT BEFORE INSERT ON worker_execution_grants
                WHEN EXISTS(SELECT 1 FROM subject_deletions WHERE subject_id=NEW.subject_id)
                BEGIN SELECT RAISE(ABORT, 'Subject deletion has begun'); END;

CREATE TRIGGER deletion_fence_worker_execution_grants_UPDATE BEFORE UPDATE ON worker_execution_grants
                WHEN EXISTS(SELECT 1 FROM subject_deletions WHERE subject_id=NEW.subject_id OR subject_id=OLD.subject_id)
                BEGIN SELECT RAISE(ABORT, 'Subject deletion has begun'); END;

CREATE TRIGGER deletion_fence_subject_permission_receipts_INSERT BEFORE INSERT ON subject_permission_receipts
                WHEN EXISTS(SELECT 1 FROM subject_deletions WHERE subject_id=NEW.subject_id)
                BEGIN SELECT RAISE(ABORT, 'Subject deletion has begun'); END;

CREATE TRIGGER deletion_fence_subject_permission_receipts_UPDATE BEFORE UPDATE ON subject_permission_receipts
                WHEN EXISTS(SELECT 1 FROM subject_deletions WHERE subject_id=NEW.subject_id OR subject_id=OLD.subject_id)
                BEGIN SELECT RAISE(ABORT, 'Subject deletion has begun'); END;

CREATE TRIGGER deletion_fence_subject_permissions_INSERT BEFORE INSERT ON subject_permissions
                WHEN EXISTS(SELECT 1 FROM subject_deletions WHERE subject_id=NEW.subject_id)
                BEGIN SELECT RAISE(ABORT, 'Subject deletion has begun'); END;

CREATE TRIGGER deletion_fence_subject_permissions_UPDATE BEFORE UPDATE ON subject_permissions
                WHEN EXISTS(SELECT 1 FROM subject_deletions WHERE subject_id=NEW.subject_id OR subject_id=OLD.subject_id)
                BEGIN SELECT RAISE(ABORT, 'Subject deletion has begun'); END;

CREATE TRIGGER deletion_fence_subject_permission_changes_INSERT BEFORE INSERT ON subject_permission_changes
                WHEN EXISTS(SELECT 1 FROM subject_deletions WHERE subject_id=NEW.subject_id)
                BEGIN SELECT RAISE(ABORT, 'Subject deletion has begun'); END;

CREATE TRIGGER deletion_fence_subject_permission_changes_UPDATE BEFORE UPDATE ON subject_permission_changes
                WHEN EXISTS(SELECT 1 FROM subject_deletions WHERE subject_id=NEW.subject_id OR subject_id=OLD.subject_id)
                BEGIN SELECT RAISE(ABORT, 'Subject deletion has begun'); END;

CREATE TRIGGER deletion_fence_candidate_decision_receipts_INSERT BEFORE INSERT ON candidate_decision_receipts
                WHEN EXISTS(SELECT 1 FROM subject_deletions WHERE subject_id=NEW.subject_id)
                BEGIN SELECT RAISE(ABORT, 'Subject deletion has begun'); END;

CREATE TRIGGER deletion_fence_candidate_decision_receipts_UPDATE BEFORE UPDATE ON candidate_decision_receipts
                WHEN EXISTS(SELECT 1 FROM subject_deletions WHERE subject_id=NEW.subject_id OR subject_id=OLD.subject_id)
                BEGIN SELECT RAISE(ABORT, 'Subject deletion has begun'); END;

CREATE TRIGGER deletion_fence_surface_generation_state_INSERT BEFORE INSERT ON surface_generation_state
                WHEN EXISTS(SELECT 1 FROM subject_deletions WHERE subject_id=NEW.subject_id)
                BEGIN SELECT RAISE(ABORT, 'Subject deletion has begun'); END;

CREATE TRIGGER deletion_fence_surface_generation_state_UPDATE BEFORE UPDATE ON surface_generation_state
                WHEN EXISTS(SELECT 1 FROM subject_deletions WHERE subject_id=NEW.subject_id OR subject_id=OLD.subject_id)
                BEGIN SELECT RAISE(ABORT, 'Subject deletion has begun'); END;

CREATE TRIGGER deletion_fence_surface_generation_runs_INSERT BEFORE INSERT ON surface_generation_runs
                WHEN EXISTS(SELECT 1 FROM subject_deletions WHERE subject_id=NEW.subject_id)
                BEGIN SELECT RAISE(ABORT, 'Subject deletion has begun'); END;

CREATE TRIGGER deletion_fence_surface_generation_runs_UPDATE BEFORE UPDATE ON surface_generation_runs
                WHEN EXISTS(SELECT 1 FROM subject_deletions WHERE subject_id=NEW.subject_id OR subject_id=OLD.subject_id)
                BEGIN SELECT RAISE(ABORT, 'Subject deletion has begun'); END;

CREATE TRIGGER deletion_fence_surface_snapshot_refs_INSERT BEFORE INSERT ON surface_snapshot_refs
                WHEN EXISTS(SELECT 1 FROM subject_deletions WHERE subject_id=NEW.subject_id)
                BEGIN SELECT RAISE(ABORT, 'Subject deletion has begun'); END;

CREATE TRIGGER deletion_fence_surface_snapshot_refs_UPDATE BEFORE UPDATE ON surface_snapshot_refs
                WHEN EXISTS(SELECT 1 FROM subject_deletions WHERE subject_id=NEW.subject_id OR subject_id=OLD.subject_id)
                BEGIN SELECT RAISE(ABORT, 'Subject deletion has begun'); END;

CREATE TRIGGER deletion_fence_surface_snapshot_seals_INSERT BEFORE INSERT ON surface_snapshot_seals
                WHEN EXISTS(SELECT 1 FROM subject_deletions WHERE subject_id=NEW.subject_id)
                BEGIN SELECT RAISE(ABORT, 'Subject deletion has begun'); END;

CREATE TRIGGER deletion_fence_surface_snapshot_seals_UPDATE BEFORE UPDATE ON surface_snapshot_seals
                WHEN EXISTS(SELECT 1 FROM subject_deletions WHERE subject_id=NEW.subject_id OR subject_id=OLD.subject_id)
                BEGIN SELECT RAISE(ABORT, 'Subject deletion has begun'); END;

CREATE TRIGGER deletion_fence_surface_snapshots_INSERT BEFORE INSERT ON surface_snapshots
                WHEN EXISTS(SELECT 1 FROM subject_deletions WHERE subject_id=NEW.subject_id)
                BEGIN SELECT RAISE(ABORT, 'Subject deletion has begun'); END;

CREATE TRIGGER deletion_fence_surface_snapshots_UPDATE BEFORE UPDATE ON surface_snapshots
                WHEN EXISTS(SELECT 1 FROM subject_deletions WHERE subject_id=NEW.subject_id OR subject_id=OLD.subject_id)
                BEGIN SELECT RAISE(ABORT, 'Subject deletion has begun'); END;

CREATE TRIGGER deletion_fence_staging_resolution_targets_INSERT BEFORE INSERT ON staging_resolution_targets
                WHEN EXISTS(SELECT 1 FROM subject_deletions WHERE subject_id=NEW.subject_id)
                BEGIN SELECT RAISE(ABORT, 'Subject deletion has begun'); END;

CREATE TRIGGER deletion_fence_staging_resolution_targets_UPDATE BEFORE UPDATE ON staging_resolution_targets
                WHEN EXISTS(SELECT 1 FROM subject_deletions WHERE subject_id=NEW.subject_id OR subject_id=OLD.subject_id)
                BEGIN SELECT RAISE(ABORT, 'Subject deletion has begun'); END;

CREATE TRIGGER deletion_fence_staging_resolution_seals_INSERT BEFORE INSERT ON staging_resolution_seals
                WHEN EXISTS(SELECT 1 FROM subject_deletions WHERE subject_id=NEW.subject_id)
                BEGIN SELECT RAISE(ABORT, 'Subject deletion has begun'); END;

CREATE TRIGGER deletion_fence_staging_resolution_seals_UPDATE BEFORE UPDATE ON staging_resolution_seals
                WHEN EXISTS(SELECT 1 FROM subject_deletions WHERE subject_id=NEW.subject_id OR subject_id=OLD.subject_id)
                BEGIN SELECT RAISE(ABORT, 'Subject deletion has begun'); END;

CREATE TRIGGER deletion_fence_staging_resolutions_INSERT BEFORE INSERT ON staging_resolutions
                WHEN EXISTS(SELECT 1 FROM subject_deletions WHERE subject_id=NEW.subject_id)
                BEGIN SELECT RAISE(ABORT, 'Subject deletion has begun'); END;

CREATE TRIGGER deletion_fence_staging_resolutions_UPDATE BEFORE UPDATE ON staging_resolutions
                WHEN EXISTS(SELECT 1 FROM subject_deletions WHERE subject_id=NEW.subject_id OR subject_id=OLD.subject_id)
                BEGIN SELECT RAISE(ABORT, 'Subject deletion has begun'); END;

CREATE TRIGGER deletion_fence_memory_change_candidates_INSERT BEFORE INSERT ON memory_change_candidates
                WHEN EXISTS(SELECT 1 FROM subject_deletions WHERE subject_id=NEW.subject_id)
                BEGIN SELECT RAISE(ABORT, 'Subject deletion has begun'); END;

CREATE TRIGGER deletion_fence_memory_change_candidates_UPDATE BEFORE UPDATE ON memory_change_candidates
                WHEN EXISTS(SELECT 1 FROM subject_deletions WHERE subject_id=NEW.subject_id OR subject_id=OLD.subject_id)
                BEGIN SELECT RAISE(ABORT, 'Subject deletion has begun'); END;

CREATE TRIGGER deletion_fence_memory_change_derivations_INSERT BEFORE INSERT ON memory_change_derivations
                WHEN EXISTS(SELECT 1 FROM subject_deletions WHERE subject_id=NEW.subject_id)
                BEGIN SELECT RAISE(ABORT, 'Subject deletion has begun'); END;

CREATE TRIGGER deletion_fence_memory_change_derivations_UPDATE BEFORE UPDATE ON memory_change_derivations
                WHEN EXISTS(SELECT 1 FROM subject_deletions WHERE subject_id=NEW.subject_id OR subject_id=OLD.subject_id)
                BEGIN SELECT RAISE(ABORT, 'Subject deletion has begun'); END;

CREATE TRIGGER deletion_fence_memory_change_seals_INSERT BEFORE INSERT ON memory_change_seals
                WHEN EXISTS(SELECT 1 FROM subject_deletions WHERE subject_id=NEW.subject_id)
                BEGIN SELECT RAISE(ABORT, 'Subject deletion has begun'); END;

CREATE TRIGGER deletion_fence_memory_change_seals_UPDATE BEFORE UPDATE ON memory_change_seals
                WHEN EXISTS(SELECT 1 FROM subject_deletions WHERE subject_id=NEW.subject_id OR subject_id=OLD.subject_id)
                BEGIN SELECT RAISE(ABORT, 'Subject deletion has begun'); END;

CREATE TRIGGER deletion_fence_memory_changes_INSERT BEFORE INSERT ON memory_changes
                WHEN EXISTS(SELECT 1 FROM subject_deletions WHERE subject_id=NEW.subject_id)
                BEGIN SELECT RAISE(ABORT, 'Subject deletion has begun'); END;

CREATE TRIGGER deletion_fence_memory_changes_UPDATE BEFORE UPDATE ON memory_changes
                WHEN EXISTS(SELECT 1 FROM subject_deletions WHERE subject_id=NEW.subject_id OR subject_id=OLD.subject_id)
                BEGIN SELECT RAISE(ABORT, 'Subject deletion has begun'); END;

CREATE TRIGGER deletion_fence_memory_records_INSERT BEFORE INSERT ON memory_records
                WHEN EXISTS(SELECT 1 FROM subject_deletions WHERE subject_id=NEW.subject_id)
                BEGIN SELECT RAISE(ABORT, 'Subject deletion has begun'); END;

CREATE TRIGGER deletion_fence_memory_records_UPDATE BEFORE UPDATE ON memory_records
                WHEN EXISTS(SELECT 1 FROM subject_deletions WHERE subject_id=NEW.subject_id OR subject_id=OLD.subject_id)
                BEGIN SELECT RAISE(ABORT, 'Subject deletion has begun'); END;

CREATE TRIGGER deletion_fence_staging_records_INSERT BEFORE INSERT ON staging_records
                WHEN EXISTS(SELECT 1 FROM subject_deletions WHERE subject_id=NEW.subject_id)
                BEGIN SELECT RAISE(ABORT, 'Subject deletion has begun'); END;

CREATE TRIGGER deletion_fence_staging_records_UPDATE BEFORE UPDATE ON staging_records
                WHEN EXISTS(SELECT 1 FROM subject_deletions WHERE subject_id=NEW.subject_id OR subject_id=OLD.subject_id)
                BEGIN SELECT RAISE(ABORT, 'Subject deletion has begun'); END;

CREATE TRIGGER deletion_fence_subjects_INSERT BEFORE INSERT ON subjects
                WHEN EXISTS(SELECT 1 FROM subject_deletions WHERE subject_id=NEW.subject_id)
                BEGIN SELECT RAISE(ABORT, 'Subject deletion has begun'); END;

CREATE TRIGGER deletion_fence_subjects_UPDATE BEFORE UPDATE ON subjects
                WHEN EXISTS(SELECT 1 FROM subject_deletions WHERE subject_id=NEW.subject_id OR subject_id=OLD.subject_id)
                BEGIN SELECT RAISE(ABORT, 'Subject deletion has begun'); END;

CREATE TRIGGER deletion_fence_journal_generation_input_deliveries_INSERT BEFORE INSERT ON journal_generation_input_deliveries
                WHEN EXISTS(SELECT 1 FROM subject_deletions WHERE subject_id=(SELECT j.subject_id FROM journal_generations g JOIN journals j ON j.id=g.journal_id WHERE g.id=NEW.generation_id))
                BEGIN SELECT RAISE(ABORT, 'Subject deletion has begun'); END;

CREATE TRIGGER deletion_fence_journal_generation_input_deliveries_UPDATE BEFORE UPDATE ON journal_generation_input_deliveries
                WHEN EXISTS(SELECT 1 FROM subject_deletions WHERE subject_id=(SELECT j.subject_id FROM journal_generations g JOIN journals j ON j.id=g.journal_id WHERE g.id=NEW.generation_id) OR subject_id=(SELECT j.subject_id FROM journal_generations g JOIN journals j ON j.id=g.journal_id WHERE g.id=OLD.generation_id))
                BEGIN SELECT RAISE(ABORT, 'Subject deletion has begun'); END;

CREATE TRIGGER deletion_fence_legacy_record_archive_INSERT BEFORE INSERT ON legacy_record_archive
                WHEN EXISTS(SELECT 1 FROM subject_deletions WHERE subject_id=json_extract(NEW.row_json, '$.subject_id'))
                BEGIN SELECT RAISE(ABORT, 'Subject deletion has begun'); END;

CREATE TRIGGER deletion_fence_legacy_record_archive_UPDATE BEFORE UPDATE ON legacy_record_archive
                WHEN EXISTS(SELECT 1 FROM subject_deletions WHERE subject_id=json_extract(NEW.row_json, '$.subject_id') OR subject_id=json_extract(OLD.row_json, '$.subject_id'))
                BEGIN SELECT RAISE(ABORT, 'Subject deletion has begun'); END;

CREATE TRIGGER deletion_fence_journal_generation_deliveries_INSERT BEFORE INSERT ON journal_generation_deliveries
                WHEN EXISTS(SELECT 1 FROM subject_deletions WHERE subject_id=(SELECT j.subject_id FROM journal_generations g JOIN journals j ON j.id=g.journal_id WHERE g.id=NEW.generation_id))
                BEGIN SELECT RAISE(ABORT, 'Subject deletion has begun'); END;

CREATE TRIGGER deletion_fence_journal_generation_deliveries_UPDATE BEFORE UPDATE ON journal_generation_deliveries
                WHEN EXISTS(SELECT 1 FROM subject_deletions WHERE subject_id=(SELECT j.subject_id FROM journal_generations g JOIN journals j ON j.id=g.journal_id WHERE g.id=NEW.generation_id) OR subject_id=(SELECT j.subject_id FROM journal_generations g JOIN journals j ON j.id=g.journal_id WHERE g.id=OLD.generation_id))
                BEGIN SELECT RAISE(ABORT, 'Subject deletion has begun'); END;

CREATE TRIGGER deletion_fence_journal_operations_INSERT BEFORE INSERT ON journal_operations
                WHEN EXISTS(SELECT 1 FROM subject_deletions WHERE subject_id=(SELECT subject_id FROM journals WHERE id=NEW.journal_id))
                BEGIN SELECT RAISE(ABORT, 'Subject deletion has begun'); END;

CREATE TRIGGER deletion_fence_journal_operations_UPDATE BEFORE UPDATE ON journal_operations
                WHEN EXISTS(SELECT 1 FROM subject_deletions WHERE subject_id=(SELECT subject_id FROM journals WHERE id=NEW.journal_id) OR subject_id=(SELECT subject_id FROM journals WHERE id=OLD.journal_id))
                BEGIN SELECT RAISE(ABORT, 'Subject deletion has begun'); END;

CREATE TRIGGER deletion_fence_journal_generations_INSERT BEFORE INSERT ON journal_generations
                WHEN EXISTS(SELECT 1 FROM subject_deletions WHERE subject_id=(SELECT subject_id FROM journals WHERE id=NEW.journal_id))
                BEGIN SELECT RAISE(ABORT, 'Subject deletion has begun'); END;

CREATE TRIGGER deletion_fence_journal_generations_UPDATE BEFORE UPDATE ON journal_generations
                WHEN EXISTS(SELECT 1 FROM subject_deletions WHERE subject_id=(SELECT subject_id FROM journals WHERE id=NEW.journal_id) OR subject_id=(SELECT subject_id FROM journals WHERE id=OLD.journal_id))
                BEGIN SELECT RAISE(ABORT, 'Subject deletion has begun'); END;

CREATE TRIGGER deletion_fence_journal_sources_INSERT BEFORE INSERT ON journal_sources
                WHEN EXISTS(SELECT 1 FROM subject_deletions WHERE subject_id=(SELECT subject_id FROM journals WHERE id=NEW.journal_id))
                BEGIN SELECT RAISE(ABORT, 'Subject deletion has begun'); END;

CREATE TRIGGER deletion_fence_journal_sources_UPDATE BEFORE UPDATE ON journal_sources
                WHEN EXISTS(SELECT 1 FROM subject_deletions WHERE subject_id=(SELECT subject_id FROM journals WHERE id=NEW.journal_id) OR subject_id=(SELECT subject_id FROM journals WHERE id=OLD.journal_id))
                BEGIN SELECT RAISE(ABORT, 'Subject deletion has begun'); END;

CREATE TRIGGER deletion_fence_journal_session_bindings_INSERT BEFORE INSERT ON journal_session_bindings
                WHEN EXISTS(SELECT 1 FROM subject_deletions WHERE subject_id=(SELECT subject_id FROM journal_writer_bindings WHERE binding_id=NEW.binding_id))
                BEGIN SELECT RAISE(ABORT, 'Subject deletion has begun'); END;

CREATE TRIGGER deletion_fence_journal_session_bindings_UPDATE BEFORE UPDATE ON journal_session_bindings
                WHEN EXISTS(SELECT 1 FROM subject_deletions WHERE subject_id=(SELECT subject_id FROM journal_writer_bindings WHERE binding_id=NEW.binding_id) OR subject_id=(SELECT subject_id FROM journal_writer_bindings WHERE binding_id=OLD.binding_id))
                BEGIN SELECT RAISE(ABORT, 'Subject deletion has begun'); END;

CREATE TRIGGER deletion_fence_journal_erased_sessions_INSERT BEFORE INSERT ON journal_erased_sessions
                WHEN EXISTS(SELECT 1 FROM subject_deletions WHERE subject_id=NEW.subject_id)
                BEGIN SELECT RAISE(ABORT, 'Subject deletion has begun'); END;

CREATE TRIGGER deletion_fence_journal_erased_sessions_UPDATE BEFORE UPDATE ON journal_erased_sessions
                WHEN EXISTS(SELECT 1 FROM subject_deletions WHERE subject_id=NEW.subject_id OR subject_id=OLD.subject_id)
                BEGIN SELECT RAISE(ABORT, 'Subject deletion has begun'); END;

CREATE TRIGGER deletion_identity_subject_session_attributions_INSERT BEFORE INSERT ON subject_session_attributions WHEN EXISTS(SELECT 1 FROM subject_deleted_workers WHERE runtime_id=NEW.runtime_id AND worker_id=NEW.worker_id) OR EXISTS(SELECT 1 FROM subject_deleted_sessions WHERE session_id=NEW.session_id) BEGIN SELECT RAISE(ABORT, 'deleted Subject execution identity'); END;

CREATE TRIGGER deletion_identity_subject_session_attributions_UPDATE BEFORE UPDATE ON subject_session_attributions WHEN EXISTS(SELECT 1 FROM subject_deleted_workers WHERE runtime_id=OLD.runtime_id AND worker_id=OLD.worker_id) OR EXISTS(SELECT 1 FROM subject_deleted_sessions WHERE session_id=OLD.session_id) OR EXISTS(SELECT 1 FROM subject_deleted_workers WHERE runtime_id=NEW.runtime_id AND worker_id=NEW.worker_id) OR EXISTS(SELECT 1 FROM subject_deleted_sessions WHERE session_id=NEW.session_id) BEGIN SELECT RAISE(ABORT, 'deleted Subject execution identity'); END;

CREATE TRIGGER deletion_identity_journal_writer_bindings_INSERT BEFORE INSERT ON journal_writer_bindings WHEN EXISTS(SELECT 1 FROM subject_deleted_workers WHERE runtime_id=NEW.runtime_id AND worker_id=NEW.worker_id) BEGIN SELECT RAISE(ABORT, 'deleted Subject execution identity'); END;

CREATE TRIGGER deletion_identity_journal_writer_bindings_UPDATE BEFORE UPDATE ON journal_writer_bindings WHEN EXISTS(SELECT 1 FROM subject_deleted_workers WHERE runtime_id=OLD.runtime_id AND worker_id=OLD.worker_id) OR EXISTS(SELECT 1 FROM subject_deleted_workers WHERE runtime_id=NEW.runtime_id AND worker_id=NEW.worker_id) BEGIN SELECT RAISE(ABORT, 'deleted Subject execution identity'); END;

CREATE TRIGGER deletion_identity_worker_execution_grants_INSERT BEFORE INSERT ON worker_execution_grants WHEN EXISTS(SELECT 1 FROM subject_deleted_workers WHERE runtime_id=NEW.runtime_id AND worker_id=NEW.worker_id) OR EXISTS(SELECT 1 FROM subject_deleted_workers WHERE runtime_id=json_extract(NEW.record_json,'$.origin_runtime_id') AND worker_id=json_extract(NEW.record_json,'$.origin_worker_id')) BEGIN SELECT RAISE(ABORT, 'deleted Subject execution identity'); END;

CREATE TRIGGER deletion_identity_worker_execution_grants_UPDATE BEFORE UPDATE ON worker_execution_grants WHEN EXISTS(SELECT 1 FROM subject_deleted_workers WHERE runtime_id=OLD.runtime_id AND worker_id=OLD.worker_id) OR EXISTS(SELECT 1 FROM subject_deleted_workers WHERE runtime_id=json_extract(OLD.record_json,'$.origin_runtime_id') AND worker_id=json_extract(OLD.record_json,'$.origin_worker_id')) OR EXISTS(SELECT 1 FROM subject_deleted_workers WHERE runtime_id=NEW.runtime_id AND worker_id=NEW.worker_id) OR EXISTS(SELECT 1 FROM subject_deleted_workers WHERE runtime_id=json_extract(NEW.record_json,'$.origin_runtime_id') AND worker_id=json_extract(NEW.record_json,'$.origin_worker_id')) BEGIN SELECT RAISE(ABORT, 'deleted Subject execution identity'); END;

CREATE TABLE chat_conversations (
    id TEXT PRIMARY KEY,
    subject_id TEXT NOT NULL REFERENCES subjects(subject_id) ON DELETE RESTRICT,
    participant_account_id TEXT NOT NULL,
    last_user_message_id TEXT,
    create_operation_id TEXT NOT NULL,
    UNIQUE(participant_account_id, create_operation_id),
    FOREIGN KEY(id, last_user_message_id) REFERENCES chat_messages(conversation_id, id)
        DEFERRABLE INITIALLY DEFERRED
);

CREATE TABLE chat_messages (
    id TEXT PRIMARY KEY,
    conversation_id TEXT NOT NULL REFERENCES chat_conversations(id) ON DELETE RESTRICT,
    sequence INTEGER NOT NULL CHECK(sequence BETWEEN 1 AND 9007199254740991),
    sender_kind TEXT NOT NULL CHECK(sender_kind IN ('user','subject')),
    sender_id TEXT NOT NULL,
    text TEXT NOT NULL CHECK(length(CAST(text AS BLOB)) BETWEEN 1 AND 16384),
    reply_to TEXT,
    work_ref TEXT,
    operation_id TEXT NOT NULL,
    last_user_message_id TEXT,
    CHECK(sender_kind<>'user' OR (last_user_message_id IS NOT NULL AND last_user_message_id=id)),
    UNIQUE(conversation_id, sequence),
    UNIQUE(conversation_id, id),
    UNIQUE(conversation_id, sender_kind, sender_id, operation_id),
    FOREIGN KEY(conversation_id, reply_to) REFERENCES chat_messages(conversation_id, id)
        DEFERRABLE INITIALLY DEFERRED,
    FOREIGN KEY(conversation_id, last_user_message_id) REFERENCES chat_messages(conversation_id, id)
        DEFERRABLE INITIALLY DEFERRED
);

CREATE TRIGGER chat_conversation_initial_input BEFORE INSERT ON chat_conversations
WHEN NEW.last_user_message_id IS NOT NULL
BEGIN SELECT RAISE(ABORT, 'chat conversations start without user input'); END;

CREATE TRIGGER chat_conversation_identity BEFORE UPDATE ON chat_conversations
WHEN OLD.id<>NEW.id OR OLD.subject_id<>NEW.subject_id
    OR OLD.participant_account_id<>NEW.participant_account_id
    OR OLD.create_operation_id<>NEW.create_operation_id
    OR NEW.last_user_message_id IS NULL
    OR NEW.last_user_message_id IS OLD.last_user_message_id
    OR EXISTS(SELECT 1 FROM chat_messages WHERE id=NEW.last_user_message_id)
BEGIN SELECT RAISE(ABORT, 'chat conversation identity or new user identity is invalid'); END;

CREATE TRIGGER chat_messages_immutable BEFORE UPDATE ON chat_messages
BEGIN SELECT RAISE(ABORT, 'chat messages are immutable'); END;

CREATE TRIGGER chat_messages_member BEFORE INSERT ON chat_messages
WHEN NOT EXISTS(SELECT 1 FROM chat_conversations c WHERE c.id=NEW.conversation_id
    AND ((NEW.sender_kind='user' AND c.participant_account_id=NEW.sender_id)
        OR (NEW.sender_kind='subject' AND c.subject_id=NEW.sender_id))
    AND c.last_user_message_id IS NEW.last_user_message_id)
    OR (NEW.sender_kind='subject' AND NEW.last_user_message_id IS NOT NULL
        AND NOT EXISTS(SELECT 1 FROM chat_messages m WHERE m.conversation_id=NEW.conversation_id
            AND m.id=NEW.last_user_message_id AND m.sender_kind='user'))
BEGIN SELECT RAISE(ABORT, 'chat message membership or observed user identity mismatch'); END;

CREATE TRIGGER chat_conversations_deletion_fence BEFORE INSERT ON chat_conversations
WHEN EXISTS(SELECT 1 FROM subject_deletions WHERE subject_id=NEW.subject_id)
BEGIN SELECT RAISE(ABORT, 'Subject deletion has begun'); END;

CREATE TRIGGER chat_conversations_update_fence BEFORE UPDATE ON chat_conversations
WHEN EXISTS(SELECT 1 FROM subject_deletions WHERE subject_id=OLD.subject_id OR subject_id=NEW.subject_id)
BEGIN SELECT RAISE(ABORT, 'Subject deletion has begun'); END;

CREATE TRIGGER chat_messages_deletion_fence BEFORE INSERT ON chat_messages
WHEN EXISTS(SELECT 1 FROM subject_deletions d JOIN chat_conversations c ON c.subject_id=d.subject_id
    WHERE c.id=NEW.conversation_id)
BEGIN SELECT RAISE(ABORT, 'Subject deletion has begun'); END;

CREATE TRIGGER chat_messages_retained BEFORE DELETE ON chat_messages
WHEN NOT EXISTS(SELECT 1 FROM subject_deletions d JOIN chat_conversations c ON c.subject_id=d.subject_id
    WHERE c.id=OLD.conversation_id)
BEGIN SELECT RAISE(ABORT, 'chat messages are retained until Subject erasure'); END;

CREATE TRIGGER chat_conversations_retained BEFORE DELETE ON chat_conversations
WHEN NOT EXISTS(SELECT 1 FROM subject_deletions WHERE subject_id=OLD.subject_id)
BEGIN SELECT RAISE(ABORT, 'chat conversations are retained until Subject erasure'); END;

CREATE TABLE subject_creation_receipts (
            operation_id TEXT PRIMARY KEY CHECK(length(operation_id)>0),
            subject_id TEXT NOT NULL UNIQUE,
            request_fingerprint TEXT NOT NULL
        );

CREATE TABLE chat_conversation_references (
    number INTEGER PRIMARY KEY AUTOINCREMENT,
    conversation_id TEXT NOT NULL UNIQUE REFERENCES chat_conversations(id) ON DELETE CASCADE
);

CREATE TRIGGER chat_conversation_reference_insert AFTER INSERT ON chat_conversations
BEGIN
    INSERT INTO chat_conversation_references(conversation_id) VALUES (NEW.id);
END;
