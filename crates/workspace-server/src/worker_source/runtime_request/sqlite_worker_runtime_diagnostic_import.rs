//! Preserve diagnostics and retired verification evidence without using it as authority.

use super::{Kind, Source, Table};

pub(super) const PROJECTION_DIAGNOSTICS: &str = "worker_registry_projection_diagnostics";

pub(super) const TABLES: &[Table] = &[
    table!(worker_orphan_diagnostics: diagnostic_id Text, workspace_id Text, runtime_id Text, worker_id Text, category Text, detail Text, observed_at Text),
    table!(worker_registry_projection_diagnostics: diagnostic_id Int, workspace_id Text, runtime_id Text, worker_id Text, reason Text, observed_at Text),
    table!(workspace_runtime_binding_verification_archive: workspace_id Text, runtime_id Text, binding_id Text, state Text, workspace_key_id Text, workspace_public_key_fingerprint Text, workspace_trust_id Text, updated_at Text),
    table!(workspace_runtime_verification_archive: workspace_id Text, runtime_id Text, binding_id Text, workspace_key_id Text, workspace_public_key_fingerprint Text, workspace_trust_id Text, runtime_public_key_fingerprint Text, challenge_id Text, state Text, last_outcome Text, verified_at Text, checked_at Text),
    table!(legacy_projection_diagnostic_allocator, Source::ProjectionDiagnosticWatermark; singleton Bool, sqlite_high_watermark Int),
];
