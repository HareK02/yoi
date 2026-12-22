-- Only new Account Worker removal admissions can establish that retention
-- has not been sent. Never infer this for a pre-v13 executing removal.
ALTER TABLE yoi_catalog.worker_removal_operations
    ADD COLUMN dispatch_phase TEXT NOT NULL DEFAULT 'legacy_completed_only'
    CHECK (dispatch_phase IN ('legacy_completed_only', 'initial_freeze', 'retry_freeze', 'retention_claimed')),
    ADD CONSTRAINT worker_removal_dispatch_matches_state
    CHECK (state = 'executing' OR dispatch_phase IN ('legacy_completed_only', 'retention_claimed'));
