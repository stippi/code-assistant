//! `schedule_wakeup` / `cancel_wakeup`: the agent arms a timed continuation
//! of its own session — once after a delay, or recurring on a cron schedule.
//! See `crate::session::wakeup` and `docs/session-wakeups.md`.

use crate::session::wakeup::{WakeupSchedule, format_local, process_instance};
use crate::tools::ToolServicesAccess;
use crate::tools::core::{
    Render, ResourcesTracker, Tool, ToolContext, ToolResult, ToolSpec, capabilities,
};
use anyhow::{Result, anyhow};
use serde::{Deserialize, Serialize};
use std::time::Duration;

/// Upper bound on the delay: wakeups are in-memory and die with the process,
/// so far-future deadlines are better served by application-level schedulers.
const MAX_DELAY_SECONDS: u64 = 7 * 24 * 60 * 60;

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ScheduleWakeupInput {
    /// Fire once, after this many seconds. Exactly one of this and `cron`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delay_seconds: Option<u64>,
    /// Fire at every occurrence of this cron expression (local time).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cron: Option<String>,
    pub prompt: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ScheduleWakeupOutput {
    pub wakeup_id: u64,
    /// Until it fires (a recurring wakeup: first fires).
    pub delay_seconds: u64,
    /// Set for a recurring wakeup; `fires_at` is its first occurrence.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schedule: Option<WakeupSchedule>,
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
        match &self.schedule {
            Some(schedule) => format!(
                "Recurring wakeup #{} armed ({}), first fires in {}s",
                self.wakeup_id, schedule.cron, self.delay_seconds
            ),
            None => format!(
                "Wakeup #{} armed, fires in {}s",
                self.wakeup_id, self.delay_seconds
            ),
        }
    }

    // Leaves out `fired_at`: the text is part of the conversation the model
    // sees and must not change after the fact (prompt cache).
    fn render(&self, _tracker: &mut ResourcesTracker) -> String {
        match &self.schedule {
            Some(schedule) => {
                let first = match self.fires_at {
                    Some(fires_at) => format!(
                        "{} (in {} seconds)",
                        format_local(fires_at),
                        self.delay_seconds
                    ),
                    None => format!("in {} seconds", self.delay_seconds),
                };
                format!(
                    "Recurring wakeup #{id} armed on schedule \"{cron}\" (local time): this \
                     session will be woken with your prompt at every occurrence, first on \
                     {first}. It stays armed after each firing — do not schedule it again; \
                     cancel_wakeup with id {id} stops it. It is not persisted — it is lost if \
                     the application exits.",
                    id = self.wakeup_id,
                    cron = schedule.cron,
                )
            }
            None => format!(
                "Wakeup #{} armed: this session will be woken with your prompt in {} seconds. \
                 It is not persisted — it is lost if the application exits.",
                self.wakeup_id, self.delay_seconds
            ),
        }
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

/// When a requested wakeup fires.
enum When {
    Once(Duration),
    Recurring(WakeupSchedule),
}

#[async_trait::async_trait]
impl Tool for ScheduleWakeupTool {
    type Input = ScheduleWakeupInput;
    type Output = ScheduleWakeupOutput;

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "schedule_wakeup".into(),
            description: "Schedule a wakeup for this session: when it fires, a new turn is \
                started with your prompt injected as a message (prefixed '[scheduled wakeup #<id>]'). \
                Give exactly one of `delay_seconds` or `cron`. \
                Use `delay_seconds` for a one-time wakeup — to check back on long-running or \
                external work instead of polling. \
                Use `cron` for a task the user wants repeated on a schedule (\"every weekday at \
                8:00, summarise my PRs\"): the wakeup fires at every occurrence and stays armed \
                under the same id — do not schedule it again after it fired; stop it with \
                cancel_wakeup. Occurrences missed while the machine slept fire once, not once each. \
                Wakeups are not persisted: they are lost when the application exits."
                .into(),
            parameters_schema: serde_json::json!({
                "type": "object",
                "properties": {
                    "delay_seconds": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": MAX_DELAY_SECONDS,
                        "description": "One-time wakeup: delay until it fires, in seconds."
                    },
                    "cron": {
                        "type": "string",
                        "description": "Recurring wakeup: a standard 5-field cron expression (minute hour day-of-month month day-of-week) in the user's local time zone, e.g. \"0 8 * * 1-5\" for weekdays at 08:00, \"*/30 9-17 * * *\" for every 30 minutes during working hours."
                    },
                    "prompt": {
                        "type": "string",
                        "description": "The message you want to receive when the wakeup fires — write it for your future self (what to check, why)."
                    }
                },
                "required": ["prompt"]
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
        let when = match (input.delay_seconds, input.cron.as_deref()) {
            (Some(_), Some(_)) => {
                return Err(anyhow!(
                    "give either delay_seconds (one-time wakeup) or cron (recurring wakeup), not both"
                ));
            }
            (None, None) => {
                return Err(anyhow!(
                    "give delay_seconds (one-time wakeup) or cron (recurring wakeup)"
                ));
            }
            (Some(delay_seconds), None) => {
                if delay_seconds == 0 || delay_seconds > MAX_DELAY_SECONDS {
                    return Err(anyhow!(
                        "delay_seconds must be between 1 and {MAX_DELAY_SECONDS}"
                    ));
                }
                When::Once(Duration::from_secs(delay_seconds))
            }
            (None, Some(cron)) => When::Recurring(WakeupSchedule::parse(cron)?),
        };
        let prompt = input.prompt.trim();
        if prompt.is_empty() {
            return Err(anyhow!("prompt must not be empty"));
        }

        let wakeups = context
            .services()
            .wakeups
            .as_ref()
            .ok_or_else(|| anyhow!("Wakeups are unavailable in this context"))?;
        match when {
            When::Once(delay) => {
                let wakeup_id = wakeups.arm(delay, prompt.to_string());
                Ok(ScheduleWakeupOutput {
                    wakeup_id,
                    delay_seconds: delay.as_secs(),
                    schedule: None,
                    fires_at: chrono::TimeDelta::from_std(delay)
                        .ok()
                        .map(|delay| chrono::Utc::now() + delay),
                    armed_by: Some(process_instance().to_string()),
                    fired_at: None,
                })
            }
            When::Recurring(schedule) => {
                let (wakeup_id, fires_at) = wakeups
                    .arm_recurring(schedule.clone(), prompt.to_string())
                    .ok_or_else(|| anyhow!("cron expression {:?} never fires", schedule.cron))?;
                let delay_seconds = (fires_at - chrono::Utc::now())
                    .to_std()
                    .unwrap_or_default()
                    .as_secs_f64()
                    .ceil() as u64;
                Ok(ScheduleWakeupOutput {
                    wakeup_id,
                    delay_seconds,
                    schedule: Some(schedule),
                    fires_at: Some(fires_at),
                    armed_by: Some(process_instance().to_string()),
                    fired_at: None,
                })
            }
        }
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
            "Wakeup #{} cancelled (no-op if it had already fired; a recurring one fires no more).",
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
                For a recurring wakeup this stops all future occurrences. \
                A no-op if a one-time wakeup already fired."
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
            delay_seconds: Some(60),
            prompt: "check the build".into(),
            ..Default::default()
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
            schedule: None,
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
            delay_seconds: Some(0),
            prompt: "x".into(),
            ..Default::default()
        };
        assert!(tool.execute(&mut context, &mut input).await.is_err());

        let mut input = ScheduleWakeupInput {
            delay_seconds: Some(10),
            prompt: "   ".into(),
            ..Default::default()
        };
        assert!(tool.execute(&mut context, &mut input).await.is_err());
    }

    #[tokio::test]
    async fn tools_error_without_wakeup_context() {
        let tool = ScheduleWakeupTool;
        let mut fixture = ToolTestFixture::new();
        let mut context = fixture.context();
        let mut input = ScheduleWakeupInput {
            delay_seconds: Some(10),
            prompt: "x".into(),
            ..Default::default()
        };
        let err = tool.execute(&mut context, &mut input).await.unwrap_err();
        assert!(err.to_string().contains("unavailable"));
    }

    #[tokio::test]
    async fn schedule_with_cron_arms_a_recurring_wakeup() {
        let tool = ScheduleWakeupTool;
        let mut fixture = ToolTestFixture::new().with_wakeups();
        let mut context = fixture.context();

        let mut input = ScheduleWakeupInput {
            cron: Some("0 8 * * 1-5".into()),
            prompt: "summarise my PRs".into(),
            ..Default::default()
        };
        let output = tool.execute(&mut context, &mut input).await.unwrap();
        let schedule = WakeupSchedule::parse("0 8 * * 1-5").unwrap();
        assert_eq!(output.schedule, Some(schedule.clone()));
        let fires_at = output.fires_at.unwrap();
        let now = chrono::Utc::now();
        assert!(fires_at > now);
        assert_eq!(schedule.next_after_local(now), Some(fires_at));
        let text = output.render(&mut ResourcesTracker::new());
        assert!(text.contains("Recurring wakeup"), "{text}");
        assert!(text.contains("\"0 8 * * 1-5\""), "{text}");
        assert!(text.contains(&format_local(fires_at)), "{text}");
        assert!(text.contains("do not schedule it again"), "{text}");
    }

    #[tokio::test]
    async fn schedule_takes_exactly_one_of_delay_and_cron() {
        let tool = ScheduleWakeupTool;
        let mut fixture = ToolTestFixture::new().with_wakeups();
        let mut context = fixture.context();

        let mut both = ScheduleWakeupInput {
            delay_seconds: Some(60),
            cron: Some("0 8 * * *".into()),
            prompt: "x".into(),
        };
        let err = tool.execute(&mut context, &mut both).await.unwrap_err();
        assert!(err.to_string().contains("not both"), "{err}");

        let mut neither = ScheduleWakeupInput {
            prompt: "x".into(),
            ..Default::default()
        };
        let err = tool.execute(&mut context, &mut neither).await.unwrap_err();
        assert!(err.to_string().contains("delay_seconds"), "{err}");

        let mut invalid = ScheduleWakeupInput {
            cron: Some("0 0 8 * * 1-5".into()),
            prompt: "x".into(),
            ..Default::default()
        };
        let err = tool.execute(&mut context, &mut invalid).await.unwrap_err();
        assert!(err.to_string().contains("5 fields"), "{err}");
    }

    #[test]
    fn inputs_recorded_before_cron_still_parse() {
        let input: ScheduleWakeupInput =
            serde_json::from_value(serde_json::json!({"delay_seconds": 60, "prompt": "x"}))
                .unwrap();
        assert_eq!(input.delay_seconds, Some(60));
        assert_eq!(input.cron, None);
    }
}
