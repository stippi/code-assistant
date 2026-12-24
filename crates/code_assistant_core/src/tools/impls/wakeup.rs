//! `schedule_wakeup` / `cancel_wakeup`: the agent arms a timed continuation
//! of its own session. See `crate::session::wakeup` and
//! `docs/session-wakeups.md`.

use crate::session::wakeup::process_instance;
use crate::tools::ToolServicesAccess;
use crate::tools::core::{
    Render, ResourcesTracker, Tool, ToolContext, ToolResult, ToolSpec, capabilities,
};
use anyhow::{Result, anyhow};
use serde::{Deserialize, Serialize};
use std::time::Duration;

/// Upper bound on the delay: far-future deadlines are better served by
/// application-level schedulers.
const MAX_DELAY_SECONDS: u64 = 7 * 24 * 60 * 60;

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ScheduleWakeupInput {
    pub delay_seconds: u64,
    pub prompt: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ScheduleWakeupOutput {
    pub wakeup_id: u64,
    pub delay_seconds: u64,
    /// Wall-clock time the wakeup fires; absent in results recorded before
    /// it was introduced.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fires_at: Option<chrono::DateTime<chrono::Utc>>,
    /// The process that armed it ([`process_instance`]): a wakeup armed by
    /// another process that never fired was lost with it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub armed_by: Option<String>,
    /// When it fired; written into the stored result by the scheduler.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fired_at: Option<chrono::DateTime<chrono::Utc>>,
}

impl ScheduleWakeupOutput {
    /// Parse the UI output ([`Render::render_for_ui`]) back into the result.
    pub fn from_ui_output(output: &str) -> Option<Self> {
        serde_json::from_str(output).ok()
    }
}

impl Render for ScheduleWakeupOutput {
    fn status(&self) -> String {
        format!(
            "Wakeup #{} armed, fires in {}s",
            self.wakeup_id, self.delay_seconds
        )
    }

    // Leaves out `fired_at`: the text is part of the conversation the model
    // sees and must not change after the fact (prompt cache).
    fn render(&self, _tracker: &mut ResourcesTracker) -> String {
        format!(
            "Wakeup #{} armed: this session will be woken with your prompt in {} seconds. \
             If the app restarts meanwhile, it is armed again; if its time passed while the \
             app was closed, it fires when the app starts again.",
            self.wakeup_id, self.delay_seconds
        )
    }

    /// The result as JSON, so frontends can show the fire time.
    fn render_for_ui(&self, _tracker: &mut ResourcesTracker) -> String {
        serde_json::to_string(self).unwrap_or_default()
    }
}

impl ToolResult for ScheduleWakeupOutput {
    fn is_success(&self) -> bool {
        true
    }
}

pub struct ScheduleWakeupTool;

#[async_trait::async_trait]
impl Tool for ScheduleWakeupTool {
    type Input = ScheduleWakeupInput;
    type Output = ScheduleWakeupOutput;

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "schedule_wakeup".into(),
            description: "Schedule a wakeup for this session: after the given delay, a new turn \
                is started with your prompt injected as a message (prefixed '[scheduled wakeup #<id>]'). \
                Use it to check back on long-running or external work instead of polling. \
                Wakeups survive a restart of the app; one whose time passed while the app was \
                closed fires when it starts again."
                .into(),
            parameters_schema: serde_json::json!({
                "type": "object",
                "properties": {
                    "delay_seconds": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": MAX_DELAY_SECONDS,
                        "description": "Delay until the wakeup fires, in seconds."
                    },
                    "prompt": {
                        "type": "string",
                        "description": "The message you want to receive when the wakeup fires — write it for your future self (what to check, why)."
                    }
                },
                "required": ["delay_seconds", "prompt"]
            }),
            annotations: None,
            capabilities: ToolSpec::capabilities(&[
                capabilities::READ_ONLY,
                capabilities::SCOPE_AGENT,
                capabilities::SCOPE_AGENT_DIFF,
            ]),
            multiline_params: &["prompt"],
            hidden: false,
            title_template: Some("Scheduling wakeup in {delay_seconds}s"),
        }
    }

    async fn execute<'a>(
        &self,
        context: &mut ToolContext<'a>,
        input: &mut Self::Input,
    ) -> Result<Self::Output> {
        if input.delay_seconds == 0 || input.delay_seconds > MAX_DELAY_SECONDS {
            return Err(anyhow!(
                "delay_seconds must be between 1 and {MAX_DELAY_SECONDS}"
            ));
        }
        let prompt = input.prompt.trim();
        if prompt.is_empty() {
            return Err(anyhow!("prompt must not be empty"));
        }

        let wakeups = context
            .services()
            .wakeups
            .as_ref()
            .ok_or_else(|| anyhow!("Wakeups are unavailable in this context"))?;
        let delay = Duration::from_secs(input.delay_seconds);
        let wakeup_id = wakeups.arm(delay, prompt.to_string());

        Ok(ScheduleWakeupOutput {
            wakeup_id,
            delay_seconds: input.delay_seconds,
            fires_at: chrono::TimeDelta::from_std(delay)
                .ok()
                .map(|delay| chrono::Utc::now() + delay),
            armed_by: Some(process_instance().to_string()),
            fired_at: None,
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct CancelWakeupInput {
    pub wakeup_id: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CancelWakeupOutput {
    pub wakeup_id: u64,
}

impl Render for CancelWakeupOutput {
    fn status(&self) -> String {
        format!("Wakeup #{} cancelled", self.wakeup_id)
    }

    fn render(&self, _tracker: &mut ResourcesTracker) -> String {
        format!(
            "Wakeup #{} cancelled (no-op if it had already fired).",
            self.wakeup_id
        )
    }
}

impl ToolResult for CancelWakeupOutput {
    fn is_success(&self) -> bool {
        true
    }
}

pub struct CancelWakeupTool;

#[async_trait::async_trait]
impl Tool for CancelWakeupTool {
    type Input = CancelWakeupInput;
    type Output = CancelWakeupOutput;

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "cancel_wakeup".into(),
            description: "Cancel a wakeup previously armed with schedule_wakeup. \
                A no-op if the wakeup already fired."
                .into(),
            parameters_schema: serde_json::json!({
                "type": "object",
                "properties": {
                    "wakeup_id": {
                        "type": "integer",
                        "description": "The id returned by schedule_wakeup."
                    }
                },
                "required": ["wakeup_id"]
            }),
            annotations: None,
            capabilities: ToolSpec::capabilities(&[
                capabilities::READ_ONLY,
                capabilities::SCOPE_AGENT,
                capabilities::SCOPE_AGENT_DIFF,
            ]),
            multiline_params: &[],
            hidden: false,
            title_template: Some("Cancelling wakeup #{wakeup_id}"),
        }
    }

    async fn execute<'a>(
        &self,
        context: &mut ToolContext<'a>,
        input: &mut Self::Input,
    ) -> Result<Self::Output> {
        let wakeups = context
            .services()
            .wakeups
            .as_ref()
            .ok_or_else(|| anyhow!("Wakeups are unavailable in this context"))?;
        wakeups.cancel(input.wakeup_id);
        Ok(CancelWakeupOutput {
            wakeup_id: input.wakeup_id,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mocks::ToolTestFixture;

    #[tokio::test]
    async fn schedule_arms_and_reports_id() {
        let tool = ScheduleWakeupTool;
        let mut fixture = ToolTestFixture::new().with_wakeups();
        let mut context = fixture.context();

        let mut input = ScheduleWakeupInput {
            delay_seconds: 60,
            prompt: "check the build".into(),
        };
        let output = tool.execute(&mut context, &mut input).await.unwrap();
        assert!(output.wakeup_id >= 1);
        assert_eq!(output.delay_seconds, 60);
        let fires_in = output.fires_at.unwrap() - chrono::Utc::now();
        assert!((55..=60).contains(&fires_in.num_seconds()));
    }

    #[test]
    fn ui_output_round_trips() {
        let output = ScheduleWakeupOutput {
            wakeup_id: 3,
            delay_seconds: 1200,
            fires_at: Some(chrono::Utc::now()),
            armed_by: Some("instance".into()),
            fired_at: Some(chrono::Utc::now()),
        };
        let ui = output.render_for_ui(&mut ResourcesTracker::new());
        assert_eq!(ScheduleWakeupOutput::from_ui_output(&ui), Some(output));
    }

    #[test]
    fn results_recorded_without_fire_time_still_parse() {
        let parsed =
            ScheduleWakeupOutput::from_ui_output(r#"{"wakeup_id":1,"delay_seconds":60}"#).unwrap();
        assert_eq!(parsed.fires_at, None);
    }

    #[tokio::test]
    async fn schedule_rejects_zero_delay_and_empty_prompt() {
        let tool = ScheduleWakeupTool;
        let mut fixture = ToolTestFixture::new().with_wakeups();
        let mut context = fixture.context();

        let mut input = ScheduleWakeupInput {
            delay_seconds: 0,
            prompt: "x".into(),
        };
        assert!(tool.execute(&mut context, &mut input).await.is_err());

        let mut input = ScheduleWakeupInput {
            delay_seconds: 10,
            prompt: "   ".into(),
        };
        assert!(tool.execute(&mut context, &mut input).await.is_err());
    }

    #[tokio::test]
    async fn tools_error_without_wakeup_context() {
        let tool = ScheduleWakeupTool;
        let mut fixture = ToolTestFixture::new();
        let mut context = fixture.context();
        let mut input = ScheduleWakeupInput {
            delay_seconds: 10,
            prompt: "x".into(),
        };
        let err = tool.execute(&mut context, &mut input).await.unwrap_err();
        assert!(err.to_string().contains("unavailable"));
    }
}
