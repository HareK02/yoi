//! `impl Scheme for GeminiScheme`

use serde_json::Value;

use crate::llm_client::{
    ClientError, auth::AuthRequirement, capability::ModelCapability, event::Event, scheme::Scheme,
    types::Request,
};

use super::GeminiScheme;

impl Scheme for GeminiScheme {
    type State = super::events::GeminiStreamState;

    fn default_base_url(&self) -> &'static str {
        "https://generativelanguage.googleapis.com"
    }

    fn path(&self, model_id: &str) -> String {
        format!("/v1beta/models/{model_id}:streamGenerateContent?alt=sse")
    }

    fn required_auth(&self) -> AuthRequirement {
        AuthRequirement::QueryParam { name: "key" }
    }

    fn build_request_body(
        &self,
        _model_id: &str,
        request: &Request,
        capability: &ModelCapability,
    ) -> Value {
        let req = self.build_request(request, capability);
        serde_json::to_value(&req).expect("GeminiRequest is always serialisable")
    }

    fn parse_sse(
        &self,
        _event_type: &str,
        data: &str,
        state: &mut Self::State,
    ) -> Result<Vec<Event>, ClientError> {
        Ok(self.parse_event(data, state)?.unwrap_or_default())
    }

    fn preserves_unsigned_reasoning(
        &self,
        has_summary: bool,
        _capability: &ModelCapability,
    ) -> bool {
        !has_summary
    }

    fn default_capability(&self) -> ModelCapability {
        super::capability::default_capability()
    }
}
