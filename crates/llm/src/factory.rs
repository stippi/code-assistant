use crate::aicore::{
    AiCoreAnthropicClient, AiCoreApiType, AiCoreOpenAIClient, AiCoreOpenAIResponsesClient,
    AiCoreVertexClient,
};
use crate::auth::TokenManager;
use crate::capabilities::{Effort, ModelCapabilities};
use crate::config_merge::merge_patch;
use crate::provider_config::{ConfigurationSystem, LlmApiClientKind, ModelConfig, ProviderConfig};
use crate::retry::RetryPolicy;
use crate::{
    AnthropicClient, CerebrasClient, GroqClient, LLMProvider, MinimaxClient, MistralAiClient,
    MoonshotClient, OllamaClient, OpenAIClient, OpenAIResponsesClient, OpenAIResponsesWsClient,
    OpenRouterClient, VertexClient, ZaiClient, recording::PlaybackState,
};
use anyhow::{Context, Result};
use clap::ValueEnum;
use serde_json::Value;
use std::path::PathBuf;

// ============================================================================
// Helper Functions for Factory
// ============================================================================

/// Trait for providers that support custom configuration
trait WithCustomConfig: Sized {
    fn with_custom_config(self, custom_config: Value) -> Self;
}

/// Apply custom model configuration to a client if present
fn apply_custom_config<T: WithCustomConfig>(client: T, model_config: &ModelConfig) -> T {
    if !model_config.config.is_null()
        && model_config
            .config
            .as_object()
            .is_some_and(|o| !o.is_empty())
    {
        client.with_custom_config(model_config.config.clone())
    } else {
        client
    }
}

/// Extract API key from provider config
fn get_api_key(config: &Value, provider_name: &str) -> Result<String> {
    config
        .get("api_key")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
        .ok_or_else(|| anyhow::anyhow!("api_key not found in {provider_name} provider config"))
}

/// Extract base URL from provider config with default fallback
fn get_base_url(config: &Value, default_url: &str) -> String {
    config
        .get("base_url")
        .and_then(|v| v.as_str())
        .unwrap_or(default_url)
        .to_string()
}

// Implement WithCustomConfig trait for all providers that support it
impl WithCustomConfig for AnthropicClient {
    fn with_custom_config(self, custom_config: Value) -> Self {
        self.with_custom_config(custom_config)
    }
}

impl WithCustomConfig for OpenAIClient {
    fn with_custom_config(self, custom_config: Value) -> Self {
        self.with_custom_config(custom_config)
    }
}

impl WithCustomConfig for CerebrasClient {
    fn with_custom_config(self, custom_config: Value) -> Self {
        self.with_custom_config(custom_config)
    }
}

impl WithCustomConfig for GroqClient {
    fn with_custom_config(self, custom_config: Value) -> Self {
        self.with_custom_config(custom_config)
    }
}

impl WithCustomConfig for OpenRouterClient {
    fn with_custom_config(self, custom_config: Value) -> Self {
        self.with_custom_config(custom_config)
    }
}

impl WithCustomConfig for OllamaClient {
    fn with_custom_config(self, custom_config: Value) -> Self {
        self.with_custom_config(custom_config)
    }
}

impl WithCustomConfig for MinimaxClient {
    fn with_custom_config(self, custom_config: Value) -> Self {
        self.with_custom_config(custom_config)
    }
}

impl WithCustomConfig for MistralAiClient {
    fn with_custom_config(self, custom_config: Value) -> Self {
        self.with_custom_config(custom_config)
    }
}

impl WithCustomConfig for MoonshotClient {
    fn with_custom_config(self, custom_config: Value) -> Self {
        self.with_custom_config(custom_config)
    }
}

impl WithCustomConfig for ZaiClient {
    fn with_custom_config(self, custom_config: Value) -> Self {
        self.with_custom_config(custom_config)
    }
}

impl WithCustomConfig for OpenAIResponsesClient {
    fn with_custom_config(self, custom_config: Value) -> Self {
        self.with_custom_config(custom_config)
    }
}

impl WithCustomConfig for OpenAIResponsesWsClient {
    fn with_custom_config(self, custom_config: Value) -> Self {
        self.with_custom_config(custom_config)
    }
}

impl WithCustomConfig for VertexClient {
    fn with_custom_config(self, custom_config: Value) -> Self {
        self.with_custom_config(custom_config)
    }
}

impl WithCustomConfig for AiCoreAnthropicClient {
    fn with_custom_config(self, custom_config: Value) -> Self {
        self.with_custom_config(custom_config)
    }
}

impl WithCustomConfig for AiCoreOpenAIClient {
    fn with_custom_config(self, custom_config: Value) -> Self {
        self.with_custom_config(custom_config)
    }
}

impl WithCustomConfig for AiCoreVertexClient {
    fn with_custom_config(self, custom_config: Value) -> Self {
        self.with_custom_config(custom_config)
    }
}

impl WithCustomConfig for AiCoreOpenAIResponsesClient {
    fn with_custom_config(self, custom_config: Value) -> Self {
        self.with_custom_config(custom_config)
    }
}

// ============================================================================
// Macro for Simple Provider Factory Functions
// ============================================================================

/// Macro to generate factory functions for providers with standard api_key + base_url pattern
macro_rules! simple_provider_factory {
    ($func_name:ident, $client_type:ty, $provider_name:expr) => {
        async fn $func_name(
            model_config: &ModelConfig,
            provider_config: &ProviderConfig,
        ) -> Result<Box<dyn LLMProvider>> {
            let api_key = get_api_key(&provider_config.config, $provider_name)?;
            let base_url =
                get_base_url(&provider_config.config, &<$client_type>::default_base_url());

            let client = <$client_type>::new(api_key, model_config.id.clone(), base_url);
            let client = apply_custom_config(client, model_config);
            Ok(Box::new(client))
        }
    };
}

// Use the macro to generate factory functions for simple providers
simple_provider_factory!(create_cerebras_client, CerebrasClient, "Cerebras");
simple_provider_factory!(create_groq_client, GroqClient, "Groq");
simple_provider_factory!(create_minimax_client, MinimaxClient, "Minimax");
simple_provider_factory!(create_mistral_client, MistralAiClient, "MistralAI");
simple_provider_factory!(create_moonshot_client, MoonshotClient, "Moonshot");
simple_provider_factory!(create_zai_client, ZaiClient, "Z.ai");
simple_provider_factory!(create_openai_client, OpenAIClient, "OpenAI");
simple_provider_factory!(create_openrouter_client, OpenRouterClient, "OpenRouter");

// ============================================================================
// Provider Types and Configuration
// ============================================================================

#[derive(ValueEnum, Debug, Clone, serde::Serialize, serde::Deserialize)]
pub enum LLMProviderType {
    AiCore,
    Anthropic,
    Cerebras,
    Groq,
    Minimax,
    MistralAI,
    Moonshot,
    Zai,
    Ollama,
    OpenAI,
    OpenAIResponses,
    OpenAIResponsesWs,
    OpenRouter,
    Vertex,
}

impl LLMProviderType {
    /// Whether the client replays a recorded session instead of sending
    /// requests (`--playback`).
    fn supports_playback(&self) -> bool {
        matches!(self, Self::Anthropic | Self::OpenAIResponses)
    }

    /// Whether the client records its requests and responses (`--record`).
    /// For AI Core it depends on the deployment's API type, checked when the
    /// client is created.
    fn supports_recording(&self) -> bool {
        matches!(
            self,
            Self::Anthropic | Self::OpenAIResponses | Self::Vertex | Self::AiCore
        )
    }
}

/// Configuration for creating an LLM client
#[derive(Debug, Clone)]
pub struct LLMClientConfig {
    pub provider: LLMProviderType,
    pub model: Option<String>,
    pub base_url: Option<String>,
    pub aicore_config: Option<PathBuf>,
    pub num_ctx: usize,
    pub record_path: Option<PathBuf>,
    pub playback_path: Option<PathBuf>,
    pub fast_playback: bool,
}

/// Create an LLM client for an offered model (by key or name), reasoning
/// at `effort` (`None`: the model's default).
pub async fn create_llm_client_from_model(
    model_name: &str,
    effort: Option<Effort>,
    playback_path: Option<PathBuf>,
    fast_playback: bool,
    record_path: Option<PathBuf>,
) -> Result<Box<dyn LLMProvider>> {
    let config_system = ConfigurationSystem::load()?;
    let (model_config, provider_config) = config_system.get_model_with_provider(model_name)?;
    let capabilities = config_system.model_capabilities(model_name)?;

    create_llm_client_from_configs(
        model_config,
        provider_config,
        &capabilities,
        effort,
        playback_path,
        fast_playback,
        record_path,
    )
    .await
}

/// Create an LLM client from model and provider configurations
pub async fn create_llm_client_from_configs(
    model_config: &ModelConfig,
    provider_config: &ProviderConfig,
    capabilities: &ModelCapabilities,
    effort: Option<Effort>,
    playback_path: Option<PathBuf>,
    fast_playback: bool,
    record_path_override: Option<PathBuf>,
) -> Result<Box<dyn LLMProvider>> {
    // Parse provider type
    let provider_type = match provider_config.provider.as_str() {
        "ai-core" => LLMProviderType::AiCore,
        "anthropic" => LLMProviderType::Anthropic,
        "cerebras" => LLMProviderType::Cerebras,
        "groq" => LLMProviderType::Groq,
        "minimax" => LLMProviderType::Minimax,
        "mistral-ai" => LLMProviderType::MistralAI,
        "moonshot" => LLMProviderType::Moonshot,
        "z-ai" => LLMProviderType::Zai,
        "ollama" => LLMProviderType::Ollama,
        "openai" => LLMProviderType::OpenAI,

        "openai-responses" => LLMProviderType::OpenAIResponses,
        "openai-responses-ws" => LLMProviderType::OpenAIResponsesWs,
        "openrouter" => LLMProviderType::OpenRouter,
        "vertex" => LLMProviderType::Vertex,
        _ => {
            return Err(anyhow::anyhow!(
                "Unknown provider type: {}",
                provider_config.provider
            ));
        }
    };

    // Extract recording path from model config (allowing runtime override)
    let record_path = record_path_override.or_else(|| {
        model_config
            .config
            .get("record_path")
            .and_then(|v| v.as_str())
            .map(PathBuf::from)
    });

    // A client that cannot replay would send real requests, and one that
    // cannot record would drop the recording without a word.
    let provider_name = &provider_config.provider;
    if playback_path.is_some() && !provider_type.supports_playback() {
        anyhow::bail!(
            "Provider '{provider_name}' does not support playback of recorded sessions \
             (supported: anthropic, openai-responses)"
        );
    }
    if record_path.is_some() && !provider_type.supports_recording() {
        anyhow::bail!(
            "Provider '{provider_name}' does not support recording sessions \
             (supported: anthropic, openai-responses, vertex, ai-core except Chat Completions deployments)"
        );
    }

    let playback_state = if let Some(path) = &playback_path {
        let state = PlaybackState::from_file(path, fast_playback)?;
        if state.session_count() == 0 {
            return Err(anyhow::anyhow!("Recording file contains no sessions"));
        }
        Some(state)
    } else {
        None
    };

    // From here on the model's `config` is the complete request overlay the
    // client merges into every request.
    let api = ConfigurationSystem::api_client_kind_for_configs(model_config, provider_config)?;
    let model_config = &ModelConfig {
        config: request_overlay(model_config, capabilities, api, effort),
        ..model_config.clone()
    };

    let mut client = match provider_type {
        LLMProviderType::AiCore => {
            create_ai_core_client(model_config, provider_config, record_path.clone()).await
        }
        LLMProviderType::Anthropic => {
            create_anthropic_client(model_config, provider_config, record_path, playback_state)
                .await
        }
        LLMProviderType::Cerebras => create_cerebras_client(model_config, provider_config).await,
        LLMProviderType::Groq => create_groq_client(model_config, provider_config).await,
        LLMProviderType::Minimax => create_minimax_client(model_config, provider_config).await,
        LLMProviderType::MistralAI => create_mistral_client(model_config, provider_config).await,
        LLMProviderType::Moonshot => create_moonshot_client(model_config, provider_config).await,
        LLMProviderType::Zai => create_zai_client(model_config, provider_config).await,
        LLMProviderType::OpenAI => create_openai_client(model_config, provider_config).await,

        LLMProviderType::OpenAIResponses => {
            create_openai_responses_client(
                model_config,
                provider_config,
                playback_state,
                record_path,
            )
            .await
        }
        LLMProviderType::OpenAIResponsesWs => {
            create_openai_responses_ws_client(model_config, provider_config).await
        }
        LLMProviderType::Vertex => {
            create_vertex_client(model_config, provider_config, record_path).await
        }
        LLMProviderType::Ollama => create_ollama_client(model_config, provider_config).await,
        LLMProviderType::OpenRouter => {
            create_openrouter_client(model_config, provider_config).await
        }
    }?;
    client.set_retry_policy(RetryPolicy::load());
    Ok(Box::new(crate::replay::ReplayGuard::new(client, api)))
}

/// The patch merged into every request for this model: the fields its
/// capabilities imply at `effort`, with the user's `config` block on top.
fn request_overlay(
    model_config: &ModelConfig,
    capabilities: &ModelCapabilities,
    api: LlmApiClientKind,
    effort: Option<Effort>,
) -> Value {
    let overlay = capabilities.request_overlay(api, effort);
    let mut user_config = model_config.config.clone();
    match user_config.as_object_mut() {
        Some(fields) => {
            fields.remove("record_path");
            merge_patch(overlay, user_config)
        }
        None => overlay,
    }
}

/// AI Core model deployment configuration
///
/// The `models` field in the AI Core provider config can be specified in two formats:
///
/// 1. Simple format (backwards compatible) - just the deployment UUID:
///    ```json
///    "models": {
///      "claude-3.5-sonnet": "deployment-uuid-here"
///    }
///    ```
///    This defaults to Anthropic API type.
///
/// 2. Extended format - object with `deployment` and `api_type`:
///    ```json
///    "models": {
///      "claude-3.5-sonnet": {
///        "deployment": "deployment-uuid-here",
///        "api_type": "anthropic"
///      },
///      "gpt-4o": {
///        "deployment": "another-deployment-uuid",
///        "api_type": "openai"
///      },
///      "gemini-pro": {
///        "deployment": "vertex-deployment-uuid",
///        "api_type": "vertex"
///      }
///    }
///    ```
#[derive(Debug)]
pub(crate) struct AiCoreDeployment {
    pub(crate) deployment_uuid: String,
    pub(crate) api_type: AiCoreApiType,
}

pub(crate) fn parse_aicore_deployment(model_id: &str, value: &Value) -> Result<AiCoreDeployment> {
    // Try simple string format first (backwards compatible)
    if let Some(uuid) = value.as_str() {
        return Ok(AiCoreDeployment {
            deployment_uuid: uuid.to_string(),
            api_type: AiCoreApiType::default(), // Defaults to Anthropic
        });
    }

    // Try extended object format
    if let Some(obj) = value.as_object() {
        let deployment_uuid = obj
            .get("deployment")
            .and_then(|v| v.as_str())
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "Missing 'deployment' field in AI Core config for model '{}'",
                    model_id
                )
            })?
            .to_string();

        let api_type = if let Some(api_type_str) = obj.get("api_type").and_then(|v| v.as_str()) {
            api_type_str.parse().with_context(|| {
                format!(
                    "Invalid api_type for model '{}'. Valid values are: anthropic, openai, vertex",
                    model_id
                )
            })?
        } else {
            AiCoreApiType::default()
        };

        return Ok(AiCoreDeployment {
            deployment_uuid,
            api_type,
        });
    }

    Err(anyhow::anyhow!(
        "Invalid deployment configuration for model '{}'. Expected string (deployment UUID) or object with 'deployment' and optional 'api_type' fields",
        model_id
    ))
}

async fn create_ai_core_client(
    model_config: &ModelConfig,
    provider_config: &ProviderConfig,
    record_path: Option<PathBuf>,
) -> Result<Box<dyn LLMProvider>> {
    let config = &provider_config.config;

    let client_id = config
        .get("client_id")
        .and_then(|v| v.as_str())
        .ok_or_else(|| anyhow::anyhow!("client_id not found in AI Core provider config"))?;

    let client_secret = config
        .get("client_secret")
        .and_then(|v| v.as_str())
        .ok_or_else(|| anyhow::anyhow!("client_secret not found in AI Core provider config"))?;

    let token_url = config
        .get("token_url")
        .and_then(|v| v.as_str())
        .ok_or_else(|| anyhow::anyhow!("token_url not found in AI Core provider config"))?;

    let api_base_url = config
        .get("api_base_url")
        .and_then(|v| v.as_str())
        .ok_or_else(|| anyhow::anyhow!("api_base_url not found in AI Core provider config"))?;

    let models = config
        .get("models")
        .and_then(|v| v.as_object())
        .ok_or_else(|| anyhow::anyhow!("models not found in AI Core provider config"))?;

    let deployment_value = models.get(&model_config.id).ok_or_else(|| {
        anyhow::anyhow!(
            "No deployment found for model '{}' in AI Core config",
            model_config.id
        )
    })?;

    let deployment = parse_aicore_deployment(&model_config.id, deployment_value)?;
    if record_path.is_some() && deployment.api_type == AiCoreApiType::OpenAI {
        anyhow::bail!(
            "AI Core deployments of the OpenAI Chat Completions API do not support recording \
             sessions (model '{}')",
            model_config.id
        );
    }

    let token_manager = TokenManager::new(
        client_id.to_string(),
        client_secret.to_string(),
        token_url.to_string(),
    )
    .await
    .context("Failed to initialize token manager")?;

    let api_url = format!(
        "{}/deployments/{}",
        api_base_url.trim_end_matches('/'),
        deployment.deployment_uuid
    );

    // Create the appropriate client based on API type
    match deployment.api_type {
        AiCoreApiType::Anthropic => {
            let client = if let Some(path) = record_path {
                AiCoreAnthropicClient::new_with_recorder(token_manager, api_url, path)
            } else {
                AiCoreAnthropicClient::new(token_manager, api_url)
            }
            .with_tool_search(
                crate::tool_search::anthropic_model_supports_tool_search(&model_config.id),
            );
            let client = apply_custom_config(client, model_config);
            Ok(Box::new(client))
        }
        AiCoreApiType::OpenAI => {
            let client = AiCoreOpenAIClient::new(token_manager, api_url, model_config.id.clone());
            let client = apply_custom_config(client, model_config);
            Ok(Box::new(client))
        }
        AiCoreApiType::OpenAIResponses => {
            let client = if let Some(path) = record_path {
                AiCoreOpenAIResponsesClient::new_with_recorder(
                    token_manager,
                    api_url,
                    model_config.id.clone(),
                    path,
                )
            } else {
                AiCoreOpenAIResponsesClient::new(token_manager, api_url, model_config.id.clone())
            };
            let client = apply_custom_config(client, model_config);
            Ok(Box::new(client))
        }
        AiCoreApiType::Vertex => {
            let client = if let Some(path) = record_path {
                AiCoreVertexClient::new_with_recorder(
                    token_manager,
                    api_url,
                    model_config.id.clone(),
                    path,
                )
            } else {
                AiCoreVertexClient::new(token_manager, api_url, model_config.id.clone())
            };
            let client = apply_custom_config(client, model_config);
            Ok(Box::new(client))
        }
    }
}

async fn create_anthropic_client(
    model_config: &ModelConfig,
    provider_config: &ProviderConfig,
    record_path: Option<PathBuf>,
    playback_state: Option<PlaybackState>,
) -> Result<Box<dyn LLMProvider>> {
    let api_key = get_api_key(&provider_config.config, "Anthropic")?;
    let base_url = get_base_url(
        &provider_config.config,
        &AnthropicClient::default_base_url(),
    );

    let mut client = if let Some(path) = record_path {
        AnthropicClient::new_with_recorder(api_key, model_config.id.clone(), base_url, path)
    } else {
        AnthropicClient::new(api_key, model_config.id.clone(), base_url)
    };

    if let Some(state) = playback_state {
        client = client.with_playback(state);
    }

    let client = apply_custom_config(client, model_config);
    Ok(Box::new(client))
}

async fn create_openai_responses_client(
    model_config: &ModelConfig,
    provider_config: &ProviderConfig,
    playback_state: Option<PlaybackState>,
    record_path: Option<PathBuf>,
) -> Result<Box<dyn LLMProvider>> {
    let config = &provider_config.config;

    let api_key = config
        .get("api_key")
        .and_then(|v| v.as_str())
        .ok_or_else(|| anyhow::anyhow!("api_key not found in OpenAI provider config"))?;

    let default_base_url = OpenAIResponsesClient::default_base_url();
    let base_url = config
        .get("base_url")
        .and_then(|v| v.as_str())
        .unwrap_or(&default_base_url);

    let mut client = OpenAIResponsesClient::new(
        api_key.to_string(),
        model_config.id.clone(),
        base_url.to_string(),
    );

    if let Some(state) = playback_state {
        client = client.with_playback(state);
    }

    if let Some(path) = record_path {
        client = client.with_recorder(path);
    }

    let client = apply_custom_config(client, model_config);
    Ok(Box::new(client))
}

async fn create_vertex_client(
    model_config: &ModelConfig,
    provider_config: &ProviderConfig,
    record_path: Option<PathBuf>,
) -> Result<Box<dyn LLMProvider>> {
    let config = &provider_config.config;

    let api_key = config
        .get("api_key")
        .and_then(|v| v.as_str())
        .ok_or_else(|| anyhow::anyhow!("api_key not found in Vertex provider config"))?;

    let default_base_url = VertexClient::default_base_url();
    let base_url = config
        .get("base_url")
        .and_then(|v| v.as_str())
        .unwrap_or(&default_base_url);

    // When `bearer_auth` is true, send the key as an `Authorization: Bearer <token>`
    // header instead of the default `?key=<api_key>` query parameter. Required for
    // endpoints or proxies that expect the key in an Authorization header. Defaults
    // to false so existing Vertex configs are unaffected.
    let bearer_auth = config
        .get("bearer_auth")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);

    let client = if bearer_auth {
        let mut client = VertexClient::with_customization(
            model_config.id.clone(),
            base_url.to_string(),
            Box::new(crate::vertex::BearerTokenAuth::new(api_key.to_string())),
            Box::new(crate::vertex::DefaultRequestCustomizer),
        );
        if let Some(path) = record_path {
            client = client.with_recorder(path);
        }
        client
    } else if let Some(path) = record_path {
        VertexClient::new_with_recorder(
            api_key.to_string(),
            model_config.id.clone(),
            base_url.to_string(),
            path,
        )
    } else {
        VertexClient::new(
            api_key.to_string(),
            model_config.id.clone(),
            base_url.to_string(),
        )
    };

    let client = apply_custom_config(client, model_config);
    Ok(Box::new(client))
}

async fn create_openai_responses_ws_client(
    model_config: &ModelConfig,
    provider_config: &ProviderConfig,
) -> Result<Box<dyn LLMProvider>> {
    let config = &provider_config.config;

    // Check if Codex (ChatGPT subscription) auth should be used.
    let use_codex_auth = config
        .get("codex_auth")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);

    if use_codex_auth {
        // Read tokens from the provider's config.codex_tokens (already loaded from providers.json)
        let auth_state =
            crate::codex_auth::load_auth_state_from_config(config).ok_or_else(|| {
                anyhow::anyhow!(
                    "No Codex auth tokens found in provider config. \
                     Run `code-assistant codex-login` first."
                )
            })?;

        // Find the provider ID so refreshed tokens can be written back
        let provider_id = find_provider_id_for_config(provider_config)
            .unwrap_or_else(|| crate::codex_auth::DEFAULT_PROVIDER_ID.to_string());

        let storage: std::sync::Arc<dyn crate::codex_auth::CodexTokenStorage> = std::sync::Arc::new(
            crate::codex_auth::ProvidersJsonTokenStorage::new(provider_id, None),
        );

        let client = crate::codex_auth::create_codex_responses_ws_client(
            auth_state,
            model_config.id.clone(),
            storage,
        );
        let client = apply_custom_config(client, model_config);
        return Ok(Box::new(client));
    }

    // Fall back to API key auth
    let api_key = config
        .get("api_key")
        .and_then(|v| v.as_str())
        .ok_or_else(|| {
            anyhow::anyhow!(
                "openai-responses-ws provider requires either 'api_key' or 'codex_auth: true' in config"
            )
        })?;

    let default_base_url = OpenAIResponsesWsClient::default_base_url();
    let base_url = config
        .get("base_url")
        .and_then(|v| v.as_str())
        .unwrap_or(&default_base_url);

    let client = OpenAIResponsesWsClient::new(
        api_key.to_string(),
        model_config.id.clone(),
        base_url.to_string(),
    );

    let client = apply_custom_config(client, model_config);
    Ok(Box::new(client))
}

/// Try to find the provider ID for a given provider config.
///
/// This is used to pass the provider ID to `CodexAuthProvider` so it can
/// write refreshed tokens back to the correct entry in providers.json.
fn find_provider_id_for_config(provider_config: &ProviderConfig) -> Option<String> {
    // Load the raw providers config to find the matching entry by label
    let providers = ConfigurationSystem::load_providers_config(None).ok()?;
    for (id, pc) in &providers {
        if pc.label == provider_config.label && pc.provider == provider_config.provider {
            return Some(id.clone());
        }
    }
    None
}

async fn create_ollama_client(
    model_config: &ModelConfig,
    provider_config: &ProviderConfig,
) -> Result<Box<dyn LLMProvider>> {
    let base_url = get_base_url(&provider_config.config, &OllamaClient::default_base_url());

    let client = OllamaClient::new(model_config.id.clone(), base_url);
    let client = apply_custom_config(client, model_config);
    Ok(Box::new(client))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn overlay(id: &str, api: LlmApiClientKind, config: Value, effort: Option<Effort>) -> Value {
        let model = ModelConfig {
            config,
            ..ModelConfig::new("test", id)
        };
        let capabilities = ModelCapabilities::resolve(api, id, None);
        request_overlay(&model, &capabilities, api, effort)
    }

    #[test]
    fn overlay_puts_the_user_config_on_top_of_the_effort() {
        assert_eq!(
            overlay(
                "claude-opus-5",
                LlmApiClientKind::Anthropic,
                json!({ "temperature": 1.0, "thinking": { "display": "omitted" }, "record_path": "/tmp/x" }),
                Some(Effort::Low),
            ),
            json!({
                "thinking": { "type": "adaptive", "display": "omitted" },
                "output_config": { "effort": "low" },
                "max_tokens": 64000,
                "temperature": 1.0
            })
        );
    }

    fn provider(provider: &str, config: Value) -> ProviderConfig {
        ProviderConfig {
            label: "Test".to_string(),
            provider: provider.to_string(),
            config,
        }
    }

    /// Create a client for `provider` with the given playback and record
    /// paths and return the error message, if any.
    async fn create_error(
        provider: &ProviderConfig,
        api: LlmApiClientKind,
        playback: Option<PathBuf>,
        record: Option<PathBuf>,
    ) -> Option<String> {
        let model = ModelConfig::new("test", "test-model");
        let capabilities = ModelCapabilities::resolve(api, "test-model", None);
        create_llm_client_from_configs(
            &model,
            provider,
            &capabilities,
            None,
            playback,
            true,
            record,
        )
        .await
        .err()
        .map(|e| format!("{e:#}"))
    }

    fn recording_file(dir: &tempfile::TempDir) -> PathBuf {
        let path = dir.path().join("recording.json");
        std::fs::write(
            &path,
            r#"[{"request": {}, "timestamp": "2026-01-01T00:00:00Z", "chunks": []}]"#,
        )
        .unwrap();
        path
    }

    #[tokio::test]
    async fn playback_with_a_client_that_cannot_replay_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let openai = provider("openai", json!({"api_key": "test"}));
        let error = create_error(
            &openai,
            LlmApiClientKind::OpenAi,
            Some(recording_file(&dir)),
            None,
        )
        .await
        .expect("playback must not fall through to real requests");
        assert!(error.contains("playback"), "{error}");
        assert!(error.contains("openai"), "{error}");
    }

    #[tokio::test]
    async fn recording_with_a_client_that_cannot_record_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let openai = provider("openai", json!({"api_key": "test"}));
        let error = create_error(
            &openai,
            LlmApiClientKind::OpenAi,
            None,
            Some(dir.path().join("out.json")),
        )
        .await
        .expect("a requested recording must not be dropped");
        assert!(error.contains("record"), "{error}");
        assert!(error.contains("openai"), "{error}");
    }

    #[tokio::test]
    async fn recording_with_ai_core_chat_completions_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        // Unreachable token endpoint: the check must come before any request.
        let ai_core = provider(
            "ai-core",
            json!({
                "client_id": "id", "client_secret": "secret",
                "token_url": "http://127.0.0.1:9/token",
                "api_base_url": "http://127.0.0.1:9/v2",
                "models": {"test-model": {"deployment": "d1", "api_type": "openai"}}
            }),
        );
        let error = create_error(
            &ai_core,
            LlmApiClientKind::OpenAi,
            None,
            Some(dir.path().join("out.json")),
        )
        .await
        .expect("a requested recording must not be dropped");
        assert!(error.contains("record"), "{error}");
    }

    #[tokio::test]
    async fn playback_and_recording_work_with_the_clients_that_support_them() {
        let dir = tempfile::tempdir().unwrap();
        let anthropic = provider("anthropic", json!({"api_key": "test"}));
        let responses = provider("openai-responses", json!({"api_key": "test"}));
        let vertex = provider("vertex", json!({"api_key": "test"}));
        for (provider, api) in [
            (&anthropic, LlmApiClientKind::Anthropic),
            (&responses, LlmApiClientKind::OpenAiResponses),
        ] {
            let error = create_error(
                provider,
                api,
                Some(recording_file(&dir)),
                Some(dir.path().join("out.json")),
            )
            .await;
            assert_eq!(error, None, "{}", provider.provider);
        }
        let error = create_error(
            &vertex,
            LlmApiClientKind::Vertex,
            None,
            Some(dir.path().join("out.json")),
        )
        .await;
        assert_eq!(error, None);
    }

    #[test]
    fn overlay_without_user_config_is_the_capability_overlay() {
        assert_eq!(
            overlay(
                "gpt-5.6",
                LlmApiClientKind::OpenAiResponsesWs,
                Value::Null,
                None
            ),
            json!({ "reasoning": { "effort": "high", "summary": "concise", "context": "all_turns" } })
        );
    }
}
