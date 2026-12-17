//! One attempt per saved approval. Admission is durable before external I/O,
//! but does not prove a request arrived. No row here is a target lock, retry
//! instruction, or authority to issue another request. Completion and diagnostic
//! events remain authoritative even after a lost SQLite acknowledgement.
use super::*;

pub(super) fn table(c: &Connection) -> Result<(), MergeRequestError> {
    c.execute_batch("CREATE TABLE merge_request_automatic_publications(
        workspace_id TEXT NOT NULL, merge_request_id TEXT NOT NULL,
        approval_event_id TEXT NOT NULL, operation_id TEXT NOT NULL,
        dispatch_json TEXT CHECK(json_valid(dispatch_json)),
        effect_json TEXT CHECK(json_valid(effect_json)),
        record_error TEXT, comment_error INTEGER NOT NULL DEFAULT 0,
        PRIMARY KEY(workspace_id,operation_id),
        UNIQUE(workspace_id,merge_request_id,approval_event_id),
        FOREIGN KEY(workspace_id,merge_request_id,approval_event_id)
            REFERENCES merge_request_thread_events(workspace_id,merge_request_id,event_id) ON DELETE CASCADE);")?;
    Ok(())
}

pub(super) fn verify(c: &Connection) -> Result<(), MergeRequestError> {
    c.prepare("SELECT workspace_id,merge_request_id,approval_event_id,operation_id,dispatch_json,effect_json,record_error,comment_error FROM merge_request_automatic_publications LIMIT 0")?;
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum PublicationRefusal {
    ApprovalReadFailed,
    AuthorityDenied,
    SourceUnavailable,
    SourceChanged,
    WorkdirUnavailable,
    TargetUnavailable,
    RepositoryMismatch,
    TargetBusy,
    ApprovalConflict,
    AdmissionUnavailable,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PublicationEffect {
    NotDispatched {
        reason: PublicationRefusal,
    },
    ResponseUnavailable,
    BindingMismatch,
    TargetMismatch,
    ProviderUnknown,
    NotPublished,
    /// Only an exact binding and target_after == approved source qualify.
    Published {
        #[schemars(range(min = 0, max = 9_007_199_254_740_991_u64))]
        observed_at_epoch_seconds: Option<u64>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum PublicationRecordError {
    Conflict,
    Storage,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
pub struct AutomaticPublication {
    pub operation_id: String,
    pub approval_event_id: String,
    pub source: String,
    pub target: String,
    /// Set at dispatch admission, not proof of delivery.
    pub target_before: Option<String>,
    /// Null means no saved outcome; never infer non-publication.
    pub effect: Option<PublicationEffect>,
    pub merge_event_id: Option<String>,
    pub record_error: Option<PublicationRecordError>,
    pub comment_event_id: Option<String>,
    pub comment_error: bool,
    /// Later provider observation, not evidence of who updated the branch.
    pub reobserved_target: Option<String>,
}

// Keep private provider identity out of every serialized projection.
pub struct PublicationObservation {
    pub evidence: AutomaticPublication,
    pub source_fingerprint: Option<String>,
}

fn encode(value: impl Serialize) -> Result<String, MergeRequestError> {
    serde_json::to_string(&value).map_err(|e| MergeRequestError::Operation(e.to_string()))
}

fn changed(count: usize) -> Result<(), MergeRequestError> {
    if count != 1 {
        return Err(MergeRequestError::Conflict(
            "publication evidence changed".into(),
        ));
    }
    Ok(())
}

impl MergeRequestStore {
    /// Called with the committed event, never by scanning for eligible work.
    pub fn start_automatic_publication(
        &self,
        workspace: &str,
        mr: &str,
        approval: &str,
    ) -> Result<Option<String>, MergeRequestError> {
        let operation = format!("mr-publication-{}", Uuid::now_v7());
        let mut conn = self.lock()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        // A completed result can receive a fresh review, but not a new
        // publication attempt. Do not require its mutable branches to exist.
        let phase:String=tx.query_row("SELECT json_extract(state,'$.kind') FROM merge_requests WHERE workspace_id=?1 AND merge_request_id=?2",params![workspace,mr],|r|r.get(0))?;
        if phase != "integration" {
            return Ok(None);
        }
        changed(tx.execute("INSERT INTO merge_request_automatic_publications(workspace_id,merge_request_id,approval_event_id,operation_id)
            SELECT workspace_id,merge_request_id,event_id,?4 FROM merge_request_thread_events
            WHERE workspace_id=?1 AND merge_request_id=?2 AND event_id=?3 AND kind='review' AND json_extract(payload_json,'$.decision')='approve'",
            params![workspace,mr,approval,operation])?)?;
        tx.commit()?;
        Ok(Some(operation))
    }

    pub fn save_publication_effect(
        &self,
        workspace: &str,
        operation: &str,
        effect: PublicationEffect,
    ) -> Result<(), MergeRequestError> {
        changed(self.lock()?.execute("UPDATE merge_request_automatic_publications SET effect_json=?3
            WHERE workspace_id=?1 AND operation_id=?2 AND effect_json IS NULL AND (dispatch_json IS NULL)=?4",
            params![workspace,operation,encode(effect)?,matches!(effect, PublicationEffect::NotDispatched{..})])?)
    }

    pub fn publication_record_error(
        &self,
        workspace: &str,
        operation: &str,
        error: PublicationRecordError,
    ) -> Result<(), MergeRequestError> {
        changed(self.lock()?.execute("UPDATE merge_request_automatic_publications SET record_error=?3
            WHERE workspace_id=?1 AND operation_id=?2 AND record_error IS NULL AND json_extract(effect_json,'$.kind')='published'",
            params![workspace,operation,encode(error)?])?)
    }

    pub fn publication_comment_error(
        &self,
        workspace: &str,
        operation: &str,
    ) -> Result<(), MergeRequestError> {
        changed(self.lock()?.execute("UPDATE merge_request_automatic_publications SET comment_error=1 WHERE workspace_id=?1 AND operation_id=?2",params![workspace,operation])?)
    }

    /// Capture MR lifecycle, history and the selected attempts before any
    /// provider reads. Never retain this SQLite snapshot during network I/O.
    pub fn publication_snapshot(
        &self,
        workspace: &str,
        mr: &str,
        select: impl FnOnce(&MergeRequest) -> Vec<String>,
    ) -> Result<(MergeRequest, Vec<PublicationObservation>), MergeRequestError> {
        let mut conn = self.lock()?;
        let tx = conn.transaction()?;
        let snapshot = load_mr(&tx, workspace, mr)?.ok_or(MergeRequestError::NotFound)?;
        let mut attempts = Vec::new();
        for approval in select(&snapshot) {
            if let Some(row) = Self::read_attempt(&tx, workspace, mr, &approval)? {
                attempts.push(row);
            }
        }
        tx.commit()?;
        Ok((snapshot, attempts))
    }

    /// Look up only approvals selected by the authorized MR read. A historical
    /// approval without an attempt is not evidence that Git did nothing.
    pub fn automatic_publication(
        &self,
        workspace: &str,
        mr: &str,
        approval: &str,
    ) -> Result<Option<PublicationObservation>, MergeRequestError> {
        let c = self.lock()?;
        Self::read_attempt(&c, workspace, mr, approval)
    }

    fn read_attempt(
        c: &Connection,
        workspace: &str,
        mr: &str,
        approval: &str,
    ) -> Result<Option<PublicationObservation>, MergeRequestError> {
        let mut query = c.prepare_cached("SELECT p.operation_id,json_extract(a.payload_json,'$.subject_ref'),COALESCE(json_extract(p.dispatch_json,'$.target'),m.selector_to),
            json_extract(p.dispatch_json,'$.target_before'),json_extract(p.dispatch_json,'$.repository_source_fingerprint'),
            p.effect_json,p.record_error,p.comment_error,g.event_id,d.event_id
            FROM merge_request_automatic_publications p
            JOIN merge_requests m USING(workspace_id,merge_request_id)
            JOIN merge_request_thread_events a ON a.workspace_id=p.workspace_id AND a.merge_request_id=p.merge_request_id AND a.event_id=p.approval_event_id
            LEFT JOIN merge_request_thread_events g ON g.workspace_id=p.workspace_id AND g.merge_request_id=p.merge_request_id AND g.operation_id=p.operation_id AND g.kind='merge'
              AND json_extract(g.payload_json,'$.approval_event_id')=p.approval_event_id
            LEFT JOIN merge_request_thread_events d ON d.workspace_id=p.workspace_id AND d.merge_request_id=p.merge_request_id AND d.event_id=p.operation_id AND d.kind='comment'
            WHERE p.workspace_id=?1 AND p.merge_request_id=?2 AND p.approval_event_id=?3")?;
        let mut rows = query.query(params![workspace, mr, approval])?;
        let Some(row) = rows.next()? else {
            return Ok(None);
        };
        let target: String = row.get(2)?;
        let target = if target.starts_with("refs/heads/") {
            target
        } else {
            format!("refs/heads/{target}")
        };
        Ok(Some(PublicationObservation {
            source_fingerprint: row.get(4)?,
            evidence: AutomaticPublication {
                operation_id: row.get(0)?,
                approval_event_id: approval.into(),
                source: row.get(1)?,
                target,
                target_before: row.get(3)?,
                effect: row
                    .get::<_, Option<String>>(5)?
                    .as_deref()
                    .map(json)
                    .transpose()?,
                record_error: row
                    .get::<_, Option<String>>(6)?
                    .as_deref()
                    .map(json)
                    .transpose()?,
                comment_error: row.get(7)?,
                merge_event_id: row.get(8)?,
                comment_event_id: row.get(9)?,
                reobserved_target: None,
            },
        }))
    }
}

pub(super) fn admit(c: &Connection, b: &PublicationBinding) -> Result<(), MergeRequestError> {
    changed(c.execute("UPDATE merge_request_automatic_publications SET dispatch_json=?5
        WHERE workspace_id=?1 AND merge_request_id=?2 AND approval_event_id=?3 AND operation_id=?4 AND dispatch_json IS NULL AND effect_json IS NULL",
        params![b.workspace_id,b.merge_request_id,b.approval_event_id,b.operation_id,encode(serde_json::json!({"target_before":b.target_before,"repository_source_fingerprint":b.repository_source_fingerprint,"target":b.target}))?])?)
}
