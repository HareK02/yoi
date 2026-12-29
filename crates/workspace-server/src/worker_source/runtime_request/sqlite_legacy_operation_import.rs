//! Retain active key holds and pre-cutover Restore caller evidence. Neither
//! admits an operation; no Runtime is contacted during conversion.

use super::{Kind, Source, Table};

pub(super) const TABLES: &[Table] = &[
    table!(workdir_create_credential_retentions: workspace_id Text, operation_id Text, ordinal Int, credential_id Text, credential_fingerprint Text, credential_operation_id Text),
    table!(legacy_worker_restore_intents, Source::Table("worker_restore_intents"); workspace_id Text, runtime_id Text, worker_id Text, domain_key Text, request_id Text, expected_token Text, settled Bool),
];
