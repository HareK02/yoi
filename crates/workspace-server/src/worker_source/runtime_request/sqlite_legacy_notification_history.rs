//! Exact projections of SQLite v157 notification delivery history. These are
//! offline import targets, never a source of work, delivery receipts for new
//! sends, or current Worker/Runtime authority.

use super::{Kind, Source, Table};

pub(super) const FAILURES: &str = "notification_failures";
pub(super) const PREPARATION_FAILURES: &str = "notification_source_preparation_failures";
pub(super) const FAILURE_SEQUENCE: &str = "yoi_catalog.legacy_notification_failures_sequence_seq";
pub(super) const PREPARATION_FAILURE_SEQUENCE: &str =
    "yoi_catalog.legacy_notification_source_preparation_failures_sequence_seq";

// Load after notification_sources and notification_decisions. The archive's
// two sqlite_sequence entries above are independent of each other, the source
// allocator, notification_decisions.last_offered and the source offer clock.
// In particular, an empty failure table can still have a nonzero watermark.
//
// Preserve the saved target JSON as text. Job requests use a fixed Worker ref;
// their authorization snapshot and ACK additionally retain the binding ID.
// Other routes can pin the binding at request time. Do not substitute a current
// target or require a live Worker, a decision for source-only evidence, an ACK
// for a request, or a request for a delivery failure.
pub(super) const TABLES: &[Table] = &[
    table!(legacy_notification_requests, Source::Table("notification_requests");
        workspace_id Text, delivery_id Text, content Text, target_json Text),
    table!(legacy_notification_acknowledgements, Source::Table("notification_acknowledgements");
        workspace_id Text, delivery_id Text, target_json Text),
    table!(legacy_notification_job_targets, Source::Table("notification_job_targets");
        workspace_id Text, delivery_id Text, target_json Text),
    table!(legacy_notification_failures, Source::Table(FAILURES);
        sequence Int, workspace_id Text, delivery_id Text, code Text, recorded_at Text),
    table!(legacy_notification_source_offers, Source::Table("notification_source_offers");
        source_sequence Int, last_offered Int),
    table!(legacy_notification_source_preparation_failures, Source::Table(PREPARATION_FAILURES);
        sequence Int, source_sequence Int, code Text, recorded_at Text),
];
