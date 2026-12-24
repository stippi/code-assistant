//! What a model can do, and how to ask for it.
//!
//! The single place that knows a model's context window, output limit,
//! preferred edit format and reasoning support. Clients send neutral
//! requests; the factory merges [`ModelCapabilities::request_overlay`] into
//! them, which translates the session's [`Effort`] into the provider's
//! fields.
//!
//! Sources, most specific first: the built-in [`catalog`], the provider's
//! model listing ([`crate::discovery`]), then [`fallback`] rules per API
//! family for models neither knows about. User overrides are applied by
//! [`crate::provider_config::ConfigurationSystem::model_capabilities`].

pub mod catalog;
mod effort;
mod fallback;
mod pricing;
mod reasoning;

pub use effort::Effort;
pub use pricing::{LongPromptRates, Pricing, TokenRates};
pub use reasoning::{ReasoningSpec, ReasoningStyle};

use crate::discovery::DiscoveredModel;
use crate::provider_config::{EditFormat, LlmApiClientKind};
use serde_json::{Value, json};

/// The context the agent works with by default, for models without a
/// budget of their own (see [`context_budget`]).
pub const DEFAULT_CONTEXT_BUDGET: u32 = 200_000;

/// GPT models charge more for input beyond this many tokens.
const GPT_CONTEXT_BUDGET: u32 = 272_000;

/// Opus and Fable models still work well with somewhat longer contexts.
const OPUS_CONTEXT_BUDGET: u32 = 300_000;

/// How much context the agent works with for `model_id` when the user set
/// no limit: compaction starts at a share of it. Many models offer a window
/// of a million tokens, but long requests cost more and models work less
/// reliably near the end of such a window, so the window is only used up
/// to this budget.
pub fn context_budget(model_id: &str) -> u32 {
    let id = catalog::lookup(model_id)
        .map_or(model_id, |entry| entry.id.as_str())
        .to_ascii_lowercase();
    if id.contains("gpt-") {
        GPT_CONTEXT_BUDGET
    } else if id.contains("opus") || id.contains("fable") {
        OPUS_CONTEXT_BUDGET
    } else {
        DEFAULT_CONTEXT_BUDGET
    }
}

/// The approximate list prices of `model_id`, when the catalog knows them.
pub fn catalog_pricing(model_id: &str) -> Option<Pricing> {
    catalog::lookup(model_id).and_then(|entry| entry.pricing)
}

/// Output limit requested from Anthropic models. Larger limits need
/// streaming, which non-streaming side requests (compaction) do not use.
const ANTHROPIC_MAX_TOKENS_CAP: u32 = 64000;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ModelCapabilities {
    pub display_name: Option<String>,
    pub context_window: Option<u32>,
    pub max_output: Option<u32>,
    pub edit_format: Option<EditFormat>,
    pub reasoning: Option<ReasoningSpec>,
}

impl ModelCapabilities {
    /// Capabilities of `model_id` served through an API of kind `api`,
    /// with what the provider's listing said about it.
    pub fn resolve(
        api: LlmApiClientKind,
        model_id: &str,
        discovered: Option<&DiscoveredModel>,
    ) -> Self {
        let listed = |field: fn(&DiscoveredModel) -> Option<u32>| discovered.and_then(field);
        match catalog::lookup(model_id) {
            Some(entry) => Self {
                display_name: Some(entry.name.clone()),
                context_window: entry.context_window.or(listed(|m| m.context_window)),
                max_output: entry.max_output.or(listed(|m| m.max_output)),
                edit_format: entry.edit_format,
                reasoning: entry.reasoning.clone(),
            },
            None => Self {
                display_name: discovered.and_then(|m| m.display_name.clone()),
                context_window: listed(|m| m.context_window),
                max_output: listed(|m| m.max_output),
                edit_format: None,
                reasoning: discovered
                    .and_then(|m| m.reasoning.clone())
                    .or_else(|| fallback::reasoning(api, model_id)),
            },
        }
    }

    /// Request fields for this model at `effort` (`None`: the model's
    /// default), as a JSON Merge Patch for the request body.
    pub fn request_overlay(&self, api: LlmApiClientKind, effort: Option<Effort>) -> Value {
        let mut overlay = self
            .reasoning
            .as_ref()
            .map(|spec| spec.request_patch(effort))
            .unwrap_or_else(|| json!({}));

        if api == LlmApiClientKind::Anthropic {
            let max_tokens = match (self.max_output, &self.reasoning) {
                (Some(limit), _) => Some(limit.min(ANTHROPIC_MAX_TOKENS_CAP)),
                (None, Some(_)) => Some(ANTHROPIC_MAX_TOKENS_CAP),
                (None, None) => None,
            };
            if let Some(max_tokens) = max_tokens {
                overlay["max_tokens"] = json!(max_tokens);
            }
        }
        overlay
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn context_budgets_follow_the_model_family() {
        assert_eq!(context_budget("gpt-5.6"), 272_000);
        assert_eq!(context_budget("openai/gpt-6.3"), 272_000);
        assert_eq!(context_budget("claude-opus-4-8-20260101"), 300_000);
        assert_eq!(context_budget("claude-fable-5-1"), 300_000);
        assert_eq!(context_budget("claude-sonnet-5"), DEFAULT_CONTEXT_BUDGET);
        assert_eq!(context_budget("gemini-3.5-pro"), DEFAULT_CONTEXT_BUDGET);
        assert_eq!(context_budget("qwen3.8:27b"), DEFAULT_CONTEXT_BUDGET);
    }

    #[test]
    fn catalog_models_get_their_reasoning_and_output_limit() {
        let caps = ModelCapabilities::resolve(LlmApiClientKind::Anthropic, "claude-opus-5", None);
        assert_eq!(caps.display_name.as_deref(), Some("Claude Opus 5"));
        assert_eq!(caps.context_window, Some(1_000_000));
        assert_eq!(
            caps.request_overlay(LlmApiClientKind::Anthropic, Some(Effort::Medium)),
            json!({
                "thinking": { "type": "adaptive", "display": "summarized" },
                "output_config": { "effort": "medium" },
                "max_tokens": 64000
            })
        );
    }

    #[test]
    fn proxy_aliases_resolve_to_the_catalog_model() {
        let caps = ModelCapabilities::resolve(
            LlmApiClientKind::Anthropic,
            "anthropic--claude-4.6-sonnet",
            None,
        );
        assert_eq!(caps.display_name.as_deref(), Some("Claude Sonnet 4.6"));
        let overlay = caps.request_overlay(LlmApiClientKind::Anthropic, None);
        assert_eq!(overlay["thinking"]["type"], "adaptive");
    }

    #[test]
    fn unknown_anthropic_model_gets_a_neutral_request() {
        let caps =
            ModelCapabilities::resolve(LlmApiClientKind::Anthropic, "claude-unknown-9", None);
        assert_eq!(caps, ModelCapabilities::default());
        assert_eq!(
            caps.request_overlay(LlmApiClientKind::Anthropic, Some(Effort::High)),
            json!({})
        );
    }

    #[test]
    fn listing_fills_in_what_the_catalog_does_not_know() {
        let mut listed = DiscoveredModel::new("claude-opus-9");
        listed.display_name = Some("Claude Opus 9".into());
        listed.context_window = Some(2_000_000);
        listed.reasoning = Some(ReasoningSpec {
            style: ReasoningStyle::AnthropicAdaptive,
            levels: vec![Effort::Low, Effort::High],
            default: Effort::High,
        });
        let caps =
            ModelCapabilities::resolve(LlmApiClientKind::Anthropic, "claude-opus-9", Some(&listed));
        assert_eq!(caps.display_name.as_deref(), Some("Claude Opus 9"));
        assert_eq!(caps.context_window, Some(2_000_000));
        assert!(caps.reasoning.is_some());

        // The catalog wins where it knows the model.
        let mut listed = DiscoveredModel::new("claude-opus-5");
        listed.context_window = Some(123);
        let caps =
            ModelCapabilities::resolve(LlmApiClientKind::Anthropic, "claude-opus-5", Some(&listed));
        assert_eq!(caps.context_window, Some(1_000_000));
    }

    #[test]
    fn max_tokens_is_only_set_for_anthropic() {
        let caps = ModelCapabilities::resolve(LlmApiClientKind::Vertex, "gemini-3.5-flash", None);
        assert_eq!(
            caps.request_overlay(LlmApiClientKind::Vertex, Some(Effort::Minimal)),
            json!({ "generation_config": { "thinking_config": { "thinking_level": "minimal" } } })
        );
    }
}
