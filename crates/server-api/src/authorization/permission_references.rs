//! Encoding of current Feature-owned permission references.
use feature_permissions::{PermissionAssignment, PermissionReference};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum PermissionReferenceEncoding {
    FeatureSetsV2,
}

fn retired_ticket_operation(operation: &str) -> bool {
    matches!(
        operation,
        "ticket.assignment.assign"
            | "ticket.assignment.clear"
            | "ticket.assignment.update"
            | "ticket.assignment.answer"
            | "ticket.assignment.query"
            | "ticket.assignment.history"
            | "ticket.assignment.diagnostics"
            | "ticket.mark_ready"
            | "ticket.queue"
    )
}

/// Migrate a saved permission lane, never an incoming request. An unknown key
/// invalidates the entire lane, including when it occurs in an exclusion. Only
/// remove exact retired leaves in their owning namespace. In particular, keep
/// unknowns, malformed references, shared sets, explicit empty and revocation.
pub fn prune_retired_ticket_permissions(lane: &mut PermissionAssignment) {
    for references in [&mut lane.grants, &mut lane.exclusions] {
        references.retain_mut(|reference| {
            let PermissionReference::Namespace(ns) = reference else {
                return true;
            };
            if ns.namespace.as_str() != "ticket" || ns.keys.is_empty() {
                return true;
            }
            ns.keys
                .retain(|key| !retired_ticket_operation(key.as_str()));
            !ns.keys.is_empty()
        });
    }
}

impl super::SubjectPolicySource {
    /// Project an immutable saved version for current use without changing its
    /// change ID, replay records, legacy target restrictions or frozen grants.
    pub fn into_current_source(mut self) -> Self {
        match &mut self {
            Self::Feature(policy) => {
                prune_retired_ticket_permissions(&mut policy.execution);
                prune_retired_ticket_permissions(&mut policy.delegation);
            }
            Self::Legacy(policy) => {
                for lane in [&mut policy.execution, &mut policy.delegation] {
                    lane.retain(|scope| !retired_ticket_operation(&scope.operation));
                }
            }
        }
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn saved_permissions_drop_only_retired_leaves_without_changing_lanes() {
        use serde_json::json;
        let mut lane: PermissionAssignment = serde_json::from_value(json!({
            "grants":[
                {"kind":"set","value":"work-execution"},
                {"kind":"namespace","value":{"namespace":"ticket","keys":["ticket.read","ticket.assignment.query","ticket.assignment.unknown"]}},
                {"kind":"namespace","value":{"namespace":"other","keys":["ticket.queue"]}}
            ],
            "exclusions":[
                {"kind":"namespace","value":{"namespace":"ticket","keys":["ticket.queue","ticket.mark_ready"]}},
                {"kind":"namespace","value":{"namespace":"ticket","keys":["ticket.assignment.update","ticket.event.add"]}}
            ],
            "revoked":true
        })).unwrap();
        let mut expected = serde_json::to_value(&lane).unwrap();
        expected["grants"][1]["value"]["keys"] =
            json!(["ticket.read", "ticket.assignment.unknown"]);
        expected["exclusions"] = json!([{"kind":"namespace","value":{"namespace":"ticket","keys":["ticket.event.add"]}}]);
        for _ in 0..2 {
            prune_retired_ticket_permissions(&mut lane);
            assert_eq!(serde_json::to_value(&lane).unwrap(), expected);
        }
    }

    #[test]
    fn retired_reference_encoding_is_rejected() {
        assert!(
            serde_json::from_str::<PermissionReferenceEncoding>(r#""legacy_subject_v1""#).is_err()
        );
        assert_eq!(
            serde_json::from_str::<PermissionReferenceEncoding>(r#""feature_sets_v2""#).unwrap(),
            PermissionReferenceEncoding::FeatureSetsV2
        );
    }
}
