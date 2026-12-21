//! Core grants follow the issuing Subject, not its replaceable body. Immutable
//! policy mutation receipts prove uninterrupted authority from the issuance CAS
//! identity; the current policy alone cannot distinguish regrant from continuity.
use super::*;
use rusqlite::OptionalExtension;
use server_api::authorization::CurrentSubjectPolicy as CanonicalPolicy;

impl WorkerAuthorityView {
    pub(super) fn continuous_subject_policies(
        &self,
        subject_id: &str,
        source_change_id: &str,
    ) -> ApiResult<Vec<CanonicalPolicy>> {
        // Keep Subject existence/retirement checks, without demanding that the
        // historical issuer still owns a body (or even remains a live Worker).
        let Some(CurrentSubjectPolicy::Canonical(current)) = self.policy(subject_id)? else {
            return Err(denied("Subject delegation authority is unset"));
        };
        if current.change_id == source_change_id {
            return Ok(vec![current]);
        }
        let records = self.config_store.with_conn(|connection| {
            let transaction = connection.unchecked_transaction()?;
            let raw: Option<String> = transaction.query_row(
                "SELECT policy_json FROM workspace_configuration_policies WHERE workspace_id=?1 AND subject_id=?2",
                rusqlite::params![self.workspace_id, subject_id],
                |row| row.get(0),
            ).optional()?;
            let observed = raw.map(|raw| {
                serde_json::from_str::<crate::policy_config::AdoptedSubjectPolicy>(&raw)
                    .map(|policy| policy.current())
                    .map_err(|error| Error::RegistryInconsistency(error.to_string()))
            }).transpose()?;
            if observed.as_ref() != Some(&current) {
                return Err(Error::WorkspacePermissionDenied(
                    "Subject policy changed during continuity observation".into(),
                ));
            }
            let mut statement = transaction.prepare(
                "SELECT request_json,result_json FROM subject_permission_operations WHERE workspace_id=?1 AND subject_id=?2",
            )?;
            let rows = statement.query_map(rusqlite::params![self.workspace_id, subject_id], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })?;
            rows.collect::<rusqlite::Result<Vec<_>>>().map_err(Into::into)
        })?;
        Ok(crate::subject_policy::continuous_policies(
            subject_id,
            source_change_id,
            current,
            records,
        )?)
    }
}
