//! Playback mode (`--playback`): the session's agent replays a recording
//! instead of asking the provider, and nothing else may send a real request.
//!
//! A recording holds the requests of the session's own agent only (its
//! client also serves compaction and the other side requests of the agent
//! loop). Clients built elsewhere — sub-agents, the auto-mode reviewer, the
//! goal evaluator, the voice agent — have nothing recorded to replay, so
//! under playback they are refused with an error saying why.

use crate::session::service::{AgentRuntimeOptions, LlmClientFactory};
use crate::voice::ConnectorFactory;
use anyhow::{Result, anyhow};
use std::sync::Arc;

/// Why a client is refused under playback, for `what` ("a sub-agent", ...).
pub fn refusal(what: &str) -> anyhow::Error {
    anyhow!(
        "Playback mode (--playback) replays only the recorded requests of the session's \
         agent; {what} would send a real request to the provider, so it is not available"
    )
}

impl AgentRuntimeOptions {
    /// Whether runs replay a recording.
    pub fn is_playback(&self) -> bool {
        self.playback_path.is_some()
    }

    /// The factory for clients besides the run's own (sub-agents and the
    /// auto-mode reviewer): an injected factory if there is one, under
    /// playback one that refuses, otherwise `None` (the configured
    /// providers).
    pub fn side_client_factory(&self) -> Option<LlmClientFactory> {
        if let Some(factory) = &self.llm_client_factory {
            return Some(factory.clone());
        }
        if self.is_playback() {
            return Some(Arc::new(|model: &str| {
                Err(refusal(&format!(
                    "a sub-agent or the auto-mode reviewer on '{model}'"
                )))
            }));
        }
        None
    }
}

/// The client that judges goals (`/goal`) on `model`; refused under
/// playback.
pub async fn goal_evaluator_client(
    model: &str,
    playback: bool,
) -> Result<Box<dyn llm::LLMProvider>> {
    if playback {
        return Err(refusal("the goal evaluator"));
    }
    llm::factory::create_llm_client_from_model(model, None, None, false, None).await
}

/// A voice connector factory that refuses: under playback the voice agent
/// would talk to the real provider.
pub fn refusing_voice_connector_factory() -> ConnectorFactory {
    Arc::new(|_| Err(refusal("the voice agent")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::voice::VoiceConfig;
    use std::path::PathBuf;

    fn options(
        playback: Option<PathBuf>,
        factory: Option<LlmClientFactory>,
    ) -> AgentRuntimeOptions {
        AgentRuntimeOptions {
            record_path: None,
            playback_path: playback,
            fast_playback: false,
            command_executor_factory: Arc::new(|_| {
                Box::new(crate::mocks::create_command_executor_mock())
            }),
            project_manager_factory: crate::session::service::default_project_manager_factory(),
            llm_client_factory: factory,
            pull_requests: None,
        }
    }

    #[test]
    fn without_playback_side_clients_use_the_providers() {
        assert!(options(None, None).side_client_factory().is_none());
    }

    #[test]
    fn under_playback_side_clients_are_refused() {
        let factory = options(Some("rec.json".into()), None)
            .side_client_factory()
            .expect("a refusing factory");
        let error = factory("anthropic/claude")
            .err()
            .expect("refused")
            .to_string();
        assert!(error.contains("--playback"), "{error}");
        assert!(error.contains("anthropic/claude"), "{error}");
    }

    #[test]
    fn an_injected_factory_wins_also_under_playback() {
        let injected: LlmClientFactory = Arc::new(|_| Err(anyhow!("injected")));
        let factory = options(Some("rec.json".into()), Some(injected))
            .side_client_factory()
            .unwrap();
        let error = factory("m").err().unwrap().to_string();
        assert_eq!(error, "injected");
    }

    #[tokio::test]
    async fn the_goal_evaluator_is_refused_under_playback() {
        let error = goal_evaluator_client("any/model", true)
            .await
            .err()
            .expect("refused")
            .to_string();
        assert!(error.contains("goal evaluator"), "{error}");
    }

    #[test]
    fn the_voice_agent_is_refused_under_playback() {
        let factory = refusing_voice_connector_factory();
        let error = factory(&VoiceConfig::default()).err().unwrap().to_string();
        assert!(error.contains("voice agent"), "{error}");
    }
}
