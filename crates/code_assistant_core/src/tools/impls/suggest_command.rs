//! `suggest_command`: propose a command for the user to run in their own
//! terminal. The frontend shows it with a button that puts it into the
//! terminal's prompt; when the user has run it, the result reaches the
//! agent as a `[terminal]` notification. See
//! `crate::session::user_terminal` and `docs/user-terminal.md`.

use crate::tools::core::{
    Render, ResourcesTracker, Tool, ToolContext, ToolResult, ToolSpec, capabilities,
};
use anyhow::{Result, anyhow};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct SuggestCommandInput {
    pub command: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub explanation: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SuggestCommandOutput {
    pub command: String,
}

impl Render for SuggestCommandOutput {
    fn status(&self) -> String {
        "Command suggested".to_string()
    }

    fn render(&self, _tracker: &mut ResourcesTracker) -> String {
        "The command is shown to the user with a button that puts it into their terminal. \
         Nothing has run yet. If they run it, you get a message starting with `[terminal]` \
         with its output and exit code; do not wait or poll for it."
            .to_string()
    }
}

impl ToolResult for SuggestCommandOutput {
    fn is_success(&self) -> bool {
        true
    }
}

pub struct SuggestCommandTool;

#[async_trait::async_trait]
impl Tool for SuggestCommandTool {
    type Input = SuggestCommandInput;
    type Output = SuggestCommandOutput;

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "suggest_command".into(),
            description: "Suggest a shell command for the user to run in their own terminal \
                (the Terminal panel next to this conversation). The user sees it with a button \
                that puts it into the terminal's prompt; they press Enter, or edit it first. \
                When it finishes, you receive a message starting with `[terminal]` with the \
                command as run, its exit code and output — then continue from there.\n\
                Use it for commands the user should run themselves rather than you: ones that \
                need their credentials, a password or sudo, an interactive login, their \
                confirmation for something consequential, or that need to run outside your \
                sandbox. For commands you can run yourself, use execute_command instead.\n\
                Commands the user runs in that terminal on their own reach you with their next \
                message, in a `<user-terminal>` block."
                .into(),
            parameters_schema: serde_json::json!({
                "type": "object",
                "properties": {
                    "command": {
                        "type": "string",
                        "description": "The command line, as the user would type it at their shell's prompt."
                    },
                    "explanation": {
                        "type": "string",
                        "description": "One short sentence for the user: what it does and why they should run it."
                    }
                },
                "required": ["command"]
            }),
            annotations: None,
            capabilities: ToolSpec::capabilities(&[
                capabilities::READ_ONLY,
                capabilities::SCOPE_AGENT,
                capabilities::SCOPE_AGENT_DIFF,
            ]),
            multiline_params: &["command"],
            hidden: false,
            title_template: Some("Suggesting a command"),
        }
    }

    async fn execute<'a>(
        &self,
        _context: &mut ToolContext<'a>,
        input: &mut Self::Input,
    ) -> Result<Self::Output> {
        let command = input.command.trim();
        if command.is_empty() {
            return Err(anyhow!("command must not be empty"));
        }
        Ok(SuggestCommandOutput {
            command: command.to_string(),
        })
    }
}
