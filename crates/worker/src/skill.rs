use serde::Deserialize;

use crate::worker::WorkspaceClient;

pub use server_api::{
    SkillActivationResponse, SkillActivationStatus, SkillCatalogEntry, SkillCatalogResponse,
    SkillDetailResponse, SkillDiagnostic, SkillDiagnosticSeverity, SkillProjectionIdentity,
    SkillProjectionStatus, SkillProvenance, SkillResourceRef, SkillSourceKind,
};

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SkillActivationInput {
    pub name: String,
}

pub(crate) fn activation_input(
    activation: &SkillActivationResponse,
) -> Result<session_store::LoggedSystemHistoryEntry, session_store::InputMetadataError> {
    use session_store::*;
    let body = format!(
        "Agent Skill `{}` activated from {}.\n\n{}",
        activation.name, activation.provenance.id, activation.body
    );
    let payload = FeatureInputPayload::encode(
        "skill:activation",
        1,
        &SkillActivationInput {
            name: activation.name.clone(),
        },
    )?;
    let metadata = HistoryInputMetadata::new(
        HistoryInputUsePolicy {
            recording_material: InputEvidenceUse::Exclude,
            memory_evidence: InputEvidenceUse::Exclude,
            observation: InputObservationUse::Hidden,
            compaction: InputCompactionUse::Retain,
        },
        Some(payload),
        Some(PublicSystemItem {
            kind: "skill_activation".into(),
            body: body.clone(),
            presentation: PublicSystemPresentation::Context,
        }),
    )?;
    Ok(LoggedSystemHistoryEntry::from_input(
        LoggedSessionHistoryOrigin::Provided {
            producer: "skill.activation".into(),
        },
        None,
        SystemInputEnvelope::new(body, metadata)?,
    ))
}

#[derive(Debug, thiserror::Error)]
pub enum SkillClientError {
    #[error("workspace client is unavailable: {0}")]
    Unavailable(String),
    #[error("workspace client kind `{0}` does not expose direct Skill HTTP operations")]
    UnsupportedClient(String),
    #[error("Skill request failed: {0}")]
    Request(#[from] crate::worker::WorkspaceClientError),
    #[error("Skill API response JSON is invalid: {0}")]
    Json(#[from] serde_json::Error),
    #[error("Skill API response violates the shared contract: {0}")]
    InvalidResponse(#[from] server_api::SkillApiValidationError),
    #[error("Skill API returned HTTP {status}")]
    Http { status: reqwest::StatusCode },
    #[error("Skill API returned HTTP {status}: {code} ({tree_digest})")]
    Diagnostic {
        status: reqwest::StatusCode,
        code: String,
        tree_digest: String,
    },
    #[error("invalid Skill API base URL: {0}")]
    InvalidBaseUrl(String),
}

// Never relay an arbitrary Backend body or infer an activation outcome from
// an observation failure. Only accept the closed diagnostic pair for this API.
fn skill_diagnostic(
    status: reqwest::StatusCode,
    response: &crate::worker::WorkspaceResponse,
) -> Option<SkillClientError> {
    use server_api::DiagnosticSeverity;
    let media = response.content_type.as_deref()?.split(';').next()?.trim();
    if !media.eq_ignore_ascii_case("application/json") || response.body.len() > 4096 {
        return None;
    }
    let error: server_api::RepositoryApiError = serde_json::from_str(&response.body).ok()?;
    let [cause, tree] = error.diagnostics.as_slice() else {
        return None;
    };
    let hash = tree.message.strip_prefix("sha256:")?;
    if cause.severity != DiagnosticSeverity::Error
        || tree.severity != DiagnosticSeverity::Info
        || tree.code != "skill_tree_digest"
        || hash.len() != 64
        || !hash
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        || !matches!(
            (status.as_u16(), cause.code.as_str()),
            (
                502,
                "skill_evaluation_failed" | "skill_projection_missing" | "skill_projection_invalid"
            ) | (404, "skill_not_found")
                | (400, "invalid_skill")
        )
    {
        return None;
    }
    Some(SkillClientError::Diagnostic {
        status,
        code: cause.code.clone(),
        tree_digest: tree.message.clone(),
    })
}

impl dyn WorkspaceClient + '_ {
    pub fn list_skills(&self) -> Result<SkillCatalogResponse, SkillClientError> {
        let response: SkillCatalogResponse = self.get_skill_json("skills")?;
        response.validate()?;
        Ok(response)
    }

    pub fn read_skill(&self, name: &str) -> Result<SkillDetailResponse, SkillClientError> {
        let response: SkillDetailResponse = self.get_skill_json(&format!("skills/{name}"))?;
        response.validate()?;
        Ok(response)
    }

    pub fn activate_skill(&self, name: &str) -> Result<SkillActivationResponse, SkillClientError> {
        self.get_skill_json(&format!("skills/{name}/activate"))
    }

    fn get_skill_json<T: for<'de> Deserialize<'de>>(
        &self,
        path: &str,
    ) -> Result<T, SkillClientError> {
        let workspace_id = self
            .workspace_id()
            .ok_or_else(|| SkillClientError::UnsupportedClient(self.kind().to_string()))?;
        let response = self.execute(crate::worker::WorkspaceRequest::get(format!(
            "/api/w/{workspace_id}/{path}"
        )))?;
        let status = reqwest::StatusCode::from_u16(response.status)
            .unwrap_or(reqwest::StatusCode::INTERNAL_SERVER_ERROR);
        if !response.is_success() {
            return Err(
                skill_diagnostic(status, &response).unwrap_or(SkillClientError::Http { status })
            );
        }
        Ok(serde_json::from_str(&response.body)?)
    }
}

#[cfg(test)]
mod tests {
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;
    use std::thread;

    use super::*;

    #[test]
    fn skill_errors_only_expose_matching_codes_and_snapshot_digests() {
        let tree = format!("sha256:{}", "a".repeat(64));
        for (status, code, digest, known) in [
            (502, "skill_evaluation_failed", &tree[..], true),
            (502, "skill_projection_missing", &tree, true),
            (502, "skill_projection_invalid", &tree, true),
            (404, "skill_not_found", &tree, true),
            (400, "invalid_skill", &tree, true),
            (403, "skill_projection_invalid", &tree, false),
            (502, "private", &tree, false),
            (502, "skill_projection_missing", "sha256:private", false),
        ] {
            let response = crate::worker::WorkspaceResponse {
                status,
                content_type: Some("application/json; charset=utf-8".into()),
                body: serde_json::json!({"error":"private", "message":"private", "diagnostics":[
                    {"severity":"error", "code":code, "message":"private"},
                    {"severity":"info", "code":"skill_tree_digest", "message":digest}
                ]})
                .to_string(),
            };
            let diagnostic =
                skill_diagnostic(reqwest::StatusCode::from_u16(status).unwrap(), &response);
            assert_eq!(diagnostic.is_some(), known);
            if let Some(error) = diagnostic {
                assert!(!format!("{error:?}").contains("private"));
                assert!(error.to_string().contains(code));
                assert!(error.to_string().contains(&tree));
            }
        }
    }

    #[test]
    fn http_workspace_client_fetches_skill_catalog_from_backend_endpoint() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut request_line = String::new();
            reader.read_line(&mut request_line).unwrap();
            assert!(request_line.starts_with("GET /api/w/ws-1/skills HTTP/1.1"));
            let mut runtime_header = None;
            let mut worker_header = None;
            let mut authorization = None;
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                if let Some(value) = line.strip_prefix("x-yoi-runtime-id: ") {
                    runtime_header = Some(value.trim().to_string());
                }
                if let Some(value) = line.strip_prefix("x-yoi-worker-id: ") {
                    worker_header = Some(value.trim().to_string());
                }
                if let Some(value) = line.strip_prefix("authorization: ") {
                    authorization = Some(value.trim().to_string());
                }
                if line == "\r\n" || line.is_empty() {
                    break;
                }
            }
            assert_eq!(runtime_header, None);
            assert_eq!(worker_header, None);
            assert_eq!(authorization, None);
            let body = serde_json::json!({
                "authority": "workspace-config-skills-v1",
                "projection": {
                    "tree_digest": "tree-digest"
                },
                "entries": [{
                    "name": "triage-errors",
                    "description": "Use when triaging errors.",
                    "activation_status": "active",
                    "projection_status": "valid",
                    "provenance": {
                        "kind": "workspace",
                        "id": "workspace:triage-errors",
                        "virtual_path": "skills/triage-errors/SKILL.md",
                        "source_digest": "source-digest",
                        "tree_digest": "tree-digest"
                    },
                    "overrides": [],
                    "diagnostics": []
                }],
                "diagnostics": []
            })
            .to_string();
            write!(
                stream,
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n{}",
                body.len(),
                body
            )
            .unwrap();
        });

        let client = crate::worker::TestWorkspaceHttpClient::new("ws-1", format!("http://{addr}"));
        let catalog = (&client as &dyn WorkspaceClient).list_skills().unwrap();
        assert_eq!(catalog.entries[0].name, "triage-errors");
        assert_eq!(catalog.entries[0].provenance.id, "workspace:triage-errors");
        handle.join().unwrap();
    }
}
