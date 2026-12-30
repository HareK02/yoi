//! The catalog owns decisions and lifecycle receipts, not the Subject body,
//! creation source or Journal pins. Never synthesize these from catalog rows.

use std::collections::{BTreeMap, BTreeSet};

use rusqlite::{Connection, OptionalExtension};
use server_api::{
    authorization::{CurrentSubjectPolicy, SubjectPolicySource, validate_authorization_identifier},
    subject_policy::{
        SubjectPermissionPolicyAction, SubjectPermissionPolicyMutation,
        SubjectPermissionPolicyMutationResponse,
    },
};

#[cfg(all(feature = "test-support", feature = "postgres-catalog-validation"))]
use super::super::{super::drive::Placement, HostFeaturePlacement};
use super::{decode_worker_json as decode, reject};
use crate::{Result, policy_config::AdoptedSubjectPolicy, subject_policy as policy};
#[cfg(all(feature = "test-support", feature = "postgres-catalog-validation"))]
use std::path::Path;

// Verify both the backup's Host catalog identity and every supplied Subject
// store's identity against completed ownership in that same physical root.
#[cfg(all(feature = "test-support", feature = "postgres-catalog-validation"))]
pub(super) fn verify_placement(
    data_root: &Path,
    archive: &Path,
    native: &[subjektiv::SubjektivStore],
) -> Result<Placement> {
    let missing = || {
        reject("SQLite Host catalog, archive, or native Subject placement could not be verified")
    };
    let host = HostFeaturePlacement::new(data_root.into()).map_err(|_| missing())?;
    host.verify_cutover_source(archive).map_err(|_| missing())?;
    let mut registration = None;
    for store in native {
        let scope = host
            .workspace_storage(store.scope_id())
            .map_err(|_| missing())?;
        let registration = match &registration {
            Some(registration) => registration,
            None => registration
                .insert(subjektiv::SubjektivStore::register(&scope).map_err(|_| missing())?),
        };
        let expected = scope
            .existing_identity(registration)
            .map_err(|_| missing())?;
        if store.database_identity().map_err(|_| missing())?
            != subjektiv::DatabaseIdentity::from(&expected)
        {
            return Err(missing());
        }
    }
    Ok(host.binding())
}

use crate::{FeatureStorage, sqlite_import_files::SealedCopy};
use subjektiv::{SubjektivStore, permissions::PermissionAuthorityGuard};

/// The Host transfer already fences the stopped catalog. Keep all native
/// copies and recheck their original paths alongside the catalog and owner
/// ledger; never open the original Subject store in migration mode.
pub(super) struct CapturedSubjects<'a> {
    storage: &'a FeatureStorage,
    owner: &'a SealedCopy,
    copies: Vec<SealedCopy>,
}

impl<'a> CapturedSubjects<'a> {
    pub(super) fn new(storage: &'a FeatureStorage, owner: &'a SealedCopy) -> Self {
        Self {
            storage,
            owner,
            copies: Vec::new(),
        }
    }

    fn read(
        &mut self,
        workspace: &str,
        inspect: impl FnOnce(&PermissionAuthorityGuard<'_>) -> subjektiv::Result<Result<()>>,
    ) -> Result<()> {
        let unavailable =
            || reject("cannot verify original native Subject store in the retained Host placement");
        let scope = self
            .storage
            .workspace(workspace)
            .map_err(|_| unavailable())?;
        let feature = subjektiv::SUBJEKTIV_FEATURE_ID;
        let path = scope
            .database_path_for_capture(feature)
            .map_err(|_| unavailable())?;
        let copy = SealedCopy::capture(&path, false)?;
        let snapshot = copy.read_sealed()?;
        scope
            .verify_captured_database(
                feature,
                &self.owner.read_sealed()?,
                &snapshot,
                copy.device_inode(),
            )
            .map_err(|_| unavailable())?;
        SubjektivStore::read_captured_permission_authority(&snapshot, workspace, inspect)
            .map_err(|_| unavailable())??;
        self.copies.push(copy);
        Ok(())
    }

    pub(super) fn recheck(&self) -> Result<()> {
        self.copies.iter().try_for_each(SealedCopy::recheck)
    }
}

pub(super) fn validate(
    conn: &Connection,
    native: &[subjektiv::SubjektivStore],
    mut captured: Option<&mut CapturedSubjects<'_>>,
    active_start_subjects: &BTreeMap<String, BTreeSet<String>>,
) -> Result<()> {
    for (sql, reason) in [
        ("SELECT EXISTS(SELECT 1 FROM subject_create_recoveries WHERE completed=0)",
         "pending SQLite Subject create recovery cannot be resumed by the importer"),
        ("SELECT EXISTS(SELECT 1 FROM subject_worker_releases WHERE completed=0 AND cancelled=0)",
         "pending SQLite Subject release cannot be resumed by the importer"),
        ("SELECT EXISTS(SELECT 1 FROM subject_worker_releases WHERE recording_json IS NOT NULL)",
         "SQLite Subject release recording requires native Journal handoff and pin reconciliation"),
        ("SELECT EXISTS(SELECT 1 FROM subject_create_recoveries s WHERE NOT EXISTS (
             SELECT 1 FROM worker_create_reservations r
             WHERE (r.workspace_id,r.runtime_id,r.worker_id,r.singleton_key,r.singleton_generation,r.create_fingerprint)=
                   (s.workspace_id,s.runtime_id,s.worker_id,s.singleton_key,s.singleton_generation,s.create_fingerprint)
               AND r.state='removed') OR length(s.create_fingerprint)=0)",
         "SQLite Subject create recovery does not match its removed reservation"),
        ("SELECT EXISTS(SELECT 1 FROM subject_worker_releases s WHERE NOT EXISTS (
             SELECT 1 FROM worker_create_reservations r
             WHERE (r.workspace_id,r.runtime_id,r.worker_id,r.singleton_key,r.singleton_generation)=
                   (s.workspace_id,s.runtime_id,s.worker_id,s.singleton_key,s.singleton_generation)
               AND (s.cancelled=1 OR r.state='removed'))
             OR (s.completed=1 AND s.proof IS NULL)
             OR NOT EXISTS(SELECT 1 FROM workspace_runtime_bindings b
                WHERE (b.workspace_id,b.runtime_id,b.binding_id)=(s.workspace_id,s.runtime_id,s.binding_id)))",
         "SQLite Subject release reservation, proof or Runtime binding cannot be reconciled"),
        ("SELECT EXISTS(SELECT 1 FROM (
             SELECT workspace_id,runtime_id,worker_id FROM subject_create_recoveries
             UNION SELECT workspace_id,runtime_id,worker_id FROM subject_worker_releases WHERE completed=1
           ) s WHERE EXISTS(SELECT 1 FROM worker_registry w
               WHERE (w.workspace_id,w.runtime_id,w.worker_id)=(s.workspace_id,s.runtime_id,s.worker_id))
           OR EXISTS(SELECT 1 FROM core_worker_execution_grants g
               WHERE (g.workspace_id,g.runtime_id,g.worker_id)=(s.workspace_id,s.runtime_id,s.worker_id) AND g.revoked<>1))",
         "SQLite terminal Subject lifecycle evidence contradicts live Worker facts"),
    ] {
        if conn.query_row(sql, [], |r| r.get::<_, bool>(0))? {
            return Err(reject(reason));
        }
    }

    let mut workspaces = active_start_subjects.clone();
    let mut subjects = conn.prepare(
        "SELECT workspace_id, subject_id FROM workspace_configuration_policies
         UNION SELECT workspace_id, subject_id FROM subject_permission_operations
         UNION SELECT workspace_id, subject_id FROM subject_permission_enrollments
         UNION SELECT workspace_id, subject_id FROM subject_permission_tombstones",
    )?;
    for row in subjects.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))? {
        let (workspace, subject) = row?;
        identifier(&subject)?;
        workspaces.entry(workspace).or_default().insert(subject);
    }
    let mut leases = conn.prepare(
        "SELECT workspace_id,singleton_key,operation_id FROM subject_create_recoveries
         UNION SELECT workspace_id,singleton_key,operation_id FROM subject_worker_releases",
    )?;
    for row in leases.query_map([], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
        ))
    })? {
        let (workspace, key, operation) = row?;
        let subject = key
            .strip_prefix(subjektiv::SUBJECT_WORKER_SINGLETON_PREFIX)
            .ok_or_else(|| reject("invalid SQLite Subject singleton key"))?;
        identifier(subject)?;
        identifier(&operation)?;
        workspaces
            .entry(workspace)
            .or_default()
            .insert(subject.into());
    }
    // The stopped-source path can inspect the original native placement even
    // for deletion rows without policy/lease history. The data-only archive
    // path still supports retaining standalone Backend tables as evidence;
    // it never treats those rows as proof of native completion.
    if captured.is_some() {
        let mut deletions =
            conn.prepare("SELECT workspace_id,subject_id FROM subject_deletions")?;
        for row in
            deletions.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?
        {
            let (workspace, subject) = row?;
            identifier(&subject)?;
            workspaces.entry(workspace).or_default().insert(subject);
        }
    }
    for (workspace, subjects) in workspaces {
        let inspect = |guard: &PermissionAuthorityGuard<'_>| {
            Ok(subjects.iter().try_for_each(|subject| {
                let has_active_start = active_start_subjects
                    .get(&workspace)
                    .is_some_and(|starts| starts.contains(subject));
                validate_subject(conn, guard, &workspace, subject, has_active_start)
            }))
        };
        if let Some(captured) = captured.as_deref_mut() {
            captured.read(&workspace, inspect)?;
        } else {
            let mut stores = native.iter().filter(|s| s.scope_id() == workspace);
            let store = stores.next().filter(|_| stores.next().is_none()).ok_or_else(|| {
                reject("SQLite Subject rows require exactly one original native Subject store per Workspace")
            })?;
            let identity = store
                .database_identity()
                .map_err(|_| reject("SQLite native Subject store identity unavailable"))?;
            store
                .with_permission_authority_guard(&identity, inspect)
                .map_err(|_| reject("SQLite native Subject authority could not be inspected"))??;
        }
    }
    Ok(())
}

fn identifier(value: &str) -> Result<()> {
    validate_authorization_identifier(value).map_err(|_| reject("invalid SQLite Subject identity"))
}

fn validate_subject(
    conn: &Connection,
    guard: &PermissionAuthorityGuard<'_>,
    workspace: &str,
    subject: &str,
    has_active_start: bool,
) -> Result<()> {
    let backend: Option<(String, bool, bool)> = conn
        .query_row(
            "SELECT operation_id,completed,jobs_erased FROM subject_deletions
             WHERE workspace_id=?1 AND subject_id=?2",
            [workspace, subject],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    let native = guard.subject_deletion_evidence(subject).map_err(|_| {
        reject("SQLite native Subject deletion evidence is inconsistent or unavailable")
    })?;
    match (native, backend) {
        (None, None) => {
            if has_active_start {
                guard.require_active_subject(subject).map_err(|_| {
                    reject("SQLite native Subject Body Start source is missing or inactive")
                })?;
            }
            let source = guard.subject_permission_enrollment(subject).map_err(|_| {
                reject("SQLite native Subject is missing or its enrollment source is unavailable")
            })?;
            validate_policy_history(conn, workspace, subject, source)
        }
        (Some((receipt, source)), Some((operation, complete, jobs_erased))) => {
            identifier(&operation)?;
            if receipt.subject_id != subject
                || receipt.operation_id != operation
                || (complete && !jobs_erased)
                || (receipt.completed && !complete)
            {
                return Err(reject(
                    "SQLite native and Backend Subject deletion receipts disagree",
                ));
            }
            if has_active_start {
                // A nonterminal Body Start can predate the deletion fence. It
                // is retention evidence only if Backend prepare snapshotted
                // each exact Worker; it cannot survive Backend completion.
                let singleton = subjektiv::subject_worker_singleton_key(subject)
                    .map_err(|_| reject("invalid SQLite Subject singleton key"))?;
                let missing: bool = conn.query_row(
                    "SELECT EXISTS(SELECT 1 FROM worker_create_reservations r
                     WHERE r.workspace_id=?1 AND r.singleton_key=?3 AND r.state<>'removed'
                       AND NOT EXISTS (SELECT 1 FROM subject_deletion_workers w
                         WHERE w.workspace_id=r.workspace_id AND w.subject_id=?2
                           AND (w.runtime_id,w.worker_id)=(r.runtime_id,r.worker_id)))",
                    rusqlite::params![workspace, subject, singleton],
                    |r| r.get(0),
                )?;
                if complete || missing {
                    return Err(reject(
                        "SQLite Subject Body Start contradicts the Backend deletion inventory",
                    ));
                }
            }
            if complete {
                // Backend finish removes *all* policy history before native finish.
                // Its durable midpoint with a still-pending native receipt is valid.
                // Terminal create/release history is validated separately above.
                let has_policy: bool = conn.query_row(
                    "SELECT EXISTS(SELECT 1 FROM workspace_configuration_policies WHERE workspace_id=?1 AND subject_id=?2
                     UNION ALL SELECT 1 FROM subject_permission_operations WHERE workspace_id=?1 AND subject_id=?2
                     UNION ALL SELECT 1 FROM subject_permission_enrollments WHERE workspace_id=?1 AND subject_id=?2
                     UNION ALL SELECT 1 FROM subject_permission_tombstones WHERE workspace_id=?1 AND subject_id=?2)",
                    [workspace, subject],
                    |r| r.get(0),
                )?;
                if has_policy {
                    return Err(reject(
                        "SQLite Backend Subject deletion completion retains Subject policy rows",
                    ));
                }
                Ok(())
            } else {
                // Native begin fences authority, not the immutable enrollment
                // evidence used to verify the retained (non-authorizing) policy.
                validate_policy_history(conn, workspace, subject, source)
            }
        }
        _ => Err(reject(
            "SQLite native and Backend Subject deletion receipts disagree",
        )),
    }
}

fn validate_policy_history(
    conn: &Connection,
    workspace: &str,
    subject: &str,
    source: Option<SubjectPolicySource>,
) -> Result<()> {
    let row: (Option<String>, Option<String>, Option<String>) = conn.query_row(
        "SELECT
          (SELECT policy_json FROM workspace_configuration_policies WHERE workspace_id=?1 AND subject_id=?2),
          (SELECT change_id FROM subject_permission_tombstones WHERE workspace_id=?1 AND subject_id=?2),
          (SELECT source_json FROM subject_permission_enrollments WHERE workspace_id=?1 AND subject_id=?2)",
        [workspace, subject], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )?;
    let (raw, removed, enrolled) = row;
    let current = policy::decode_current(subject, raw.as_deref())
        .map_err(|_| reject("invalid SQLite current Subject policy or identity"))?;
    let mismatch = || reject("SQLite Subject policy history does not match its current decision");
    if current.is_some() && removed.is_some() {
        return Err(mismatch());
    }
    if let Some(current) = &current {
        identifier(&current.change_id)?;
        // Reuse the old configuration decoder/resolver. No Plugin material is
        // admitted by this importer, so unresolved references stop conversion.
        let workspace_id = feature_permissions::WorkspaceId::parse(workspace)
            .map_err(|_| reject("invalid SQLite Subject Workspace identity"))?;
        let builtin = worker::feature::permissions::builtin_permission_registry(workspace_id)
            .map_err(|_| reject("SQLite Subject built-in permission catalog unavailable"))?;
        let host = policy::configured_host(conn, workspace, builtin.host()).map_err(|_| {
            reject("SQLite Subject policy requires the matching Workspace configuration")
        })?;
        policy::validate_policy(&host, current)
            .map_err(|_| reject("SQLite Subject policy has unresolved permission references"))?;
    }
    if let Some(removed) = &removed {
        identifier(removed)?;
    }
    let mut initial = None;
    if let Some(enrolled) = &enrolled {
        let saved: SubjectPolicySource =
            decode(enrolled, "subject_permission_enrollments.source_json")?;
        if Some(&saved) != source.as_ref() {
            return Err(reject(
                "SQLite Subject enrollment differs from its native creation source",
            ));
        }
        if let SubjectPolicySource::Feature(policy) = saved {
            identifier(&policy.change_id)?;
            initial = Some(project(subject, &policy));
        }
    }
    // Mutation receipts describe one CAS chain. Walk backwards from the
    // current decision; enrollment can be observed *after* an explicit edit,
    // so either a creation policy or an initially unset state may be the root.
    let mut history = BTreeMap::new();
    let mut sql = conn.prepare(
        "SELECT operation_id,account_id,request_json,result_json
        FROM subject_permission_operations WHERE workspace_id=?1 AND subject_id=?2",
    )?;
    for row in sql.query_map([workspace, subject], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
            r.get::<_, String>(3)?,
        ))
    })? {
        let (operation, actor, request, receipt) = row?;
        identifier(&operation)?;
        identifier(&actor)?;
        let request: SubjectPermissionPolicyMutation =
            decode(&request, "subject_permission_operations.request_json")?;
        let response: SubjectPermissionPolicyMutationResponse =
            decode(&receipt, "subject_permission_operations.result_json")?;
        let change = response.change_id.ok_or_else(mismatch)?;
        identifier(&change)?;
        if let Some(previous) = &request.expected_change_id {
            identifier(previous)?;
        }
        let consistent = match (&request.action, &response.policy) {
            (SubjectPermissionPolicyAction::Remove, None) => true,
            (
                SubjectPermissionPolicyAction::Replace {
                    execution,
                    delegation,
                },
                Some(policy),
            ) => {
                policy.change_id == change
                    && &policy.execution == execution
                    && &policy.delegation == delegation
            }
            _ => false,
        };
        if operation != request.operation_id
            || !consistent
            || history
                .insert(
                    change,
                    (
                        request.expected_change_id,
                        response.policy.map(|p| project(subject, &p)),
                    ),
                )
                .is_some()
        {
            return Err(mismatch());
        }
    }
    let mut head = current.as_ref().map(|p| p.change_id.clone()).or(removed);
    if let Some((previous, saved)) = head.as_ref().and_then(|id| history.remove(id)) {
        if saved != current {
            return Err(mismatch());
        }
        head = previous;
    } else if current.is_some() || head.is_some() || enrolled.is_some() {
        if current != initial
            || head != initial.as_ref().map(|p| p.change_id.clone())
            || head.is_none()
        {
            return Err(mismatch());
        }
    }
    while let Some((previous, _)) = head.as_ref().and_then(|id| history.remove(id)) {
        head = previous;
    }
    if !history.is_empty() || (head.is_some() && head != initial.map(|p| p.change_id)) {
        return Err(mismatch());
    }
    Ok(())
}

fn project(subject: &str, policy: &CurrentSubjectPolicy) -> CurrentSubjectPolicy {
    AdoptedSubjectPolicy::from_current(subject, policy).current()
}
