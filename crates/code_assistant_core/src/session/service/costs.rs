//! The cost overview through the service (see [`crate::usage`]).

use super::*;
use crate::usage::{CostPeriod, CostReport};

impl SessionService {
    /// What the sessions' LLM requests (and voice mode) used and cost in
    /// `period` of local time: totals, a bar per hour or day, and the
    /// conversations that contributed, most tokens first. The first call after an update
    /// also reads the usage the sessions' journals hold from before usage
    /// was recorded, which can take a few seconds.
    pub async fn cost_report(&self, period: CostPeriod) -> Result<CostReport> {
        self.call_io(move |ctx| async move {
            let ledger = ctx.manager.lock().await.usage_ledger();
            tokio::task::spawn_blocking(move || ledger.report(period, &chrono::Local)).await?
        })
        .await
    }

    /// Record what a response of voice mode's realtime `model` used; voice
    /// mode belongs to no session.
    pub async fn record_voice_usage(&self, model: String, usage: llm::Usage) -> Result<()> {
        self.call_control(move |ctx| async move {
            ctx.manager
                .lock()
                .await
                .usage_ledger()
                .record_voice(&model, &usage);
            Ok(())
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mocks::{MockLLMProvider, create_test_response, create_test_response_text};
    use crate::persistence::FileSessionPersistence;
    use crate::session::SessionConfig;
    use crate::usage::{PeriodKind, UsageLedger};
    use llm::capabilities::Pricing;
    use std::time::Duration;

    fn with_usage(mut response: llm::LLMResponse, input: u32, output: u32) -> llm::LLMResponse {
        response.usage = llm::Usage {
            input_tokens: input,
            output_tokens: output,
            ..llm::Usage::zero()
        };
        response
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_sub_agents_usage_counts_for_the_session_that_started_it() {
        let tmp = tempfile::tempdir().unwrap();
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let factory: LlmClientFactory = Arc::new(move |_| {
            let answers = match calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) {
                // The session's agent: asks a sub-agent, then answers.
                0 => vec![
                    Ok(with_usage(create_test_response_text("Done."), 1_000, 0)),
                    Ok(with_usage(
                        create_test_response(
                            "spawn-1",
                            "spawn_agent",
                            serde_json::json!({ "instructions": "Find the parser" }),
                            "Let me ask.",
                        ),
                        1_000_000,
                        0,
                    )),
                ],
                // The sub-agent, through a provider that reports its cost.
                _ => {
                    let mut answer =
                        with_usage(create_test_response_text("In parser.rs."), 0, 1_000_000);
                    answer.usage.cost = Some(0.25);
                    vec![Ok(answer)]
                }
            };
            Ok(Box::new(MockLLMProvider::new(answers)) as Box<dyn llm::LLMProvider>)
        });

        let events = EventStream::new();
        let persistence = FileSessionPersistence::new_with_root_dir(tmp.path().to_path_buf());
        let mut manager = SessionManager::new(
            persistence.clone(),
            SessionConfig::default(),
            "test-model".to_string(),
            crate::tools::test_registry(),
            events.clone(),
        );
        // Configured: $1 per million input tokens, $10 per million output
        // tokens.
        manager.set_usage_ledger(UsageLedger::with_prices(
            persistence,
            Arc::new(|_| Some(Pricing::flat(1.0, 10.0))),
        ));
        let manager = Arc::new(Mutex::new(manager));
        let runtime = Arc::new(AgentRuntimeOptions {
            record_path: None,
            playback_path: None,
            fast_playback: false,
            command_executor_factory: Arc::new(|_| {
                Box::new(crate::mocks::create_command_executor_mock())
            }),
            project_manager_factory: Arc::new(|| Box::new(crate::mocks::MockProjectManager::new())),
            llm_client_factory: Some(factory),
            pull_requests: None,
        });
        let (service, worker) = SessionService::new(manager, runtime, events);
        tokio::spawn(worker);

        let id = service.create_session(None, None).await.unwrap();
        service
            .send_user_message(id.clone(), "Where is the parser?".into(), vec![], None)
            .await
            .unwrap();

        // Voice mode's usage is a row of its own.
        let voice = llm::Usage {
            input_tokens: 300,
            output_tokens: 100,
            ..llm::Usage::zero()
        };
        service
            .record_voice_usage("openai/gpt-realtime".into(), voice)
            .await
            .unwrap();

        let month = CostPeriod::containing(PeriodKind::Month, chrono::Local::now().date_naive());
        let mut report = None;
        for _ in 0..500 {
            let current = service.cost_report(month).await.unwrap();
            if current.total.requests == 4 {
                report = Some(current);
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let report = report.expect("four requests recorded");
        assert_eq!(report.conversations.len(), 2);
        let conversation = &report.conversations[0];
        assert_eq!(conversation.session_id, id);
        // $1 + $0.001 configured for the agent, $0.25 reported for the
        // sub-agent instead of the $10 its configured prices would say.
        assert!((conversation.totals.configured_cost - 1.001).abs() < 1e-9);
        assert!((conversation.totals.reported_cost - 0.25).abs() < 1e-9);
        assert!((conversation.sub_agents.reported_cost - 0.25).abs() < 1e-9);
        assert_eq!(conversation.sub_agents.requests, 1);

        let voice = &report.conversations[1];
        assert_eq!(voice.owner, crate::usage::UsageOwner::Voice);
        assert_eq!(voice.name, "Voice");
        assert_eq!(voice.totals.tokens(), 400);
    }
}
