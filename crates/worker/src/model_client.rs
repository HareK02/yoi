//! Worker-side factory converting [`ModelManifest`] into [`Box<dyn LlmClient>`].
//!
//! Steps:
//! 1. Resolve `ModelManifest` through [`catalog::resolve_model_manifest`] into catalog-aware
//!    [`ModelConfig`] (expand refs; validate inline configuration).
//! 2. Resolve `AuthRef` from the local secret store / files into [`ResolvedAuth`].
//! 3. Check the resolved value against `scheme.required_auth()`; unsupported pairs fail construction.
//! 4. `ModelCapability` falls back in order: explicit manifest > model catalog > provider
//!    default_capability > scheme default. `catalog::resolve_model_manifest` puts the first three
//!    levels into [`ModelConfig`].
//!
//! agen remains low-level infrastructure; worker handles the higher-level auth-store and secret-store
//! resolution.

use std::sync::Arc;

use agen::llm_client::{
    LlmClient,
    capability::ModelCapability,
    scheme::{
        Scheme, anthropic::AnthropicScheme, gemini::GeminiScheme, openai_chat::OpenAIScheme,
        openai_responses::OpenAIResponsesScheme,
    },
    transport::{HttpTransport, ResolvedAuth, TransportPolicy},
};
use agen::providers::codex::CodexAuthProvider;
use agen::providers::model_list::{self, ModelListAuth, ModelListEntry};

use manifest::{AuthRef, ModelManifest, SchemeKind, model_catalog as catalog};
use secrets::{SecretStore, SecretValue};

pub use manifest::model_catalog::{ModelConfig, ResolveError as CatalogResolveError};

/// Errors during provider construction.
#[derive(Debug, thiserror::Error)]
pub enum ProviderError {
    #[error("model configuration error: {0}")]
    Config(String),

    #[error("API key not provided for scheme {scheme:?}")]
    ApiKeyMissing { scheme: SchemeKind },

    #[error("failed to resolve secret `{id}`: {source}")]
    SecretStore {
        id: String,
        #[source]
        source: secrets::Error,
    },

    #[error("scheme {scheme:?} does not support this auth")]
    AuthMismatch { scheme: SchemeKind },

    #[error("scheme {scheme:?} is not implemented yet")]
    SchemeNotImplemented { scheme: SchemeKind },

    #[error("failed to resolve model manifest: {0}")]
    ManifestResolve(#[from] catalog::ResolveError),

    /// Model-list fetch failure. The message is sanitized by
    /// [`fetch_provider_model_list`]: it never contains credential values,
    /// request headers, or response bodies.
    #[error("model list fetch failed: {0}")]
    ModelList(String),
}

/// Resolve `AuthRef` into runtime-usable [`ResolvedAuth`].
fn resolve_auth(scheme: SchemeKind, auth: &AuthRef) -> Result<ResolvedAuth, ProviderError> {
    let resolver = DefaultSecretResolver;
    resolve_auth_with_resolver(scheme, auth, &resolver)
}

trait SecretResolver {
    fn get_secret(&self, id: &str) -> Result<SecretValue, secrets::Error>;
}

struct DefaultSecretResolver;

impl SecretResolver for DefaultSecretResolver {
    fn get_secret(&self, id: &str) -> Result<SecretValue, secrets::Error> {
        let data_dir = manifest::paths::secret_data_dir().ok_or_else(|| secrets::Error::Read {
            path: std::path::PathBuf::from("<secret_data_dir>"),
            source: std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "could not determine yoi secret data directory",
            ),
        })?;
        SecretStore::new(data_dir).get(id)
    }
}

fn resolve_auth_with_resolver(
    scheme: SchemeKind,
    auth: &AuthRef,
    resolver: &dyn SecretResolver,
) -> Result<ResolvedAuth, ProviderError> {
    match auth {
        AuthRef::None => Ok(ResolvedAuth::None),
        AuthRef::ApiKey { file } => {
            if let Some(path) = file {
                if !path.is_absolute() {
                    return Err(ProviderError::Config(format!(
                        "auth.file must be absolute: {}",
                        path.display()
                    )));
                }
                let contents = std::fs::read_to_string(path).map_err(|e| {
                    ProviderError::Config(format!(
                        "failed to read auth.file {}: {e}",
                        path.display()
                    ))
                })?;
                return Ok(ResolvedAuth::ApiKey(contents.trim().to_owned()));
            }
            Err(ProviderError::ApiKeyMissing { scheme })
        }
        AuthRef::CodexOAuth => {
            let provider = CodexAuthProvider::from_default_home()
                .map_err(|e| ProviderError::Config(e.to_string()))?;
            Ok(ResolvedAuth::Custom(Arc::new(provider)))
        }
        AuthRef::SecretRef { ref_ } => {
            let value = resolver
                .get_secret(ref_)
                .map_err(|source| ProviderError::SecretStore {
                    id: ref_.clone(),
                    source,
                })?;
            Ok(ResolvedAuth::ApiKey(value.into_string()))
        }
    }
}

/// Resolve a provider's [`AuthRef`] into model-list authentication.
///
/// This reuses [`resolve_auth`] unchanged, so secret-store, API-key-file, and
/// Codex OAuth (`~/.codex/auth.json`, with token refresh) credentials resolve
/// with exactly the same rules as inference requests. A resolved API key is
/// sent as a Bearer token; a Codex OAuth credential is sent through its
/// [`agen::llm_client::auth::AuthProvider`] headers.
fn resolve_model_list_auth(
    scheme: SchemeKind,
    auth: &AuthRef,
) -> Result<ModelListAuth, ProviderError> {
    match resolve_auth(scheme, auth)? {
        ResolvedAuth::None => Ok(ModelListAuth::None),
        ResolvedAuth::ApiKey(key) => Ok(ModelListAuth::Bearer(key)),
        ResolvedAuth::Custom(provider) => Ok(ModelListAuth::Provider(provider)),
    }
}

/// Map a credential-resolution failure to a message that is safe to surface
/// in model-selection UI: logical secret ids and store paths are dropped,
/// while Codex login guidance (which contains no secret material) is kept.
fn sanitized_auth_error(error: &ProviderError) -> String {
    match error {
        ProviderError::ApiKeyMissing { .. } => "authentication is not configured".into(),
        ProviderError::SecretStore { .. } => "authentication failed".into(),
        ProviderError::Config(message) => message.clone(),
        ProviderError::ModelList(message) => message.clone(),
        ProviderError::AuthMismatch { .. }
        | ProviderError::SchemeNotImplemented { .. }
        | ProviderError::ManifestResolve(_) => "authentication failed".into(),
    }
}

/// Sanitized, UI-safe message for a [`fetch_provider_model_list`] failure.
pub(crate) fn model_list_error_message(error: &ProviderError) -> String {
    match error {
        ProviderError::ModelList(message) => message.clone(),
        other => sanitized_auth_error(other),
    }
}

/// Fetch one provider's declared model list.
///
/// Providers without a `model_list` source are never contacted: this returns
/// [`ProviderError::ModelList`] without any network activity, and callers
/// should normally filter on `provider.model_list.is_some()` first. All
/// failures (authentication, HTTP status, timeout, invalid response) are
/// reported through the sanitized [`ProviderError::ModelList`] message so an
/// empty-but-valid list (`Ok(vec![])`) stays distinguishable from an error.
pub(crate) async fn fetch_provider_model_list(
    provider: &catalog::ProviderEntry,
) -> Result<Vec<ModelListEntry>, ProviderError> {
    let Some(source) = provider.model_list.as_ref() else {
        return Err(ProviderError::ModelList(
            "model list is not configured for this provider".into(),
        ));
    };
    let auth = resolve_model_list_auth(provider.scheme, &provider.auth_ref())
        .map_err(|error| ProviderError::ModelList(sanitized_auth_error(&error)))?;
    model_list::fetch(&source.url, source.format, auth)
        .await
        .map_err(|error| ProviderError::ModelList(error.to_string()))
}

/// `AuthRef::CodexOAuth` defaults to the ChatGPT backend when `base_url` is unset.
/// The Codex CLI base `/backend-api/codex` combines with the scheme's `/responses` path
/// to form `https://chatgpt.com/backend-api/codex/responses`.
fn effective_base_url<S: Scheme>(scheme: &S, config: &ModelConfig) -> String {
    if let Some(b) = &config.base_url {
        return b.clone();
    }
    if matches!(config.auth, AuthRef::CodexOAuth) {
        return "https://chatgpt.com/backend-api/codex".to_string();
    }
    scheme.default_base_url().to_string()
}

fn build_transport<S: Scheme>(
    scheme: S,
    config: &ModelConfig,
    resolved: ResolvedAuth,
    policy: TransportPolicy,
) -> Result<Box<dyn LlmClient>, ProviderError> {
    if !resolved.matches(scheme.required_auth()) {
        return Err(ProviderError::AuthMismatch {
            scheme: config.scheme,
        });
    }
    // Capability precedence (the first three levels are already reflected in `ModelConfig`):
    //   1. explicit manifest
    //   2. model catalog
    //   3. provider.default_capability
    //   4. `Scheme::default_capability()` (scheme-specific conservative wire-level default)
    let capability: ModelCapability = config
        .capability
        .clone()
        .unwrap_or_else(|| scheme.default_capability());
    let base_url = effective_base_url(&scheme, config);
    Ok(Box::new(
        HttpTransport::new(
            scheme,
            config.model_id.clone(),
            base_url,
            resolved,
            capability,
        )
        .with_context_window(config.context_window)
        .with_transport_policy(policy),
    ))
}

fn responses_scheme(config: &ModelConfig) -> OpenAIResponsesScheme {
    // The ChatGPT backend rejects output/sampling controls accepted by the API.
    let send_to_official = !matches!(config.auth, AuthRef::CodexOAuth);
    OpenAIResponsesScheme::new()
        .with_send_max_output_tokens(send_to_official)
        .with_send_sampling_params(send_to_official)
}

pub(crate) fn resolve_execution_model(
    manifest: &ModelManifest,
) -> Result<ModelConfig, catalog::ResolveError> {
    if manifest.ref_.is_some() {
        catalog::resolve_model_manifest(manifest)
    } else {
        catalog::resolve_with_catalogs(manifest, &[], &[])
    }
}

pub(crate) fn resolved_model_snapshot(config: &ModelConfig) -> ModelManifest {
    fn snapshot<S: Scheme>(scheme: S, config: &ModelConfig) -> ModelManifest {
        ModelManifest {
            reasoning: config.reasoning.clone(),
            ref_: None,
            scheme: Some(config.scheme),
            model_id: Some(config.model_id.clone()),
            base_url: Some(effective_base_url(&scheme, config)),
            auth: Some(config.auth.clone()),
            capability: Some(
                config
                    .capability
                    .clone()
                    .unwrap_or_else(|| scheme.default_capability()),
            ),
            context_window: Some(config.context_window),
            max_context_window: config.max_context_window,
        }
    }
    match config.scheme {
        SchemeKind::Anthropic => snapshot(AnthropicScheme::new(), config),
        SchemeKind::OpenaiChat => snapshot(OpenAIScheme::new(), config),
        SchemeKind::OpenaiResponses => snapshot(OpenAIResponsesScheme::new(), config),
        SchemeKind::Gemini => snapshot(GeminiScheme::new(), config),
    }
}

// Transport policy follows the resolved endpoint, not a provider alias: inline
// declarations and catalog refs must obey the same gateway contract.
fn chat_transport_policy(config: &ModelConfig) -> TransportPolicy {
    if config
        .base_url
        .as_deref()
        .map(|url| url.trim_end_matches('/'))
        == Some("https://opencode.ai/inference/go/openai")
    {
        TransportPolicy::opencode_go()
    } else {
        TransportPolicy::standard()
    }
}

fn responses_transport_policy(config: &ModelConfig) -> TransportPolicy {
    if matches!(config.auth, AuthRef::CodexOAuth) {
        return TransportPolicy::openai_compatible_zstd();
    }
    if config
        .base_url
        .as_deref()
        .map(|url| url.trim_end_matches('/'))
        == Some("https://opencode.ai/inference/go/openai/v1")
    {
        return TransportPolicy::opencode_go();
    }
    TransportPolicy::standard()
}

fn chat_uses_reasoning_content(config: &ModelConfig) -> bool {
    matches!(
        config
            .base_url
            .as_deref()
            .map(|url| url.trim_end_matches('/')),
        Some("https://opencode.ai/inference/go/openai" | "https://api.commandcode.ai/provider")
    )
}

fn build_from_config(config: &ModelConfig) -> Result<Box<dyn LlmClient>, ProviderError> {
    let resolved = resolve_auth(config.scheme, &config.auth)?;
    match config.scheme {
        SchemeKind::Anthropic => build_transport(
            AnthropicScheme::new(),
            config,
            resolved,
            TransportPolicy::standard(),
        ),
        SchemeKind::OpenaiChat => build_transport(
            OpenAIScheme::new().with_reasoning_content(chat_uses_reasoning_content(config)),
            config,
            resolved,
            chat_transport_policy(config),
        ),
        SchemeKind::Gemini => build_transport(
            GeminiScheme::new(),
            config,
            resolved,
            TransportPolicy::standard(),
        ),
        SchemeKind::OpenaiResponses => {
            let scheme = responses_scheme(config);
            build_transport(scheme, config, resolved, responses_transport_policy(config))
        }
    }
}

/// Build an [`LlmClient`] from a [`ModelManifest`], accepting refs or inline configuration
/// and resolving the catalog internally.
pub fn build_client(manifest: &ModelManifest) -> Result<Box<dyn LlmClient>, ProviderError> {
    let config = resolve_execution_model(manifest)?;
    build_from_config(&config)
}

/// Build an [`LlmClient`] from an already resolved [`ModelConfig`].
/// Use when `ModelManifest` has already passed through `catalog::resolve_model_manifest`,
/// for example to resolve the catalog only once in factory / spawn paths.
pub fn build_client_from_config(config: &ModelConfig) -> Result<Box<dyn LlmClient>, ProviderError> {
    build_from_config(config)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serial_test::serial;
    use std::io::Write;
    use std::path::{Path, PathBuf};

    #[test]
    fn builtin_default_resolves_to_codex_request_with_tools_images_and_route_policy() {
        use agen::llm_client::{Item, Request, RequestConfig, ToolDefinition};
        use agen::tool::{Attachment, ImageAttachment};
        use manifest::{ProfileDiscovery, ProfileResolveOptions, ProfileResolver, ProfileSelector};

        let dir = tempfile::tempdir().unwrap();
        let registry = ProfileDiscovery::with_sources(None, None)
            .discover()
            .unwrap();
        let manifest = ProfileResolver::new()
            .with_workspace_base(dir.path())
            .resolve_from_registry(
                &ProfileSelector::Default,
                &registry,
                ProfileResolveOptions::with_worker_name("default-model"),
            )
            .unwrap()
            .manifest;
        let config = catalog::resolve_with_catalogs(
            &manifest.model,
            &catalog::load_builtin_providers().unwrap(),
            &catalog::load_builtin_models().unwrap(),
        )
        .unwrap();
        let snapshot = resolved_model_snapshot(&config);
        assert!(snapshot.ref_.is_none());
        let config = resolve_execution_model(&snapshot).unwrap();
        assert_eq!(config.auth, AuthRef::CodexOAuth);
        assert_eq!(config.scheme, SchemeKind::OpenaiResponses);
        assert_eq!(config.context_window, 272_000);
        let scheme = responses_scheme(&config);
        assert_eq!(
            format!(
                "{}{}",
                effective_base_url(&scheme, &config),
                scheme.path(&config.model_id)
            ),
            "https://chatgpt.com/backend-api/codex/responses"
        );
        let request = Request::new()
            .user("inspect fixture")
            .tool(ToolDefinition::new("inspect"))
            .item(Item::tool_call("call-fixture", "inspect", "{}"))
            .item(Item::tool_result_item_with_attachments(
                "call-fixture",
                "fixture image",
                None,
                false,
                vec![Attachment::Image(ImageAttachment::new(
                    "image/png",
                    Arc::<[u8]>::from(&b"fixture"[..]),
                ))],
            ));
        let request = Request {
            config: RequestConfig {
                reasoning: config.reasoning.clone(),
                max_tokens: Some(128_000),
                temperature: Some(0.5),
                top_p: Some(0.9),
                ..Default::default()
            },
            ..request
        };
        let body = scheme.build_request_body(
            &config.model_id,
            &request,
            config.capability.as_ref().unwrap(),
        );
        assert_eq!(body["model"], "gpt-6.2-sol");
        assert_eq!(body["reasoning"]["effort"], "high");
        assert_eq!(body["tools"][0]["name"], "inspect");
        assert_eq!(body["parallel_tool_calls"], true);
        assert_eq!(body["input"][1]["type"], "function_call");
        assert_eq!(body["input"][2]["call_id"], "call-fixture");
        assert_eq!(body["input"][2]["output"][1]["type"], "input_image");
        assert_eq!(body["store"], false);
        assert_eq!(body["include"][0], "reasoning.encrypted_content");
        for field in ["max_output_tokens", "temperature", "top_p"] {
            assert!(body.get(field).is_none(), "OAuth must omit {field}");
        }
        // API-key policy remains distinct; this never resolves or reads credentials.
        let api_config = ModelConfig {
            auth: AuthRef::ApiKey { file: None },
            base_url: None,
            ..config
        };
        let api_scheme = responses_scheme(&api_config);
        assert_eq!(
            effective_base_url(&api_scheme, &api_config),
            "https://api.openai.com/v1"
        );
        let api_body = api_scheme.build_request_body(
            &api_config.model_id,
            &request,
            api_config.capability.as_ref().unwrap(),
        );
        assert_eq!(api_body["max_output_tokens"], 128_000);
    }

    struct TestSecrets(std::collections::BTreeMap<String, String>);

    struct ConfigDirGuard {
        prev: Option<String>,
    }

    impl ConfigDirGuard {
        fn new(path: &Path) -> Self {
            let prev = std::env::var("YOI_CONFIG_DIR").ok();
            // SAFETY: tests using this guard are marked `#[serial]`.
            unsafe { std::env::set_var("YOI_CONFIG_DIR", path) };
            Self { prev }
        }
    }

    impl Drop for ConfigDirGuard {
        fn drop(&mut self) {
            unsafe {
                match &self.prev {
                    Some(v) => std::env::set_var("YOI_CONFIG_DIR", v),
                    None => std::env::remove_var("YOI_CONFIG_DIR"),
                }
            }
        }
    }

    impl SecretResolver for TestSecrets {
        fn get_secret(&self, id: &str) -> Result<SecretValue, secrets::Error> {
            self.0
                .get(id)
                .cloned()
                .map(SecretValue::new)
                .ok_or_else(|| secrets::Error::NotFound { id: id.to_string() })
        }
    }

    fn anthropic_config() -> ModelConfig {
        ModelConfig {
            scheme: SchemeKind::Anthropic,
            base_url: None,
            model_id: "claude-sonnet-4-20250514".into(),
            auth: AuthRef::ApiKey { file: None },
            reasoning: None,
            capability: None,
            context_window: 200_000,
            max_context_window: None,
        }
    }

    #[test]
    fn resolve_from_secret_ref() {
        let resolver = TestSecrets(std::collections::BTreeMap::from([(
            "providers/anthropic/default".to_string(),
            "sk-from-store".to_string(),
        )]));
        let auth = resolve_auth_with_resolver(
            SchemeKind::Anthropic,
            &AuthRef::SecretRef {
                ref_: "providers/anthropic/default".into(),
            },
            &resolver,
        )
        .unwrap();
        match auth {
            ResolvedAuth::ApiKey(k) => assert_eq!(k, "sk-from-store"),
            _ => panic!("expected ApiKey"),
        }
    }

    #[test]
    fn missing_secret_names_only_id() {
        let resolver = TestSecrets(Default::default());
        let err = resolve_auth_with_resolver(
            SchemeKind::Anthropic,
            &AuthRef::SecretRef {
                ref_: "providers/anthropic/missing".into(),
            },
            &resolver,
        )
        .unwrap_err();
        let message = err.to_string();
        assert!(message.contains("providers/anthropic/missing"));
        assert!(!message.contains("sk-"));
    }

    #[test]
    fn model_list_auth_maps_none_missing_and_file_keys() {
        assert!(matches!(
            resolve_model_list_auth(SchemeKind::OpenaiChat, &AuthRef::None),
            Ok(ModelListAuth::None)
        ));
        assert!(matches!(
            resolve_model_list_auth(SchemeKind::OpenaiChat, &AuthRef::ApiKey { file: None }),
            Err(ProviderError::ApiKeyMissing { .. })
        ));

        let dir = tempfile::tempdir().unwrap();
        let key_path = dir.path().join("key.txt");
        std::fs::write(&key_path, "  sk-list\n").unwrap();
        match resolve_model_list_auth(
            SchemeKind::OpenaiChat,
            &AuthRef::ApiKey {
                file: Some(key_path),
            },
        ) {
            Ok(ModelListAuth::Bearer(key)) => assert_eq!(key, "sk-list"),
            _ => panic!("expected Bearer model-list auth"),
        }
    }

    #[test]
    fn resolve_from_file() {
        let dir = tempfile::tempdir().unwrap();
        let key_path = dir.path().join("key.txt");
        {
            let mut f = std::fs::File::create(&key_path).unwrap();
            writeln!(f, "  sk-from-file").unwrap();
        }
        let config = ModelConfig {
            auth: AuthRef::ApiKey {
                file: Some(key_path),
            },
            ..anthropic_config()
        };
        let auth = resolve_auth(config.scheme, &config.auth).unwrap();
        match auth {
            ResolvedAuth::ApiKey(k) => assert_eq!(k, "sk-from-file"),
            _ => panic!("expected ApiKey"),
        }
    }

    #[test]
    fn relative_auth_file_is_rejected() {
        let config = ModelConfig {
            auth: AuthRef::ApiKey {
                file: Some(PathBuf::from("keys/anthropic")),
            },
            ..anthropic_config()
        };
        let err = resolve_auth(config.scheme, &config.auth).unwrap_err();
        assert!(matches!(err, ProviderError::Config(_)));
    }

    #[test]
    #[serial]
    fn missing_key_returns_api_key_missing() {
        let result = build_client_from_config(&anthropic_config());
        assert!(matches!(result, Err(ProviderError::ApiKeyMissing { .. })));
    }

    #[test]
    #[serial]
    fn ref_manifest_builds_client() {
        let dir = tempfile::tempdir().unwrap();
        let _guard = ConfigDirGuard::new(dir.path());

        // End-to-end path building Ollama with AuthRef::None.
        let manifest = ModelManifest {
            ref_: Some("ollama-local/llama3.1".into()),
            ..Default::default()
        };
        let client = build_client(&manifest);
        assert!(
            client.is_ok(),
            "ollama ref should build without credentials: {:?}",
            client.err()
        );
    }

    #[test]
    #[serial]
    fn inline_manifest_builds_client() {
        let dir = tempfile::tempdir().unwrap();
        let _guard = ConfigDirGuard::new(dir.path());

        // Form C: fully inline. Build an Ollama equivalent with AuthRef::None.
        let manifest = ModelManifest {
            scheme: Some(SchemeKind::Anthropic),
            base_url: Some("http://localhost:11434".into()),
            model_id: Some("llama3".into()),
            auth: Some(AuthRef::None),
            ..Default::default()
        };
        let client = build_client(&manifest);
        assert!(
            client.is_ok(),
            "inline ollama config should build: {:?}",
            client.err()
        );
    }

    #[test]
    fn subscription_chat_policies_follow_exact_resolved_endpoints() {
        let mut config = anthropic_config();
        for endpoint in [
            "https://opencode.ai/inference/go/openai",
            "https://opencode.ai/inference/go/openai/",
        ] {
            config.base_url = Some(endpoint.into());
            assert_eq!(
                chat_transport_policy(&config),
                TransportPolicy::opencode_go()
            );
            assert!(chat_uses_reasoning_content(&config));
        }
        config.base_url = Some("https://api.commandcode.ai/provider".into());
        assert_eq!(chat_transport_policy(&config), TransportPolicy::standard());
        assert!(chat_uses_reasoning_content(&config));
        for endpoint in [
            "https://opencode.ai/inference/go/openai/v1",
            "https://opencode.ai/inference/go/openai/v1/",
        ] {
            config.base_url = Some(endpoint.into());
            assert_eq!(
                responses_transport_policy(&config),
                TransportPolicy::opencode_go()
            );
            assert!(!chat_uses_reasoning_content(&config));
        }
        for endpoint in [
            "https://opencode.ai/inference/go/openai",
            "https://opencode.ai/inference/go/openai/v1.evil",
            "https://api.openai.com/v1",
        ] {
            config.base_url = Some(endpoint.into());
            assert_eq!(
                responses_transport_policy(&config),
                TransportPolicy::standard()
            );
        }
        for endpoint in [
            None,
            Some("https://opencode.ai/inference/openai/v1"),
            Some("https://opencode.ai/inference/go/openai.evil"),
            Some("https://api.openai.com/v1"),
            Some("http://localhost:1234/v1"),
        ] {
            config.base_url = endpoint.map(str::to_string);
            assert_eq!(chat_transport_policy(&config), TransportPolicy::standard());
            assert!(!chat_uses_reasoning_content(&config));
        }
    }

    #[test]
    fn ollama_config_succeeds_without_key() {
        // Ollama = Anthropic scheme + overridden base_url + AuthRef::None
        let config = ModelConfig {
            scheme: SchemeKind::Anthropic,
            base_url: Some("http://localhost:11434".into()),
            model_id: "llama3".into(),
            auth: AuthRef::None,
            reasoning: None,
            capability: None,
            context_window: 200_000,
            max_context_window: None,
        };
        assert!(build_client_from_config(&config).is_ok());
    }
}
