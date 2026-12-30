//! Retain Repository SSH access and its operation fence as one catalog slice.
//! Legacy receipts (including deletions) do not recreate resources or authorize
//! attempts. The audit row supplies operation status for non-legacy receipts.

use super::{Kind, Source, Table};

pub(super) const TABLES: &[Table] = &[
    table!(repository_secret_operations: workspace_id Text, operation_id Text, request_fingerprint Text, resource_kind Text, resource_id Text, result_operation_id Text, created_at Text),
    table!(repository_secret_legacy_receipts: workspace_id Text, operation_id Text, request_fingerprint Text, resource_kind Text, resource_id Text, legacy_result_counter Int, created_at Text, mutation_kind Text, legacy_expected_counter Int, expected_operation_id Text, expected_key_fingerprint Text),
    table!(repository_secret_audit_events: workspace_id Text, event_id Text, kind Text, resource_id Text, operation_id Text, actor_account_id Text, created_at Text),
    table!(repository_ssh_credentials: workspace_id Text, credential_id Text, name Text, public_key_algorithm Text, public_key_fingerprint Text, current_operation_id Text, status Text, created_at Text, rotated_at Text),
    table!(repository_ssh_credential_keys: workspace_id Text, credential_id Text, operation_id Text, public_key_algorithm Text, public_key_fingerprint Text, created_at Text),
    table!(server_secret_objects: workspace_id Text, secret_id Text, operation_id Text, purpose Text, encryption_algorithm Text, nonce Bytes, ciphertext Bytes, created_at Text),
    table!(repository_ssh_host_trusts: workspace_id Text, host_trust_id Text, hostname Text, port Int32, key_algorithm Text, host_key Text, fingerprint Text, current_operation_id Text, created_at Text, updated_at Text),
    table!(repository_ssh_host_trust_keys: workspace_id Text, host_trust_id Text, operation_id Text, hostname Text, port Int32, key_algorithm Text, host_key Text, fingerprint Text, created_at Text),
];
