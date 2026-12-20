//! Shared model-facing assertions for connected Subjects using async-chat.

use agen::llm_client::{Request, types::Item};
use serde_json::{Value, json};

pub(crate) const WORKDIR_READ_PROBE: &str = "restricted-subject-workdir-read";

pub(crate) fn assert_restricted_tools(request: &Request) {
    // Attachment Read stays visible independently of Workdir filesystem access
    // (which is tested by the Workdir-source call below).
    for required in ["Read", "WorkerSpawn"] {
        assert!(
            request.tools.iter().any(|tool| tool.name == required),
            "async-chat must expose {required}"
        );
    }
    for forbidden in ["Write", "Edit", "Glob", "Grep", "Bash", "SubWorkerSpawn"] {
        assert!(
            !request.tools.iter().any(|tool| tool.name == forbidden),
            "async-chat must not expose {forbidden}"
        );
    }
}

pub(crate) fn workdir_read_probe(request: &Request) -> Option<Value> {
    for item in &request.items {
        if let Item::ToolResult {
            call_id,
            is_error,
            summary,
            content,
            ..
        } = item
            && call_id == WORKDIR_READ_PROBE
        {
            assert!(*is_error, "async-chat Read must not read Workdir files");
            assert!(
                content.is_none(),
                "Workdir refusal must not include file content"
            );
            let route_error: Value = serde_json::from_str(
                summary
                    .strip_prefix("Invalid argument: ")
                    .unwrap_or(summary),
            )
            .expect("Workdir-source Read must reach the attachment routing fence");
            assert_eq!(
                route_error,
                json!({"code":"no_workdir_attached","available_aliases":[]}),
                "refusal must disclose neither Workdir aliases nor provider identity"
            );
            return None;
        }
    }
    Some(json!({"source":{"kind":"workdir","file_path":"README.md"}}))
}
