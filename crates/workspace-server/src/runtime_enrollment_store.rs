//! Immutable enrollment requests and atomic approval receipts. Current binding
//! liveness is a projection, never a reason to replay a terminal mutation.
use super::*;
use chrono::Utc;
use server_api::{
    RuntimeEnrollment, RuntimeEnrollmentDecision, RuntimeEnrollmentIntent, RuntimeEnrollmentState,
    runtime_enrollment_id,
};

pub(super) const MIGRATION_NAME: &str = "Immutable Runtime enrollment intents and atomic decisions";
const SCHEMA: &str = include_str!("runtime_enrollment_schema.sql");
const ENROLLMENT_LIFETIME: i64 = server_api::RUNTIME_ENROLLMENT_LIFETIME_SECONDS;
pub(crate) const RECEIPT_RETENTION: i64 = 7 * 24 * 3600;

pub(super) fn migrate(conn: &Connection) -> Result<()> {
    if !conn.is_autocommit() || current_schema_version(conn)? != 149 {
        return Err(Error::Store(
            "Runtime enrollment migration requires schema 149".into(),
        ));
    }
    let tx = rusqlite::Transaction::new_unchecked(conn, TransactionBehavior::Exclusive)?;
    storage_formats::verify_history(&tx, 149)?;
    tx.execute_batch(SCHEMA)?;
    tx.execute(
        "INSERT INTO __yoi_schema_migrations(version,name) VALUES(150,?1)",
        [MIGRATION_NAME],
    )?;
    storage_formats::verify_history(&tx, 150)?;
    tx.commit()?;
    Ok(())
}

impl SqliteWorkspaceStore {
    pub fn submit_runtime_enrollment(
        &self,
        intent: RuntimeEnrollmentIntent,
    ) -> Result<RuntimeEnrollment> {
        self.submit_runtime_enrollment_at(intent, Utc::now().timestamp())
    }

    fn submit_runtime_enrollment_at(
        &self,
        intent: RuntimeEnrollmentIntent,
        now: i64,
    ) -> Result<RuntimeEnrollment> {
        validate_identifier("workspace_id", &intent.workspace_id)?;
        let id = runtime_enrollment_id(&intent);
        self.with_conn_mut(|conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let now = maintain_on_conn(&tx, &intent.workspace_id, now)?;
            // Saved retries survive admission pressure, but retention is finite.
            if let Some(saved) = get_on_conn(&tx, &intent.workspace_id, &id)? {
                if saved.intent != intent {
                    return Err(Error::InvalidInput("Runtime enrollment intent mismatch".into()));
                }
                tx.commit()?;
                return Ok(saved);
            }
            let expires = validate_new_intent(&intent, now)?;
            require_current_signer(&tx, &intent)?;
            let (pending, retained): (i64, i64) = tx.query_row(
                "SELECT COALESCE(SUM(state = 'pending'), 0), COUNT(*) FROM runtime_enrollments WHERE workspace_id = ?1",
                [&intent.workspace_id], |row| Ok((row.get(0)?, row.get(1)?)),
            )?;
            if retained >= 1000 {
                tx.execute("DELETE FROM runtime_enrollments WHERE workspace_id=?1 AND expires_at_unix<=?2", params![intent.workspace_id, now])?;
            }
            let retained: i64 = tx.query_row("SELECT COUNT(*) FROM runtime_enrollments WHERE workspace_id=?1", [&intent.workspace_id], |row| row.get(0))?;
            if pending >= 100 || retained >= 1000 {
                return Err(Error::InvalidInput("Runtime enrollment storage limit reached".into()));
            }
            let json = serde_json::to_string(&intent).map_err(|e| Error::Store(e.to_string()))?;
            tx.execute(
                "INSERT INTO runtime_enrollments(workspace_id,enrollment_id,intent_json,state,expires_at_unix) VALUES(?1,?2,?3,'pending',?4)",
                params![intent.workspace_id, id, json, expires],
            )?;
            let result = get_on_conn(&tx, &intent.workspace_id, &id)?.expect("inserted enrollment");
            tx.commit()?;
            Ok(result)
        })
    }

    pub fn get_runtime_enrollment(
        &self,
        workspace_id: &str,
        id: &str,
    ) -> Result<Option<RuntimeEnrollment>> {
        self.with_conn_mut(|conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            maintain_on_conn(&tx, workspace_id, Utc::now().timestamp())?;
            let result = get_on_conn(&tx, workspace_id, id)?;
            tx.commit()?;
            Ok(result)
        })
    }

    pub fn list_pending_runtime_enrollments(
        &self,
        workspace_id: &str,
    ) -> Result<Vec<RuntimeEnrollment>> {
        self.with_conn_mut(|conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            maintain_on_conn(&tx, workspace_id, Utc::now().timestamp())?;
            let mut stmt = tx.prepare(
                "SELECT enrollment_id FROM runtime_enrollments WHERE workspace_id=?1 AND state='pending' ORDER BY enrollment_id LIMIT 100",
            )?;
            let ids = stmt.query_map([workspace_id], |row| row.get::<_, String>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            let result = ids.into_iter().map(|id| get_on_conn(&tx, workspace_id, &id)?
                .ok_or_else(|| Error::Store("Runtime enrollment disappeared during read".into())))
                .collect::<Result<Vec<_>>>()?;
            drop(stmt);
            tx.commit()?;
            Ok(result)
        })
    }

    pub fn decide_runtime_enrollment(
        &self,
        workspace_id: &str,
        id: &str,
        decision: RuntimeEnrollmentDecision,
        actor_account_id: &str,
        binding: Option<WorkspaceRuntimeBinding>,
    ) -> Result<RuntimeEnrollment> {
        validate_identifier("actor_account_id", actor_account_id)?;
        self.with_conn_mut(|conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            require_enrollment_owner_on_conn(&tx, workspace_id, actor_account_id)?;
            maintain_on_conn(&tx, workspace_id, Utc::now().timestamp())?;
            let saved = get_on_conn(&tx, workspace_id, id)?
                .ok_or_else(|| Error::InvalidInput("Runtime enrollment not found".into()))?;
            // A competing decision or a replay cannot revive a revoked/deleted binding.
            if saved.state != RuntimeEnrollmentState::Pending {
                tx.commit()?;
                return Ok(saved);
            }
            let (state, binding_id) = match decision {
                RuntimeEnrollmentDecision::Reject => ("rejected", None),
                RuntimeEnrollmentDecision::Approve => {
                    require_current_signer(&tx, &saved.intent)?;
                    let mut binding = binding.ok_or_else(|| Error::InvalidInput(
                        "Runtime enrollment approval requires its exact saved binding intent".into(),
                    ))?;
                    normalize_workspace_runtime_binding_key(&mut binding)?;
                    if binding.revoked_at.is_some() || !binding_matches_intent(&binding, &saved.intent)? {
                        return Err(Error::InvalidInput("Runtime enrollment approval binding does not match saved intent".into()));
                    }
                    let (_, binding) = put_workspace_runtime_binding_key_on_conn(
                        &tx, binding, None, actor_account_id,
                    )?;
                    ("approved", Some(binding.binding_id))
                }
            };
            tx.execute(
                "UPDATE runtime_enrollments SET state=?3,binding_id=?4 WHERE workspace_id=?1 AND enrollment_id=?2",
                params![workspace_id, id, state, binding_id],
            )?;
            let result = get_on_conn(&tx, workspace_id, id)?.expect("saved enrollment");
            tx.commit()?;
            Ok(result)
        })
    }
}

pub(crate) fn validate_new_intent(intent: &RuntimeEnrollmentIntent, now: i64) -> Result<i64> {
    let expires = intent_deadline(intent)?;
    if expires <= now || !intent_deadline_within_future_window(expires, now) {
        return Err(Error::InvalidInput(
            "Runtime enrollment intent expired or is future dated; a fresh proof cannot renew it"
                .into(),
        ));
    }
    validate_identifier("workspace_key_id", &intent.workspace_key_id)?;
    validate_identifier("runtime_id", &intent.public_bundle.identity_id)?;
    validate_runtime_base_url(&intent.endpoint)?;
    normalize_runtime_public_key(&intent.public_bundle.public_key)?;
    if let Some(name) = &intent.display_name {
        validate_non_empty("runtime display_name", name)?;
    }
    Ok(expires)
}

// The same upper bound also holds for retained decisions: the saved clock
// only advances after a valid intent is first admitted.
pub(crate) fn intent_deadline_within_future_window(expires: i64, now: i64) -> bool {
    expires <= now.saturating_add(ENROLLMENT_LIFETIME + 30)
}

// The immutable intent time is renewed only by an explicit new intent, not a proof retry.
pub(crate) fn intent_deadline(intent: &RuntimeEnrollmentIntent) -> Result<i64> {
    let requested = chrono::DateTime::parse_from_rfc3339(&intent.requested_at)
        .map_err(|_| Error::InvalidInput("Invalid enrollment requested_at".into()))?;
    if requested.to_rfc3339_opts(chrono::SecondsFormat::Secs, true) != intent.requested_at {
        return Err(Error::InvalidInput(
            "Enrollment requested_at must be canonical UTC seconds".into(),
        ));
    }
    requested
        .timestamp()
        .checked_add(ENROLLMENT_LIFETIME)
        .ok_or_else(|| Error::InvalidInput("Enrollment deadline overflow".into()))
}

// The one-row clock high-water survives pruning and clock rollback: deleted intents
// cannot become admissible again. No per-intent tombstones or new owner API are needed.
fn maintain_on_conn(conn: &Connection, workspace: &str, now: i64) -> Result<i64> {
    conn.execute("INSERT INTO runtime_enrollment_clock(workspace_id,observed_at_unix) VALUES(?1,?2) ON CONFLICT(workspace_id) DO UPDATE SET observed_at_unix=MAX(observed_at_unix,excluded.observed_at_unix)", params![workspace, now])?;
    let now: i64 = conn.query_row(
        "SELECT observed_at_unix FROM runtime_enrollment_clock WHERE workspace_id=?1",
        [workspace],
        |row| row.get(0),
    )?;
    conn.execute("UPDATE runtime_enrollments SET state='expired' WHERE workspace_id=?1 AND state='pending' AND expires_at_unix<=?2", params![workspace, now])?;
    conn.execute(
        "DELETE FROM runtime_enrollments WHERE workspace_id=?1 AND expires_at_unix<=?2",
        params![workspace, now.saturating_sub(RECEIPT_RETENTION)],
    )?;
    Ok(now)
}

fn require_enrollment_owner_on_conn(conn: &Connection, workspace: &str, actor: &str) -> Result<()> {
    // Route authorization can precede async endpoint validation. Fence an owner
    // transfer in the same transaction as the decision, including terminal replays.
    let allowed: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM workspaces WHERE workspace_id=?1 AND owner_account_id=?2 AND state='active')",
        params![workspace, actor],
        |row| row.get(0),
    )?;
    if !allowed {
        return Err(Error::InvalidInput(
            "Runtime enrollment decisions require the current active Workspace owner".into(),
        ));
    }
    Ok(())
}

fn require_current_signer(conn: &Connection, intent: &RuntimeEnrollmentIntent) -> Result<()> {
    let active: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM workspace_signing_identities WHERE workspace_id=?1 AND key_id=?2 AND state='active')",
        params![intent.workspace_id, intent.workspace_key_id], |row| row.get(0),
    )?;
    if !active {
        return Err(Error::InvalidInput(
            "Runtime enrollment Workspace signing identity is no longer current and active".into(),
        ));
    }
    Ok(())
}

pub(crate) fn binding_matches_intent(
    binding: &WorkspaceRuntimeBinding,
    intent: &RuntimeEnrollmentIntent,
) -> Result<bool> {
    let (public_key, fingerprint) = normalize_runtime_public_key(&intent.public_bundle.public_key)?;
    Ok(binding.workspace_id == intent.workspace_id
        && binding.runtime_id == intent.public_bundle.identity_id
        && binding.base_url == intent.endpoint
        && binding.display_name
            == intent
                .display_name
                .as_deref()
                .unwrap_or(&intent.public_bundle.identity_id)
        && binding.public_key == public_key
        && binding.public_key_fingerprint == fingerprint
        && binding.authentication_mode == WorkspaceRuntimeAuthenticationMode::WorkspaceIdentity)
}

fn get_on_conn(conn: &Connection, workspace: &str, id: &str) -> Result<Option<RuntimeEnrollment>> {
    // One SQL read observes both receipt and current binding in the same snapshot.
    let row = conn.query_row(
        r#"SELECT e.intent_json, e.state, e.binding_id,
                  b.workspace_id,b.runtime_id,b.display_name,b.base_url,b.public_key,
                  b.public_key_fingerprint,b.binding_id,b.authentication_mode,b.created_at,b.updated_at,b.revoked_at
           FROM runtime_enrollments e
           LEFT JOIN workspace_runtime_bindings b
             ON b.workspace_id=e.workspace_id AND b.binding_id=e.binding_id AND b.revoked_at IS NULL
           WHERE e.workspace_id=?1 AND e.enrollment_id=?2"#,
        params![workspace, id],
        |row| {
            let binding = if row.get::<_, Option<String>>(3)?.is_some() {
                Some(WorkspaceRuntimeBinding {
                    workspace_id: row.get(3)?, runtime_id: row.get(4)?, display_name: row.get(5)?,
                    base_url: row.get(6)?, public_key: row.get(7)?, public_key_fingerprint: row.get(8)?,
                    binding_id: row.get(9)?,
                    authentication_mode: match row.get::<_, String>(10)?.as_str() {
                        "workspace_identity" => WorkspaceRuntimeAuthenticationMode::WorkspaceIdentity,
                        _ => WorkspaceRuntimeAuthenticationMode::LegacyServerIssuer,
                    },
                    created_at: row.get(11)?, updated_at: row.get(12)?, revoked_at: row.get(13)?,
                })
            } else { None };
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?, row.get::<_, Option<String>>(2)?, binding))
        },
    ).optional()?;
    let Some((json, state, binding_id, binding)) = row else {
        return Ok(None);
    };
    enrollment_from_parts(id, &json, &state, binding_id, binding).map(Some)
}

pub(crate) fn enrollment_from_parts(
    id: &str,
    json: &str,
    state: &str,
    binding_id: Option<String>,
    binding: Option<WorkspaceRuntimeBinding>,
) -> Result<RuntimeEnrollment> {
    let intent: RuntimeEnrollmentIntent =
        serde_json::from_str(json).map_err(|e| Error::Store(e.to_string()))?;
    let state = match state {
        "expired" => RuntimeEnrollmentState::Expired,
        "pending" => RuntimeEnrollmentState::Pending,
        "approved" => RuntimeEnrollmentState::Approved,
        "rejected" => RuntimeEnrollmentState::Rejected,
        _ => return Err(Error::Store("Invalid Runtime enrollment state".into())),
    };
    let binding_current = state == RuntimeEnrollmentState::Approved
        && binding
            .as_ref()
            .map(|b| binding_matches_intent(b, &intent))
            .transpose()?
            .unwrap_or(false);
    Ok(RuntimeEnrollment {
        enrollment_id: id.to_owned(),
        intent,
        state,
        binding_id,
        binding_current,
        connection_test: None,
        follow_up: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use server_api::RuntimePublicIdentityBundle;

    fn seed(store: &SqliteWorkspaceStore) {
        store.with_conn(|conn| {
            conn.execute_batch(r#"
                INSERT INTO accounts(account_id,kind,handle,display_name,created_at,updated_at)
                VALUES('owner','user','owner','Owner','1','1');
                INSERT INTO workspaces(workspace_id,owner_account_id,display_name,state,created_at,updated_at)
                VALUES('workspace-a','owner','A','active','1','1'),('workspace-b','owner','B','active','1','1');
                INSERT INTO workspace_signing_identities(workspace_id,key_id,algorithm,public_key,
                    public_key_fingerprint,private_material_ref,state,created_at,provisioned_at,updated_at)
                VALUES('workspace-a','WK-a','ed25519','key','sha256:key','secret/a','active','1','1','1'),
                      ('workspace-b','WK-b','ed25519','key','sha256:key','secret/b','active','1','1','1');
            "#)?;
            Ok(())
        }).unwrap();
    }

    fn intent() -> RuntimeEnrollmentIntent {
        let identity =
            worker_runtime::auth::RuntimeIdentityMaterial::generate("runtime-a").unwrap();
        RuntimeEnrollmentIntent {
            requested_at: chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
            workspace_id: "workspace-a".into(),
            workspace_key_id: "WK-a".into(),
            public_bundle: RuntimePublicIdentityBundle {
                identity_id: "runtime-a".into(),
                public_key: identity.public_key,
            },
            endpoint: "https://runtime.test".into(),
            display_name: Some("Runtime A".into()),
        }
    }

    fn binding(intent: &RuntimeEnrollmentIntent) -> WorkspaceRuntimeBinding {
        WorkspaceRuntimeBinding {
            workspace_id: intent.workspace_id.clone(),
            runtime_id: intent.public_bundle.identity_id.clone(),
            public_key: intent.public_bundle.public_key.clone(),
            public_key_fingerprint: String::new(),
            display_name: intent
                .display_name
                .clone()
                .unwrap_or_else(|| intent.public_bundle.identity_id.clone()),
            base_url: intent.endpoint.clone(),
            binding_id: String::new(),
            authentication_mode: WorkspaceRuntimeAuthenticationMode::WorkspaceIdentity,
            created_at: "1".into(),
            updated_at: "1".into(),
            revoked_at: None,
        }
    }

    fn approve(
        store: &SqliteWorkspaceStore,
        intent: &RuntimeEnrollmentIntent,
    ) -> Result<RuntimeEnrollment> {
        store.decide_runtime_enrollment(
            &intent.workspace_id,
            &runtime_enrollment_id(intent),
            RuntimeEnrollmentDecision::Approve,
            "owner",
            Some(binding(intent)),
        )
    }

    #[test]
    fn runtime_enrollment_restart_replay_never_revives_revoked_or_deleted_binding() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("enrollment.db");
        let store = SqliteWorkspaceStore::open_api_fixture(&path).unwrap();
        seed(&store);
        let intent = intent();
        let pending = store.submit_runtime_enrollment(intent.clone()).unwrap();
        assert_eq!(
            store
                .list_pending_runtime_enrollments("workspace-a")
                .unwrap(),
            vec![pending.clone()]
        );
        assert!(
            store
                .get_runtime_enrollment("workspace-b", &pending.enrollment_id)
                .unwrap()
                .is_none()
        );
        let approved = approve(&store, &intent).unwrap();
        assert!(approved.binding_current);
        assert!(approved.connection_test.is_none());
        assert!(
            store
                .list_pending_runtime_enrollments("workspace-a")
                .unwrap()
                .is_empty()
        );
        drop(store);
        let store = SqliteWorkspaceStore::open_api_fixture(&path).unwrap();
        assert_eq!(
            store.submit_runtime_enrollment(intent.clone()).unwrap(),
            approved
        );
        assert_eq!(approve(&store, &intent).unwrap(), approved);
        assert_eq!(
            store
                .decide_runtime_enrollment(
                    "workspace-a",
                    &pending.enrollment_id,
                    RuntimeEnrollmentDecision::Reject,
                    "owner",
                    None
                )
                .unwrap(),
            approved
        );
        store
            .revoke_workspace_runtime_binding("workspace-a", "runtime-a", "2")
            .unwrap();
        let revoked = approve(&store, &intent).unwrap();
        assert_eq!(revoked.binding_id, approved.binding_id);
        assert!(!revoked.binding_current);
        store
            .delete_workspace_runtime_binding("workspace-a", "runtime-a")
            .unwrap();
        store
            .with_conn(|conn| {
                conn.execute(
                    "DELETE FROM workspace_signing_identities WHERE workspace_id='workspace-a'",
                    [],
                )?;
                Ok(())
            })
            .unwrap();
        drop(store);
        let store = SqliteWorkspaceStore::open_api_fixture(&path).unwrap();
        assert_eq!(approve(&store, &intent).unwrap(), revoked);
        assert_eq!(store.submit_runtime_enrollment(intent).unwrap(), revoked);
        assert!(
            store
                .get_workspace_runtime_binding("workspace-a", "runtime-a")
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn runtime_enrollment_approval_checks_saved_intent_signer_and_binding_conflicts_atomically() {
        let store = SqliteWorkspaceStore::in_memory_fixture().unwrap();
        seed(&store);
        let intent = intent();
        let pending = store.submit_runtime_enrollment(intent.clone()).unwrap();
        let mut wrong = binding(&intent);
        wrong.display_name = "different".into();
        assert!(
            store
                .decide_runtime_enrollment(
                    "workspace-a",
                    &pending.enrollment_id,
                    RuntimeEnrollmentDecision::Approve,
                    "owner",
                    Some(wrong)
                )
                .is_err()
        );
        store.with_conn(|conn| {
            conn.execute("UPDATE workspace_signing_identities SET key_id='WK-rotated' WHERE workspace_id='workspace-a'", [])?;
            Ok(())
        }).unwrap();
        assert!(approve(&store, &intent).is_err());
        store.with_conn(|conn| {
            conn.execute("UPDATE workspace_signing_identities SET key_id='WK-a' WHERE workspace_id='workspace-a'", [])?;
            conn.execute_batch("CREATE TRIGGER fail_enrollment_decision BEFORE UPDATE ON runtime_enrollments BEGIN SELECT RAISE(ABORT,'injected decision failure'); END;")?;
            Ok(())
        }).unwrap();
        assert!(approve(&store, &intent).is_err());
        assert!(
            store
                .get_workspace_runtime_binding("workspace-a", "runtime-a")
                .unwrap()
                .is_none()
        );
        store
            .with_conn(|conn| {
                assert_eq!(
                    conn.query_row(
                        "SELECT COUNT(*) FROM workspace_runtime_binding_audit",
                        [],
                        |r| r.get::<_, i64>(0)
                    )?,
                    0
                );
                conn.execute_batch("DROP TRIGGER fail_enrollment_decision")?;
                Ok(())
            })
            .unwrap();
        assert_eq!(
            store
                .get_runtime_enrollment("workspace-a", &pending.enrollment_id)
                .unwrap(),
            Some(pending)
        );
        // An unrelated binding cannot be replaced, even with a matching Runtime ID.
        let mut other = binding(&intent);
        other.base_url = "https://other.test".into();
        store
            .put_workspace_runtime_binding_key(other, None, "owner")
            .unwrap();
        assert!(matches!(
            approve(&store, &intent),
            Err(Error::RuntimeBindingIdConflict { .. })
        ));
        store
            .revoke_workspace_runtime_binding("workspace-a", "runtime-a", "2")
            .unwrap();
        assert!(matches!(
            approve(&store, &intent),
            Err(Error::RuntimeBindingIdConflict { .. })
        ));
    }

    #[test]
    fn runtime_enrollment_reuses_exact_active_binding_and_projects_metadata_changes() {
        let store = SqliteWorkspaceStore::in_memory_fixture().unwrap();
        seed(&store);
        let mut intent = intent();
        intent.display_name = None;
        store.submit_runtime_enrollment(intent.clone()).unwrap();
        let (_, existing) = store
            .put_workspace_runtime_binding_key(binding(&intent), None, "owner")
            .unwrap();
        let approved = approve(&store, &intent).unwrap();
        assert_eq!(approved.binding_id, Some(existing.binding_id));
        store.with_conn(|conn| {
            assert_eq!(conn.query_row("SELECT COUNT(*) FROM workspace_runtime_binding_audit", [], |r| r.get::<_, i64>(0))?, 1);
            conn.execute("UPDATE workspace_runtime_bindings SET display_name='renamed' WHERE workspace_id='workspace-a'", [])?;
            Ok(())
        }).unwrap();
        assert!(!approve(&store, &intent).unwrap().binding_current);
    }

    #[test]
    fn runtime_enrollment_pending_and_retained_caps_never_block_saved_retries() {
        let store = SqliteWorkspaceStore::in_memory_fixture().unwrap();
        seed(&store);
        let intent = intent();
        let first = store.submit_runtime_enrollment(intent.clone()).unwrap();
        for n in 1..100 {
            let mut next = intent.clone();
            next.endpoint = format!("https://runtime{n}.test");
            store.submit_runtime_enrollment(next).unwrap();
        }
        let mut next = intent.clone();
        next.endpoint = "https://over.test".into();
        assert!(store.submit_runtime_enrollment(next.clone()).is_err());
        assert_eq!(
            store.submit_runtime_enrollment(intent.clone()).unwrap(),
            first
        );
        let rejected = store
            .decide_runtime_enrollment(
                "workspace-a",
                &first.enrollment_id,
                RuntimeEnrollmentDecision::Reject,
                "owner",
                None,
            )
            .unwrap();
        // Complete the retained cap using the production submission/decision path.
        for n in 100..1000 {
            let mut entry = intent.clone();
            entry.endpoint = format!("https://runtime{n}.test");
            let pending = store.submit_runtime_enrollment(entry).unwrap();
            store
                .decide_runtime_enrollment(
                    "workspace-a",
                    &pending.enrollment_id,
                    RuntimeEnrollmentDecision::Reject,
                    "owner",
                    None,
                )
                .unwrap();
        }
        assert!(store.submit_runtime_enrollment(next).is_err());
        assert_eq!(
            store.submit_runtime_enrollment(intent.clone()).unwrap(),
            rejected
        );
        assert_eq!(approve(&store, &intent).unwrap(), rejected);
    }

    #[test]
    fn runtime_enrollment_expiry_reclaims_saturated_history_without_readmitting_old_intent() {
        let store = SqliteWorkspaceStore::in_memory_fixture().unwrap();
        seed(&store);
        let original = intent();
        let first = store.submit_runtime_enrollment(original.clone()).unwrap();
        store
            .decide_runtime_enrollment(
                "workspace-a",
                &first.enrollment_id,
                RuntimeEnrollmentDecision::Reject,
                "owner",
                None,
            )
            .unwrap();
        let deadline = intent_deadline(&original).unwrap();
        store.with_conn(|conn| {
            for n in 1..1000 {
                let mut next = original.clone();
                next.endpoint = format!("https://runtime{n}.test");
                let id = runtime_enrollment_id(&next);
                conn.execute("INSERT INTO runtime_enrollments(workspace_id,enrollment_id,intent_json,state,expires_at_unix) VALUES(?1,?2,?3,'rejected',?4)", params![next.workspace_id,id,serde_json::to_string(&next).unwrap(),deadline])?;
            }
            maintain_on_conn(conn, "workspace-a", deadline + 1)?;
            Ok(())
        }).unwrap();
        let mut fresh = original.clone();
        fresh.requested_at = chrono::DateTime::from_timestamp(deadline + 1, 0)
            .unwrap()
            .to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        assert_eq!(
            store.submit_runtime_enrollment(fresh).unwrap().state,
            RuntimeEnrollmentState::Pending
        );
        assert!(
            store
                .get_runtime_enrollment("workspace-a", &first.enrollment_id)
                .unwrap()
                .is_none()
        );
        // Fresh proof timestamps and a wall-clock rollback cannot renew deleted immutable intent.
        assert!(store.submit_runtime_enrollment(original).is_err());
        assert!(
            store
                .get_workspace_runtime_binding("workspace-a", "runtime-a")
                .unwrap()
                .is_none()
        );
        assert_eq!(
            store
                .list_pending_runtime_enrollments("workspace-a")
                .unwrap()
                .len(),
            1
        );
    }

    #[test]
    fn runtime_enrollment_skew_deadline_and_workspace_clocks_are_isolated() {
        let store = SqliteWorkspaceStore::in_memory_fixture().unwrap();
        seed(&store);
        let now = Utc::now().timestamp();
        let mut original = intent();
        let at = |timestamp| {
            chrono::DateTime::from_timestamp(timestamp, 0)
                .unwrap()
                .to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
        };
        original.requested_at = at(now + 31);
        assert!(
            store
                .submit_runtime_enrollment_at(original.clone(), now)
                .is_err()
        );
        original.requested_at = at(now + 30);
        let pending = store
            .submit_runtime_enrollment_at(original.clone(), now)
            .unwrap();
        let mut other = original.clone();
        other.workspace_id = "workspace-b".into();
        other.workspace_key_id = "WK-b".into();
        let independent = store.submit_runtime_enrollment_at(other, now).unwrap();
        let deadline = intent_deadline(&original).unwrap();
        store
            .with_conn(|conn| {
                maintain_on_conn(conn, "workspace-a", deadline)?;
                Ok(())
            })
            .unwrap();
        assert_eq!(
            store
                .get_runtime_enrollment("workspace-a", &pending.enrollment_id)
                .unwrap()
                .unwrap()
                .state,
            RuntimeEnrollmentState::Expired
        );
        assert_eq!(
            store
                .get_runtime_enrollment("workspace-b", &independent.enrollment_id)
                .unwrap()
                .unwrap()
                .state,
            RuntimeEnrollmentState::Pending
        );
        original.endpoint = "https://new-intent.test".into();
        assert!(
            store
                .submit_runtime_enrollment_at(original, deadline)
                .is_err()
        );
    }

    #[test]
    fn runtime_enrollment_retention_clock_survives_restart_without_recreating_binding() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("retention.db");
        let store = SqliteWorkspaceStore::open_api_fixture(&path).unwrap();
        seed(&store);
        let original = intent();
        let pending = store.submit_runtime_enrollment(original.clone()).unwrap();
        let approved = approve(&store, &original).unwrap();
        let future = intent_deadline(&original).unwrap() + RECEIPT_RETENTION + 1;
        store
            .with_conn(|conn| {
                maintain_on_conn(conn, "workspace-a", future)?;
                Ok(())
            })
            .unwrap();
        drop(store);
        let reopened = SqliteWorkspaceStore::open_api_fixture(&path).unwrap();
        assert!(
            reopened
                .get_runtime_enrollment("workspace-a", &pending.enrollment_id)
                .unwrap()
                .is_none()
        );
        assert!(
            reopened
                .submit_runtime_enrollment_at(original, future - ENROLLMENT_LIFETIME)
                .is_err()
        );
        assert_eq!(
            reopened
                .get_workspace_runtime_binding("workspace-a", "runtime-a")
                .unwrap()
                .unwrap()
                .binding_id,
            approved.binding_id.unwrap()
        );
    }

    #[test]
    fn runtime_enrollment_parallel_submit_never_exceeds_pending_capacity() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("admission-race.db");
        let first = SqliteWorkspaceStore::open_api_fixture(&path).unwrap();
        seed(&first);
        let original = intent();
        for n in 0..99 {
            let mut next = original.clone();
            next.endpoint = format!("https://seed{n}.test");
            first.submit_runtime_enrollment(next).unwrap();
        }
        let second = SqliteWorkspaceStore::open_api_fixture(&path).unwrap();
        let barrier = Arc::new(std::sync::Barrier::new(2));
        let peer_barrier = barrier.clone();
        let mut peer = original.clone();
        peer.endpoint = "https://peer.test".into();
        let thread = std::thread::spawn(move || {
            peer_barrier.wait();
            second.submit_runtime_enrollment(peer)
        });
        barrier.wait();
        let local = first.submit_runtime_enrollment(original);
        let remote = thread.join().unwrap();
        assert_eq!(usize::from(local.is_ok()) + usize::from(remote.is_ok()), 1);
        assert_eq!(
            first
                .list_pending_runtime_enrollments("workspace-a")
                .unwrap()
                .len(),
            100
        );
    }

    #[test]
    fn runtime_enrollment_expired_pending_cannot_be_approved() {
        let store = SqliteWorkspaceStore::in_memory_fixture().unwrap();
        seed(&store);
        let intent = intent();
        let pending = store.submit_runtime_enrollment(intent.clone()).unwrap();
        store
            .with_conn(|conn| {
                maintain_on_conn(conn, "workspace-a", intent_deadline(&intent)?)?;
                Ok(())
            })
            .unwrap();
        assert_eq!(
            approve(&store, &intent).unwrap().state,
            RuntimeEnrollmentState::Expired
        );
        assert!(
            store
                .list_pending_runtime_enrollments("workspace-a")
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            store
                .get_runtime_enrollment("workspace-a", &pending.enrollment_id)
                .unwrap()
                .unwrap()
                .state,
            RuntimeEnrollmentState::Expired
        );
        assert!(
            store
                .get_workspace_runtime_binding("workspace-a", "runtime-a")
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn runtime_enrollment_owner_transfer_fences_decisions_and_terminal_replays() {
        let store = SqliteWorkspaceStore::in_memory_fixture().unwrap();
        seed(&store);
        let intent = intent();
        let pending = store.submit_runtime_enrollment(intent.clone()).unwrap();
        store
            .with_conn(|conn| {
                conn.execute_batch(
                    r#"
                INSERT INTO accounts(account_id,kind,handle,display_name,created_at,updated_at)
                VALUES('new-owner','user','new-owner','New Owner','1','1');
                UPDATE workspaces SET owner_account_id='new-owner' WHERE workspace_id='workspace-a';
            "#,
                )?;
                Ok(())
            })
            .unwrap();
        assert!(approve(&store, &intent).is_err());
        assert!(
            store
                .decide_runtime_enrollment(
                    "workspace-a",
                    &pending.enrollment_id,
                    RuntimeEnrollmentDecision::Reject,
                    "owner",
                    None,
                )
                .is_err()
        );
        assert_eq!(
            store
                .get_runtime_enrollment("workspace-a", &pending.enrollment_id)
                .unwrap(),
            Some(pending.clone())
        );
        assert!(
            store
                .get_workspace_runtime_binding("workspace-a", "runtime-a")
                .unwrap()
                .is_none()
        );
        let rejected = store
            .decide_runtime_enrollment(
                "workspace-a",
                &pending.enrollment_id,
                RuntimeEnrollmentDecision::Reject,
                "new-owner",
                None,
            )
            .unwrap();
        assert_eq!(rejected.state, RuntimeEnrollmentState::Rejected);
        assert!(
            store
                .decide_runtime_enrollment(
                    "workspace-a",
                    &pending.enrollment_id,
                    RuntimeEnrollmentDecision::Reject,
                    "owner",
                    None,
                )
                .is_err()
        );
        assert_eq!(
            store
                .decide_runtime_enrollment(
                    "workspace-a",
                    &pending.enrollment_id,
                    RuntimeEnrollmentDecision::Reject,
                    "new-owner",
                    None,
                )
                .unwrap(),
            rejected
        );
    }

    #[test]
    fn runtime_enrollment_competing_approve_and_reject_share_one_terminal_receipt() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("race.db");
        let first = SqliteWorkspaceStore::open_api_fixture(&path).unwrap();
        seed(&first);
        let intent = intent();
        let pending = first.submit_runtime_enrollment(intent.clone()).unwrap();
        let second = SqliteWorkspaceStore::open_api_fixture(&path).unwrap();
        let barrier = Arc::new(std::sync::Barrier::new(2));
        let other_barrier = barrier.clone();
        let id = pending.enrollment_id.clone();
        let reject = std::thread::spawn(move || {
            other_barrier.wait();
            second
                .decide_runtime_enrollment(
                    "workspace-a",
                    &id,
                    RuntimeEnrollmentDecision::Reject,
                    "owner",
                    None,
                )
                .unwrap()
        });
        barrier.wait();
        let result = approve(&first, &intent).unwrap();
        assert_eq!(result, reject.join().unwrap());
        assert_eq!(
            first
                .get_workspace_runtime_binding("workspace-a", "runtime-a")
                .unwrap()
                .is_some(),
            result.state == RuntimeEnrollmentState::Approved
        );
    }

    fn schema(conn: &Connection) -> Vec<(String, String, String)> {
        conn.prepare(
            "SELECT type,name,sql FROM sqlite_schema WHERE sql IS NOT NULL AND name!='__yoi_storage_identity' ORDER BY type,name",
        )
        .unwrap()
        .query_map([], |r| {
            Ok((
                r.get(0)?,
                r.get(1)?,
                r.get::<_, String>(2)?
                    .split_whitespace()
                    .collect::<Vec<_>>()
                    .join(" ")
                    // Retained artifact-index DDL differs only in comma spacing.
                    .replace(", ", ","),
            ))
        })
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap()
    }

    #[test]
    fn runtime_enrollment_migration_from_retained_generations_matches_fresh_schema() {
        let fresh = SqliteWorkspaceStore::in_memory_fixture().unwrap();
        let expected = fresh.with_conn(|conn| Ok(schema(conn))).unwrap();
        for version in [146, 147, 148, 149] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("old.db");
            super::super::tests::prepare_retained_schema(&path, version);
            let migrated = SqliteWorkspaceStore::open_for_test(&path).unwrap();
            migrated
                .with_conn(|conn| {
                    assert_eq!(schema(conn), expected, "schema mismatch from {version}");
                    assert_eq!(current_schema_version(conn)?, LATEST_SCHEMA_VERSION);
                    Ok(())
                })
                .unwrap();
        }
    }

    #[test]
    fn runtime_enrollment_migration_failure_rolls_back_schema_and_history() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("old.db");
        super::super::tests::prepare_retained_schema(&path, 149);
        let conn = Connection::open(&path).unwrap();
        configure_sqlite(&conn).unwrap();
        conn.execute_batch("CREATE TRIGGER fail_enrollment_migration BEFORE INSERT ON __yoi_schema_migrations WHEN NEW.version=150 BEGIN SELECT RAISE(ABORT,'injected migration receipt failure'); END;").unwrap();
        let before = schema(&conn);
        let history = workspace_schema_migration_history(&conn).unwrap();
        assert!(migrate(&conn).is_err());
        assert_eq!(schema(&conn), before);
        assert_eq!(workspace_schema_migration_history(&conn).unwrap(), history);
        assert!(!table_exists(&conn, "runtime_enrollments").unwrap());
        conn.execute_batch("DROP TRIGGER fail_enrollment_migration")
            .unwrap();
        migrate(&conn).unwrap();
        assert!(table_exists(&conn, "runtime_enrollments").unwrap());
    }
}
