//! Retained dedicated continuing-input requests and receipts. New requests use
//! ordinary TicketConversationComment, without a sole-assignee precondition.
//! The legacy entry point only replays an already committed, exact request; it
//! never appends input or recreates delivery. Historical input, source and receipts
//! remain immutable. The Host must still authenticate and authorize receipt access;
//! a saved receipt proves neither delivery nor execution.
use super::*;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TicketAssignmentAnswer {
    pub assignment_id: String,
    pub expected_last_event_id: String,
    pub operation_key: String,
    pub body: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct TicketAssignmentAnswerReceipt {
    pub assignment_id: String,
    pub input_event_id: String,
    #[schemars(range(min = 0, max = 9_007_199_254_740_991_u64))]
    pub event_index: u64,
}

/// Replay a retained legacy receipt; fresh operation keys are retired.
/// Host authenticates and authorizes the source before calling, including replay.
/// Original input/source fingerprints are checked before returning the saved result;
/// no current-assignment lookup can turn this historical receipt into new work.
pub fn sqlite_answer_ticket_assignment_in_transaction(
    conn: &Connection,
    workspace_id: &str,
    ticket_id: &str,
    answer: &TicketAssignmentAnswer,
    source_context: &serde_json::Value,
    actor: &str,
) -> Result<TicketAssignmentAnswerReceipt> {
    for value in [
        &answer.assignment_id,
        &answer.expected_last_event_id,
        &answer.operation_key,
        actor,
    ] {
        if value.trim().is_empty() || value.len() > 1024 || value.chars().any(char::is_control) {
            return Err(TicketError::Conflict(
                "Answer requires bounded nonempty identities".into(),
            ));
        }
    }
    if answer.body.trim().is_empty() || answer.body.len() > 16384 || answer.body.contains('\0') {
        return Err(TicketError::Conflict(
            "Answer body must be nonempty, at most 16384 bytes and without NUL".into(),
        ));
    }
    let input =
        serde_json::to_string(&serde_json::json!({"kind":"assignment_answer", "answer":answer}))
            .map_err(sqlite_err)?;
    let source = serde_json::to_string(
        &serde_json::json!({"kind":"assignment_answer", "source":source_context, "actor":actor}),
    )
    .map_err(sqlite_err)?;
    let receipt: Option<(String,String,String,String)> = conn.query_row(
        "SELECT ticket_id,input_json,source_context_json,result_json FROM typed_ticket_assignment_tracking_operations WHERE workspace_id=?1 AND operation_key=?2",
        params![workspace_id, answer.operation_key], |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?))).optional().map_err(sqlite_err)?;
    if let Some((saved_ticket, saved_input, saved_source, saved_result)) = receipt {
        if saved_ticket != ticket_id || saved_input != input || saved_source != source {
            return Err(TicketError::OperationFingerprintMismatch {
                operation_key: answer.operation_key.clone(),
            });
        }
        return serde_json::from_str(&saved_result).map_err(sqlite_err);
    }
    Err(TicketError::Conflict(
        "Dedicated assignment input is retired; use an ordinary conversation comment".into(),
    ))
}
