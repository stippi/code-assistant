//! `list_models`: the models a sub-agent can run with, so the agent can
//! pass the one the user asked for to `spawn_agent`.

use crate::tools::ToolServicesAccess;
use crate::tools::core::{
    Render, ResourcesTracker, Tool, ToolContext, ToolResult, ToolSpec, capabilities,
};
use anyhow::{Result, bail};
use llm::provider_config::ConfigurationSystem;
use serde::{Deserialize, Serialize};
use serde_json::json;

#[derive(Deserialize, Serialize, Default)]
pub struct ListModelsInput {}

/// A model offered in the model picker.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct ModelEntry {
    /// What `spawn_agent` takes: `provider/id`.
    pub key: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_window: Option<u32>,
    /// Reasoning effort levels, ascending.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub efforts: Vec<String>,
}

#[derive(Serialize, Deserialize, Default)]
pub struct ListModelsOutput {
    pub models: Vec<ModelEntry>,
    /// The key of the model sub-agents run with by default (the caller's).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_model: Option<String>,
}

impl ListModelsOutput {
    /// The offered models of `config`, marking `default_model` (a key or
    /// a legacy display name).
    pub fn from_config(config: &ConfigurationSystem, default_model: Option<&str>) -> Self {
        let models = config
            .list_models()
            .into_iter()
            .map(|key| {
                let efforts = config
                    .model_capabilities(&key)
                    .ok()
                    .and_then(|c| c.reasoning)
                    .map(|r| r.levels.iter().map(|e| e.as_str().to_string()).collect())
                    .unwrap_or_default();
                ModelEntry {
                    name: config.display_name(&key),
                    context_window: config.context_limit(&key),
                    efforts,
                    key,
                }
            })
            .collect();
        Self {
            models,
            default_model: default_model.map(|model| {
                config
                    .resolve_key(model)
                    .unwrap_or_else(|| model.to_string())
            }),
        }
    }
}

impl Render for ListModelsOutput {
    fn status(&self) -> String {
        format!("Found {} model(s)", self.models.len())
    }

    fn render(&self, _tracker: &mut ResourcesTracker) -> String {
        if self.models.is_empty() {
            return "No models are offered. The user adds them in Settings → Models.".to_string();
        }
        let mut out = String::from(
            "Models a sub-agent can run with (pass the key as `model` to `spawn_agent`):\n",
        );
        for model in &self.models {
            out.push_str(&format!("- `{}`: {}", model.key, model.name));
            let mut details = Vec::new();
            if let Some(window) = model.context_window {
                details.push(format!("context {}", tokens(window)));
            }
            if !model.efforts.is_empty() {
                details.push(format!("effort {}", model.efforts.join("|")));
            }
            if self.default_model.as_deref() == Some(model.key.as_str()) {
                details.push("your model, the default".to_string());
            }
            if !details.is_empty() {
                out.push_str(&format!(" ({})", details.join(", ")));
            }
            out.push('\n');
        }
        out
    }
}

impl ToolResult for ListModelsOutput {
    fn is_success(&self) -> bool {
        true
    }
}

/// `200000` → `200k`, `1000000` → `1M`.
fn tokens(count: u32) -> String {
    if count >= 1_000_000 && count.is_multiple_of(1_000_000) {
        format!("{}M", count / 1_000_000)
    } else if count >= 1_000 {
        format!("{}k", count / 1_000)
    } else {
        count.to_string()
    }
}

/// The key of the offered model `requested` names: its key, its display
/// name or its ID, case ignored.
pub fn resolve_model(config: &ConfigurationSystem, requested: &str) -> Result<String> {
    let requested = requested.trim();
    if let Some(key) = config.resolve_key(requested) {
        return Ok(key);
    }
    let wanted = requested.to_lowercase();
    let matches: Vec<String> = config
        .list_models()
        .into_iter()
        .filter(|key| {
            key.to_lowercase() == wanted
                || config.display_name(key).to_lowercase() == wanted
                || config
                    .models
                    .get(key)
                    .is_some_and(|m| m.id.to_lowercase() == wanted)
        })
        .collect();
    match matches.as_slice() {
        [key] => Ok(key.clone()),
        [] => bail!(
            "No model `{requested}` is offered. Call `list_models` for the models a sub-agent can run with."
        ),
        several => bail!(
            "`{requested}` names several models: {}. Pass one of these keys.",
            several
                .iter()
                .map(|k| format!("`{k}`"))
                .collect::<Vec<_>>()
                .join(", ")
        ),
    }
}

pub struct ListModelsTool;

#[async_trait::async_trait]
impl Tool for ListModelsTool {
    type Input = ListModelsInput;
    type Output = ListModelsOutput;

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "list_models".into(),
            description: concat!(
                "List the models a sub-agent can run with: each model's key for `spawn_agent`'s `model` parameter, ",
                "its name, context window and the reasoning effort levels it supports (for `effort`). Your own model is ",
                "marked: sub-agents run with it unless you pass another. Call this when the user asks for sub-agents on a ",
                "particular model or effort."
            )
            .into(),
            parameters_schema: json!({
                "type": "object",
                "properties": {}
            }),
            annotations: Some(json!({
                "readOnlyHint": true,
                "idempotentHint": true
            })),
            // Offered where `spawn_agent` is: sub-agents spawn none.
            capabilities: ToolSpec::capabilities(&[
                capabilities::SCOPE_AGENT,
                capabilities::SCOPE_AGENT_DIFF,
                capabilities::READ_ONLY,
            ]),
            multiline_params: &[],
            hidden: false,
            title_template: Some("Listing models"),
        }
    }

    async fn execute<'a>(
        &self,
        context: &mut ToolContext<'a>,
        _input: &mut Self::Input,
    ) -> Result<Self::Output> {
        let default_model = context.sub_agent_runner().and_then(|r| r.default_model());
        let config = tokio::task::spawn_blocking(ConfigurationSystem::load).await??;
        Ok(ListModelsOutput::from_config(
            &config,
            default_model.as_deref(),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use llm::model_selection::ModelSelection;
    use llm::provider_config::{ModelConfig, ProviderConfig};
    use std::collections::HashMap;

    fn provider(label: &str) -> ProviderConfig {
        serde_json::from_value(json!({
            "label": label,
            "provider": "anthropic",
            "config": {}
        }))
        .unwrap()
    }

    fn config() -> ConfigurationSystem {
        let mut providers = HashMap::new();
        providers.insert("anthropic".to_string(), provider("Anthropic"));
        providers.insert("proxy".to_string(), provider("Proxy"));
        let mut named = ModelConfig::new("proxy", "fast-one");
        named.name = Some("Quick".to_string());
        named.context_token_limit = Some(64_000);
        let selection = ModelSelection {
            models: vec![
                ModelConfig::new("anthropic", "claude-sonnet-4-5"),
                ModelConfig::new("proxy", "claude-sonnet-4-5"),
                named,
            ],
        };
        ConfigurationSystem::from_parts(providers, selection, Default::default()).unwrap()
    }

    #[test]
    fn a_model_is_found_by_key_name_or_id() {
        let config = config();
        assert_eq!(
            resolve_model(&config, "proxy/fast-one").unwrap(),
            "proxy/fast-one"
        );
        assert_eq!(resolve_model(&config, "quick").unwrap(), "proxy/fast-one");
        assert_eq!(
            resolve_model(&config, " FAST-ONE ").unwrap(),
            "proxy/fast-one"
        );
    }

    #[test]
    fn an_unknown_or_ambiguous_model_is_refused_with_a_way_on() {
        let config = config();
        let unknown = resolve_model(&config, "gpt-9").unwrap_err().to_string();
        assert!(unknown.contains("list_models"), "{unknown}");
        let ambiguous = resolve_model(&config, "claude-sonnet-4-5")
            .unwrap_err()
            .to_string();
        assert!(
            ambiguous.contains("`anthropic/claude-sonnet-4-5`"),
            "{ambiguous}"
        );
        assert!(
            ambiguous.contains("`proxy/claude-sonnet-4-5`"),
            "{ambiguous}"
        );
    }

    #[test]
    fn the_listing_names_keys_and_marks_the_default() {
        let output = ListModelsOutput::from_config(&config(), Some("Quick"));
        assert_eq!(output.default_model.as_deref(), Some("proxy/fast-one"));
        let text = output.render(&mut ResourcesTracker::new());
        let quick = text
            .lines()
            .find(|l| l.contains("`proxy/fast-one`"))
            .unwrap();
        assert!(quick.contains("Quick"), "{quick}");
        assert!(quick.contains("context 64k"), "{quick}");
        assert!(quick.contains("your model, the default"), "{quick}");
        let sonnet = text
            .lines()
            .find(|l| l.contains("`anthropic/claude-sonnet-4-5`"))
            .unwrap();
        assert!(!sonnet.contains("the default"), "{sonnet}");
    }

    #[test]
    fn token_counts_read_short() {
        assert_eq!(tokens(200_000), "200k");
        assert_eq!(tokens(1_000_000), "1M");
        assert_eq!(tokens(500), "500");
    }
}
