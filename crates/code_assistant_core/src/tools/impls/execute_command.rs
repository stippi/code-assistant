use crate::tools::ToolServicesAccess;
use crate::tools::core::{
    Render, ResourcesTracker, Tool, ToolContext, ToolResult, ToolSpec, capabilities,
};
use crate::ui::UserInterface;
use crate::ui::streaming::DisplayFragment;
use anyhow::{Result, anyhow};
use command_executor::{SandboxCommandRequest, StreamingCallback};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::path::PathBuf;
use tools_core::permissions::{PermissionDecision, PermissionRequest, PermissionRequestReason};

// Input type for the execute_command tool
#[derive(Deserialize, Serialize)]
pub struct ExecuteCommandInput {
    pub project: String,
    pub command_line: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub working_dir: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub ask_user_approval: bool,
    /// Run in a terminal session that goes to the background when the
    /// command is still running after [`BACKGROUND_AFTER`].
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub background: bool,
    /// Former session-mode parameters, no longer offered to the model.
    /// Either one still selects background mode (models trained on
    /// Codex-style tools send them); `tty: false` still selects plain pipes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tty: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub yield_time_ms: Option<u64>,
}

impl ExecuteCommandInput {
    fn runs_in_background(&self) -> bool {
        self.background || self.tty.is_some() || self.yield_time_ms.is_some()
    }
}

// Output type
#[derive(Serialize, Deserialize)]
pub struct ExecuteCommandOutput {
    pub project: String,
    pub command_line: String,
    pub working_dir: Option<PathBuf>,
    pub output: String,
    pub success: bool,
    /// Background mode: id under which the still-running process is tracked.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pty_session_id: Option<u32>,
    /// Exit code, when the process exited (in background mode: before it
    /// went to the background) and reported one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    /// Background mode: the process was still running after
    /// [`BACKGROUND_AFTER`].
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub running: bool,
    /// Background mode: the agent is told with a message when the
    /// still-running process exits.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub notify_on_exit: bool,
    /// The user stopped the command (the run's Stop or the terminal card's
    /// stop button); `output` is what it printed until then. With
    /// `running`, the Stop ended only the wait: the process keeps running.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub stopped: bool,
    /// The command ran into its timeout (in seconds) and was ended;
    /// `output` is what it printed until then.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timed_out_after_secs: Option<u64>,
}

// Render implementation for output formatting
impl Render for ExecuteCommandOutput {
    fn status(&self) -> String {
        if self.running {
            format!(
                "Command running in session {}: {}",
                self.pty_session_id.unwrap_or(0),
                self.command_line
            )
        } else if self.stopped {
            format!("Command stopped by the user: {}", self.command_line)
        } else if self.timed_out_after_secs.is_some() {
            format!("Command timed out: {}", self.command_line)
        } else if self.success {
            format!("Command executed successfully: {}", self.command_line)
        } else {
            format!("Command failed: {}", self.command_line)
        }
    }

    fn render(&self, _tracker: &mut ResourcesTracker) -> String {
        let mut formatted = String::new();

        // Add execution status
        if self.running {
            formatted.push_str(&format!(
                "Status: Still running (session_id: {})\n",
                self.pty_session_id.unwrap_or(0)
            ));
            if self.stopped {
                formatted.push_str(
                    "The wait for output was stopped by the user; the output below is what arrived until then\n",
                );
            }
        } else if self.stopped {
            formatted.push_str(
                "Status: Stopped by the user before it finished; the output below is what it printed until then\n",
            );
        } else if let Some(secs) = self.timed_out_after_secs {
            formatted.push_str(&format!(
                "Status: Timed out after {secs} s and was ended; the output below is what it printed until then\n"
            ));
        } else if self.success {
            formatted.push_str("Status: Success\n");
        } else {
            formatted.push_str("Status: Failed\n");
        }
        if let Some(code) = self.exit_code {
            formatted.push_str(&format!("Exit code: {code}\n"));
        }

        // Add command output with formatting
        formatted.push_str(">>>>> OUTPUT:\n");
        formatted.push_str(&self.output);
        formatted.push_str("\n<<<<< END OF OUTPUT");

        if let Some(session_id) = self.pty_session_id.filter(|_| self.running) {
            formatted.push_str(&format!(
                "\nThe process keeps running in the background. Use the write_stdin tool with session_id {session_id} to send input, poll for more output (empty chars), or interrupt it (chars \"\\u0003\")."
            ));
            if self.notify_on_exit {
                formatted.push_str(&format!(
                    "\nWhen it exits, you receive a message starting with '[background job {session_id} exited]', so there is no need to poll for its completion: continue with other work, or end your turn if there is nothing else to do."
                ));
            }
        }

        formatted
    }

    /// UI display uses raw command output only. The status and delimiters
    /// shown in render() are meant for the LLM context. The terminal card
    /// already conveys success/failure through its header chrome, so
    /// repeating "Status: Success" in the output body is redundant and
    /// causes visual flicker when the card switches between live-PTY and
    /// display-only terminal paths.
    fn render_for_ui(&self, _tracker: &mut ResourcesTracker) -> String {
        self.output.trim_end().to_string()
    }
}

// ToolResult implementation
impl ToolResult for ExecuteCommandOutput {
    fn is_success(&self) -> bool {
        self.success
    }
}

/// Streaming callback of a blocking command: forwards output to the tool's
/// card and tells the executor when the user stopped the command.
struct ToolOutputStreamer<'a> {
    /// The UI and the tool's id, when there is a card to stream to.
    card: Option<(&'a dyn UserInterface, String)>,
    /// Set by the UI's terminal-card stop button to interrupt this command.
    cancel: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
    /// The run's token: the user's Stop interrupts the command the same way.
    run: Option<tools_core::RunCancellation>,
}

impl ToolOutputStreamer<'_> {
    fn display(&self, fragment: impl FnOnce(String) -> DisplayFragment) {
        if let Some((ui, tool_id)) = &self.card {
            let _ = ui.display_fragment(&fragment(tool_id.clone()));
        }
    }

    /// Whether the user stopped the command, by either control.
    fn stop_requested(&self) -> bool {
        self.cancel
            .as_ref()
            .is_some_and(|flag| flag.load(std::sync::atomic::Ordering::Relaxed))
            || self
                .run
                .as_ref()
                .is_some_and(tools_core::RunCancellation::is_cancelled)
    }
}

impl StreamingCallback for ToolOutputStreamer<'_> {
    fn on_output_chunk(&self, chunk: &str) -> Result<()> {
        self.display(|tool_id| DisplayFragment::ToolOutput {
            tool_id,
            chunk: chunk.to_string(),
        });
        Ok(())
    }

    fn on_terminal_output_chunk(&self, bytes: &[u8]) -> Result<()> {
        self.display(|tool_id| DisplayFragment::ToolTerminalOutput {
            tool_id,
            bytes: bytes.to_vec(),
        });
        Ok(())
    }

    fn on_terminal_attached(&self, terminal_id: &str) -> Result<()> {
        self.display(|tool_id| DisplayFragment::ToolTerminal {
            tool_id,
            terminal_id: terminal_id.to_string(),
        });
        Ok(())
    }

    fn on_terminal_exit(&self, exit_code: Option<i32>) -> Result<()> {
        if let Some((ui, tool_id)) = &self.card {
            ui.stream_terminal_exit(tool_id, exit_code);
        }
        Ok(())
    }

    fn tool_id(&self) -> Option<&str> {
        self.card.as_ref().map(|(_, tool_id)| tool_id.as_str())
    }

    fn should_continue(&self) -> bool {
        !self.stop_requested()
    }

    /// The run's Stop wakes the executor at once; the card's flag is
    /// polled between output windows.
    fn stop_signal(&self) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>> {
        match &self.run {
            Some(run) => Box::pin(run.cancelled()),
            None => Box::pin(std::future::pending()),
        }
    }
}

// Tool implementation
pub struct ExecuteCommandTool;

#[async_trait::async_trait]
impl Tool for ExecuteCommandTool {
    type Input = ExecuteCommandInput;
    type Output = ExecuteCommandOutput;

    fn spec(&self) -> ToolSpec {
        let description = concat!(
            "Execute a command line or shell script within a specified project. ",
            "By default, blocks until the command returns by itself and then provides all output at once; ",
            "in that mode it must not be used with commands that would keep running forever, unless combined with a timeout. ",
            "Setting `background` runs the command in an interactive terminal session instead: if it exits within 5 seconds, ",
            "you get its complete result as usual; otherwise the tool returns the output so far and a session_id for the ",
            "write_stdin tool to send input, poll for more output, or interrupt, while the process keeps running in the background. ",
            "Use `background` only for commands you expect to run for a long time (slow builds or test suites, servers, watchers) ",
            "and for interactive programs (ssh, REPLs, sudo). Run ordinary commands, including normal builds and tests that ",
            "finish within a minute or two, without it."
        );
        ToolSpec {
            name: "execute_command".into(),
            description: description.into(),
            parameters_schema: json!({
                "type": "object",
                "properties": {
                    "project": {
                        "examples": ["project-name"],
                        "type": "string",
                        "description": "Name of the project context for the command/script. The reserved values `:config:` and `:system:` instead address the shared user and bundled skill directories (used to run bundled skill scripts)."
                    },
                    "command_line": {
                        "type": "string",
                        "description": "The complete command or shell script to execute"
                    },
                    "working_dir": {
                        "examples": ["Working directory here (optional)"],
                        "type": "string",
                        "description": "Optional: working directory (relative to project root)"
                    },
                    "ask_user_approval": {
                        "type": "boolean",
                        "description": "Set to true if this command must run outside the sandbox (e.g. it needs network access or writes outside the project). The user is asked to approve it while a sandbox is active; without one it has no effect",
                        "default": false
                    },
                    "background": {
                        "type": "boolean",
                        "description": "Run in a terminal session (stdin open) that goes to the background if the command is still running after 5 seconds. Only for long-running or interactive commands.",
                        "default": false
                    }
                },
                "required": ["project", "command_line"]
            }),
            annotations: Some(json!({
                "readOnlyHint": false,
                "idempotentHint": false
            })),
            capabilities: ToolSpec::capabilities(&[
                capabilities::SCOPE_MCP,
                capabilities::SCOPE_AGENT,
                capabilities::SCOPE_AGENT_DIFF,
                capabilities::SCOPE_SUBAGENT_DEFAULT,
                capabilities::SCOPE_SUBAGENT_DEFAULT_DIFF,
            ]),
            multiline_params: &["command_line"],
            hidden: false,
            title_template: Some("Running: {command_line}"),
        }
    }

    async fn execute<'a>(
        &self,
        context: &mut ToolContext<'a>,
        input: &mut Self::Input,
    ) -> Result<Self::Output> {
        let PreparedCommand {
            effective_working_dir,
            sandbox_request,
        } = prepare_command(
            context,
            "execute_command",
            &input.project,
            input.working_dir.as_deref(),
            &input.command_line,
            input.ask_user_approval,
        )
        .await?;
        let working_dir_path = input.working_dir.as_ref().map(PathBuf::from);

        // Background mode: run in a PTY session that can outlive this call.
        if input.runs_in_background() {
            return self
                .execute_session_mode(context, input, effective_working_dir, &sandbox_request)
                .await;
        }

        // A cancel flag lets the UI's stop button interrupt this foreground
        // command; registered under the tool_id, polled by the callback,
        // removed once the command returns.
        let interrupts = context
            .extension::<crate::tools::ToolServices>()
            .and_then(|services| services.terminal_interrupts.clone());
        let cancel = match (&interrupts, &context.tool_id) {
            (Some(interrupts), Some(tool_id)) => Some(interrupts.register(tool_id)),
            _ => None,
        };

        // The callback streams to the card, if any, and lets the executor
        // interrupt the command when the user stops it. Without a card or a
        // way to stop, the executor runs without one.
        let callback = ToolOutputStreamer {
            card: context.ui().zip(context.tool_id.clone()),
            cancel: cancel.clone(),
            run: context.cancellation.clone(),
        };
        let has_callback =
            callback.card.is_some() || callback.cancel.is_some() || callback.run.is_some();
        let result = context
            .command_executor
            .execute_streaming(
                &input.command_line,
                Some(&effective_working_dir),
                has_callback.then_some(&callback as &dyn StreamingCallback),
                Some(&sandbox_request),
            )
            .await;
        let interruption = result.as_ref().ok().and_then(|r| r.interruption);
        let stopped = interruption == Some(command_executor::Interruption::Stop);
        let timed_out_after_secs = match interruption {
            Some(command_executor::Interruption::Timeout(timeout)) => Some(timeout.as_secs()),
            _ => None,
        };

        // Always stop tracking the cancel flag, whether the command
        // succeeded, failed, or was interrupted.
        if let (Some(interrupts), Some(tool_id)) = (&interrupts, &context.tool_id) {
            interrupts.unregister(tool_id);
        }
        let result = result?;

        Ok(ExecuteCommandOutput {
            project: input.project.clone(),
            command_line: input.command_line.clone(),
            working_dir: working_dir_path,
            output: result.output,
            success: result.success,
            pty_session_id: None,
            exit_code: result.exit_code,
            running: false,
            notify_on_exit: false,
            stopped,
            timed_out_after_secs,
        })
    }
}

/// Where and how a command runs, resolved from a tool's input.
pub(crate) struct PreparedCommand {
    pub effective_working_dir: PathBuf,
    pub sandbox_request: SandboxCommandRequest,
}

/// Resolve the scope and working directory of a command and, when
/// `ask_user_approval` is set and a sandbox is active, ask the user to let
/// it run outside the sandbox. Under Full Access there is no sandbox to
/// leave, so nobody is asked. Shared by `execute_command` and `monitor`.
pub(crate) async fn prepare_command(
    // `&mut` for `Send`: the context is not `Sync`.
    context: &mut ToolContext<'_>,
    tool_name: &str,
    project: &str,
    working_dir: Option<&str>,
    command_line: &str,
    ask_user_approval: bool,
) -> Result<PreparedCommand> {
    // Resolve the scope (a project name, or a reserved skills-scope token
    // such as `:config:` / `:system:`) to a sandboxed explorer. This lets
    // bundled skill scripts under `:config:` / `:system:` be executed.
    let explorer = crate::config::explorer_for_scope(context.project_manager(), project)
        .map_err(|e| anyhow!("Failed to resolve scope {}: {}", project, e))?;

    let project_root = explorer.root_dir();

    // Check if working directory is absolute and handle it properly
    let working_dir_path = working_dir.map(PathBuf::from);
    if let Some(dir) = &working_dir_path
        && dir.is_absolute()
    {
        return Err(anyhow!(
            "Working directory must be relative to project root"
        ));
    }

    // Prepare effective working directory
    let effective_working_dir = working_dir_path
        .as_ref()
        .map(|dir| project_root.join(dir))
        .unwrap_or_else(|| project_root.clone());

    let unsandboxed = context
        .extension::<crate::tools::ToolServices>()
        .is_some_and(crate::tools::ToolServices::unsandboxed);
    let mut bypass_sandbox = false;
    if ask_user_approval && !unsandboxed {
        let handler = context.permission_handler.ok_or_else(|| {
            anyhow!(
                "Cannot request user approval: no permission handler configured for {tool_name}"
            )
        })?;

        let decision = handler
            .request_permission(PermissionRequest {
                tool_id: context.tool_id.as_deref(),
                tool_name,
                reason: PermissionRequestReason::ExecuteCommand {
                    command_line,
                    working_dir: Some(effective_working_dir.as_path()),
                },
            })
            .await?;

        match decision {
            PermissionDecision::Denied => {
                return Err(anyhow!(
                    "Command execution cancelled: user denied permission"
                ));
            }
            PermissionDecision::GrantedOnce
            | PermissionDecision::GrantedSession
            | PermissionDecision::GrantedPersistent => {
                bypass_sandbox = true;
            }
        }
    }

    let mut sandbox_request = SandboxCommandRequest::default();
    sandbox_request.writable_roots.push(project_root.clone());
    sandbox_request.bypass_sandbox = bypass_sandbox;

    Ok(PreparedCommand {
        effective_working_dir,
        sandbox_request,
    })
}

/// Background mode: a command still running after this long goes to the
/// background. One that exits sooner is not worth a background job and its
/// exit notification, so its result comes back like a blocking call's.
const BACKGROUND_AFTER: std::time::Duration = std::time::Duration::from_secs(5);

/// Forwards a PTY session's raw output to a tool card for the session's
/// whole lifetime — including between turns, so a background process keeps
/// streaming live colored output while the agent does other work. Bound to
/// the `execute_command` tool_id that started the session; `write_stdin`
/// reactions surface on the same card.
struct UiTerminalSink {
    ui: std::sync::Arc<dyn UserInterface>,
    tool_id: String,
}

impl pty_session::TerminalOutputSink for UiTerminalSink {
    fn emit(&self, bytes: &[u8]) {
        self.ui.stream_terminal_output(&self.tool_id, bytes);
    }

    fn on_exit(&self, exit_code: Option<i32>) {
        self.ui.stream_terminal_exit(&self.tool_id, exit_code);
    }
}

/// Build the live-output sink for a new session, if the context can stream
/// to a UI. Shared by `execute_command` (session creation) so the sink is
/// baked into the session and outlives the creating tool call.
pub(crate) fn terminal_output_sink(
    context: &ToolContext<'_>,
) -> Option<std::sync::Arc<dyn pty_session::TerminalOutputSink>> {
    let services = context.extension::<crate::tools::ToolServices>()?;
    let ui = services.ui.clone()?;
    let tool_id = context.tool_id.clone()?;
    Some(std::sync::Arc::new(UiTerminalSink { ui, tool_id }))
}

impl ExecuteCommandTool {
    async fn execute_session_mode<'a>(
        &self,
        context: &mut ToolContext<'a>,
        input: &ExecuteCommandInput,
        effective_working_dir: PathBuf,
        sandbox_request: &SandboxCommandRequest,
    ) -> Result<ExecuteCommandOutput> {
        let Some(manager) = context
            .extension::<crate::tools::ToolServices>()
            .and_then(|services| services.pty_sessions.clone())
        else {
            return Err(anyhow!(
                "Background commands are not available in this environment; run the command without `background`"
            ));
        };

        let spec = context.command_executor.prepare_pty_spawn(
            &input.command_line,
            &effective_working_dir,
            Some(sandbox_request),
        )?;

        let mut config = pty_session::PtySpawnConfig::from_argv(spec.argv);
        config.env = spec.env;
        config.keep_alive = spec.keep_alive;
        config.tty = input.tty.unwrap_or(true);
        config.working_dir = Some(effective_working_dir);
        // Bind the live-output sink before spawning so raw colored output
        // streams to the card for the session's whole life, independent of
        // this (or any later) tool call's polling window.
        config.output_sink = terminal_output_sink(context);

        let session = std::sync::Arc::new(pty_session::PtySession::spawn(config)?);

        // Announce the terminal before any output exists, so a UI can show
        // the live terminal card (with its stop button) even while the
        // process stays silent. Same signal the blocking PTY executor sends
        // via StreamingCallback::on_terminal_attached.
        if let (Some(ui), Some(tool_id)) = (context.ui(), &context.tool_id) {
            let _ = ui.display_fragment(&DisplayFragment::ToolTerminal {
                tool_id: tool_id.clone(),
                terminal_id: "backend-pty".to_string(),
            });
        }

        // The sink already streams raw colored output live; here we just
        // wait for the window and emit the sanitized text as one plain
        // ToolOutput chunk (model result + text frontends). The user's Stop
        // ends the wait, not the process: it goes to the background at
        // once, and the model learns its session id.
        let collected = session
            .collect_output_until(BACKGROUND_AFTER, context.cancelled())
            .await;
        let stopped = context.is_cancelled();

        if !collected.output.is_empty()
            && let (Some(ui), Some(tool_id)) = (context.ui(), &context.tool_id)
        {
            let _ = ui.display_fragment(&DisplayFragment::ToolOutput {
                tool_id: tool_id.clone(),
                chunk: collected.output.clone(),
            });
        }

        let output = match collected.status {
            pty_session::PtySessionStatus::Running => {
                let session_id = manager.register_with_tool_id(
                    session.clone(),
                    &input.command_line,
                    context.tool_id.clone(),
                );
                // Tell the agent when the process exits, so it can go on
                // with other work instead of polling.
                let notify_on_exit = match &context.services().monitors {
                    Some(monitors) => {
                        monitors.watch_job_exit(
                            &manager,
                            session_id,
                            &session,
                            &input.command_line,
                        );
                        true
                    }
                    None => false,
                };
                ExecuteCommandOutput {
                    project: input.project.clone(),
                    command_line: input.command_line.clone(),
                    working_dir: input.working_dir.as_ref().map(PathBuf::from),
                    output: collected.output,
                    success: true,
                    pty_session_id: Some(session_id),
                    exit_code: None,
                    running: true,
                    notify_on_exit,
                    stopped,
                    timed_out_after_secs: None,
                }
            }
            pty_session::PtySessionStatus::Exited(code) => ExecuteCommandOutput {
                project: input.project.clone(),
                command_line: input.command_line.clone(),
                working_dir: input.working_dir.as_ref().map(PathBuf::from),
                output: collected.output,
                success: code == Some(0),
                pty_session_id: None,
                exit_code: code,
                running: false,
                notify_on_exit: false,
                stopped: false,
                timed_out_after_secs: None,
            },
        };

        Ok(output)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mocks::ToolTestFixture;
    use command_executor::CommandOutput;
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    use tools_core::permissions::PermissionMediator;

    struct TestPermissionMediator {
        decision: PermissionDecision,
        call_count: AtomicUsize,
    }

    impl TestPermissionMediator {
        fn new(decision: PermissionDecision) -> Self {
            Self {
                decision,
                call_count: AtomicUsize::new(0),
            }
        }

        fn calls(&self) -> usize {
            self.call_count.load(Ordering::SeqCst)
        }
    }

    #[async_trait::async_trait]
    impl PermissionMediator for TestPermissionMediator {
        async fn request_permission(
            &self,
            _request: PermissionRequest<'_>,
        ) -> Result<PermissionDecision> {
            self.call_count.fetch_add(1, Ordering::SeqCst);
            Ok(self.decision)
        }
    }

    #[tokio::test]
    async fn test_execute_command_output_rendering() {
        // Create output with test data
        let output = ExecuteCommandOutput {
            project: "test-project".to_string(),
            command_line: "ls -la".to_string(),
            working_dir: Some(PathBuf::from("src")),
            output: "file1.rs\nfile2.rs".to_string(),
            success: true,
            pty_session_id: None,
            exit_code: None,
            running: false,
            notify_on_exit: false,
            stopped: false,
            timed_out_after_secs: None,
        };

        let mut tracker = ResourcesTracker::new();
        let rendered = output.render(&mut tracker);

        // Verify rendering
        assert!(rendered.contains("Status: Success"));
        assert!(rendered.contains("file1.rs\nfile2.rs"));
    }

    #[tokio::test]
    async fn test_execute_command_failure_rendering() {
        // Create output with failed command data
        let output = ExecuteCommandOutput {
            project: "test-project".to_string(),
            command_line: "rm -rf /tmp/nonexistent".to_string(),
            working_dir: None,
            output: "rm: cannot remove '/tmp/nonexistent': No such file or directory".to_string(),
            success: false,
            pty_session_id: None,
            exit_code: None,
            running: false,
            notify_on_exit: false,
            stopped: false,
            timed_out_after_secs: None,
        };

        let mut tracker = ResourcesTracker::new();
        let rendered = output.render(&mut tracker);

        // Verify rendering for failed command
        assert!(rendered.contains("Status: Failed"));
        assert!(rendered.contains("cannot remove"));
    }

    #[tokio::test]
    async fn test_execute_command_success() -> Result<()> {
        // Create test fixture with command executor and UI
        let mut fixture = ToolTestFixture::with_command_responses(vec![Ok(
            CommandOutput::success("Command output"),
        )])
        .with_ui()
        .with_tool_id("test-tool-1".to_string());
        let mut context = fixture.context();

        // Create input
        let mut input = ExecuteCommandInput {
            project: "test".to_string(),
            command_line: "ls -la".to_string(),
            working_dir: Some("src".to_string()),
            ask_user_approval: false,
            background: false,
            tty: None,
            yield_time_ms: None,
        };

        // Execute tool
        let tool = ExecuteCommandTool;
        let result = tool.execute(&mut context, &mut input).await?;

        // Verify result
        assert_eq!(result.command_line, "ls -la");
        assert_eq!(result.output, "Command output"); // Match expected output from mock
        assert!(result.success);

        // Verify command was executed with correct parameters
        let commands = fixture.command_executor().get_captured_commands();
        assert_eq!(commands.len(), 1);
        assert_eq!(commands[0].command_line, "ls -la");
        assert_eq!(commands[0].working_dir, Some(PathBuf::from("./root/src")));

        Ok(())
    }

    #[tokio::test]
    async fn test_execute_command_failure() -> Result<()> {
        // Create test fixture with failing command executor and UI
        let mut fixture = ToolTestFixture::with_command_responses(vec![Ok(CommandOutput::exited(
            Some(1),
            "Command failed: permission denied",
        ))])
        .with_ui()
        .with_tool_id("test-tool-2".to_string());
        let mut context = fixture.context();

        // Create input
        let mut input = ExecuteCommandInput {
            project: "test".to_string(),
            command_line: "rm -rf /tmp/nonexistent".to_string(),
            working_dir: None,
            ask_user_approval: false,
            background: false,
            tty: None,
            yield_time_ms: None,
        };

        // Execute tool
        let tool = ExecuteCommandTool;
        let result = tool.execute(&mut context, &mut input).await?;

        // Verify result shows failure
        assert_eq!(result.command_line, "rm -rf /tmp/nonexistent");
        assert_eq!(result.output, "Command failed: permission denied");
        assert!(!result.success);

        // Verify command was executed
        let commands = fixture.command_executor().get_captured_commands();
        assert_eq!(commands.len(), 1);
        assert_eq!(commands[0].command_line, "rm -rf /tmp/nonexistent");
        assert_eq!(commands[0].working_dir, Some(PathBuf::from("./root")));

        Ok(())
    }

    #[tokio::test]
    async fn test_execute_command_reports_exit_code() -> Result<()> {
        let mut fixture = ToolTestFixture::with_command_responses(vec![Ok(CommandOutput::exited(
            Some(3),
            "2 warnings",
        ))]);
        let mut context = fixture.context();

        let mut input = ExecuteCommandInput {
            project: "test".to_string(),
            command_line: "python3 check.py".to_string(),
            working_dir: None,
            ask_user_approval: false,
            background: false,
            tty: None,
            yield_time_ms: None,
        };

        let result = ExecuteCommandTool.execute(&mut context, &mut input).await?;

        assert_eq!(result.exit_code, Some(3));
        let rendered = result.render(&mut ResourcesTracker::new());
        assert!(rendered.contains("Status: Failed\nExit code: 3\n"));

        Ok(())
    }

    #[tokio::test]
    async fn the_executor_decides_whether_a_command_was_stopped() -> Result<()> {
        let mut fixture = ToolTestFixture::with_command_responses(vec![Ok(
            CommandOutput::interrupted(command_executor::Interruption::Stop, Some(130), "partial"),
        )]);
        let mut context = fixture.context();
        let mut input = blocking_input("make");
        input.project = "test".to_string();

        let result = ExecuteCommandTool.execute(&mut context, &mut input).await?;

        assert!(result.stopped);
        assert!(!result.success);
        assert_eq!(result.output, "partial");
        Ok(())
    }

    #[tokio::test]
    async fn a_timed_out_command_says_so_and_keeps_its_output() -> Result<()> {
        let mut fixture =
            ToolTestFixture::with_command_responses(vec![Ok(CommandOutput::interrupted(
                command_executor::Interruption::Timeout(std::time::Duration::from_secs(300)),
                None,
                "compiling...",
            ))]);
        let mut context = fixture.context();
        let mut input = blocking_input("make");
        input.project = "test".to_string();

        let result = ExecuteCommandTool.execute(&mut context, &mut input).await?;

        assert!(!result.stopped);
        assert_eq!(result.timed_out_after_secs, Some(300));
        assert_eq!(result.status(), "Command timed out: make");
        let rendered = result.render(&mut ResourcesTracker::new());
        assert!(
            rendered.starts_with(
                "Status: Timed out after 300 s and was ended; the output below is what it printed until then\n"
            ),
            "{rendered}"
        );
        assert!(rendered.contains("compiling..."), "{rendered}");
        Ok(())
    }

    #[tokio::test]
    async fn test_execute_command_streaming() -> Result<()> {
        // Create test fixture with multi-line output and UI for streaming
        let mut fixture = ToolTestFixture::with_command_responses(vec![Ok(
            CommandOutput::success("Line 1\nLine 2\nLine 3\n"),
        )])
        .with_ui()
        .with_tool_id("test-streaming-tool".to_string());
        let mut context = fixture.context();

        // Create input
        let mut input = ExecuteCommandInput {
            project: "test".to_string(),
            command_line: "echo 'test'".to_string(),
            working_dir: None,
            ask_user_approval: false,
            background: false,
            tty: None,
            yield_time_ms: None,
        };

        // Execute tool
        let tool = ExecuteCommandTool;
        let result = tool.execute(&mut context, &mut input).await?;

        // Verify result
        assert!(result.success);
        assert_eq!(result.output, "Line 1\nLine 2\nLine 3\n");

        // Verify streaming output was captured
        let streaming_output = fixture.ui().unwrap().get_streaming_output();
        assert!(
            !streaming_output.is_empty(),
            "Should have received streaming output"
        );

        // The streaming output should contain the individual lines
        println!("Streaming output received: {streaming_output:?}");

        Ok(())
    }

    #[tokio::test]
    async fn test_execute_command_without_permission_flag_does_not_prompt() -> Result<()> {
        let mediator = Arc::new(TestPermissionMediator::new(PermissionDecision::GrantedOnce));
        let mut fixture = ToolTestFixture::with_command_responses(vec![Ok(
            CommandOutput::success("Command output"),
        )])
        .with_permission_handler(mediator.clone())
        .with_ui()
        .with_tool_id("test-tool-permission-free".to_string());
        let mut context = fixture.context();

        let mut input = ExecuteCommandInput {
            project: "test".to_string(),
            command_line: "ls".to_string(),
            working_dir: None,
            ask_user_approval: false,
            background: false,
            tty: None,
            yield_time_ms: None,
        };

        let tool = ExecuteCommandTool;
        let _ = tool.execute(&mut context, &mut input).await?;

        assert_eq!(
            mediator.calls(),
            0,
            "Permission handler should not be invoked without flag"
        );

        Ok(())
    }

    #[tokio::test]
    async fn test_execute_command_permission_denied() {
        let mediator = Arc::new(TestPermissionMediator::new(PermissionDecision::Denied));
        let mut fixture = ToolTestFixture::with_command_responses(vec![Ok(
            CommandOutput::success("Command output"),
        )])
        .with_permission_handler(mediator.clone())
        .with_ui()
        .with_tool_id("test-tool-permission-denied".to_string());
        let mut context = fixture.context();

        let mut input = ExecuteCommandInput {
            project: "test".to_string(),
            command_line: "ls".to_string(),
            working_dir: None,
            ask_user_approval: true,
            background: false,
            tty: None,
            yield_time_ms: None,
        };

        let tool = ExecuteCommandTool;
        let result = tool.execute(&mut context, &mut input).await;
        assert!(result.is_err(), "Execution should fail when user denies");
        assert_eq!(mediator.calls(), 1);
    }

    #[tokio::test]
    async fn test_execute_command_permission_bypasses_sandbox() -> Result<()> {
        let mediator = Arc::new(TestPermissionMediator::new(PermissionDecision::GrantedOnce));
        let mut fixture = ToolTestFixture::with_command_responses(vec![Ok(
            CommandOutput::success("Command output"),
        )])
        .with_permission_handler(mediator.clone())
        .with_ui()
        .with_tool_id("test-tool-permission-bypass".to_string());
        let mut context = fixture.context();

        let mut input = ExecuteCommandInput {
            project: "test".to_string(),
            command_line: "ls".to_string(),
            working_dir: None,
            ask_user_approval: true,
            background: false,
            tty: None,
            yield_time_ms: None,
        };

        let tool = ExecuteCommandTool;
        let result = tool.execute(&mut context, &mut input).await?;
        assert!(result.success);
        assert_eq!(mediator.calls(), 1);

        let commands = fixture.command_executor().get_captured_commands();
        assert_eq!(commands.len(), 1);
        let sandbox_request = commands[0]
            .sandbox_request
            .as_ref()
            .expect("sandbox request should be present");
        assert!(
            sandbox_request.bypass_sandbox,
            "bypass flag should be set after approval"
        );

        Ok(())
    }

    #[tokio::test]
    async fn full_access_runs_an_escalating_command_without_asking() -> Result<()> {
        let mediator = Arc::new(TestPermissionMediator::new(PermissionDecision::Denied));
        let mut fixture = ToolTestFixture::with_command_responses(vec![Ok(
            CommandOutput::success("Command output"),
        )])
        .with_sandbox_policy(sandbox::SandboxPolicy::DangerFullAccess)
        .with_permission_handler(mediator.clone())
        .with_ui()
        .with_tool_id("test-tool-full-access".to_string());
        let mut context = fixture.context();

        let mut input = ExecuteCommandInput {
            project: "test".to_string(),
            command_line: "ls".to_string(),
            working_dir: None,
            ask_user_approval: true,
            background: false,
            tty: None,
            yield_time_ms: None,
        };

        let result = ExecuteCommandTool.execute(&mut context, &mut input).await?;
        assert!(result.success);
        assert_eq!(mediator.calls(), 0, "nothing to leave, nobody to ask");
        assert_eq!(fixture.command_executor().get_captured_commands().len(), 1);
        Ok(())
    }

    #[tokio::test]
    async fn a_sandbox_asks_before_an_escalating_command() {
        let mediator = Arc::new(TestPermissionMediator::new(PermissionDecision::Denied));
        let mut fixture = ToolTestFixture::with_command_responses(vec![Ok(
            CommandOutput::success("Command output"),
        )])
        .with_sandbox_policy(sandbox::SandboxPolicy::new_workspace_write())
        .with_permission_handler(mediator.clone())
        .with_ui()
        .with_tool_id("test-tool-sandboxed".to_string());
        let mut context = fixture.context();

        let mut input = ExecuteCommandInput {
            project: "test".to_string(),
            command_line: "curl example.com".to_string(),
            working_dir: None,
            ask_user_approval: true,
            background: false,
            tty: None,
            yield_time_ms: None,
        };

        let result = ExecuteCommandTool.execute(&mut context, &mut input).await;
        assert!(result.is_err(), "the user denied leaving the sandbox");
        assert_eq!(mediator.calls(), 1);
        assert!(
            fixture
                .command_executor()
                .get_captured_commands()
                .is_empty()
        );
    }

    /// Session-mode tests spawn real processes, so they need a project
    /// whose root exists on disk.
    fn session_mode_fixture(dir: &std::path::Path) -> ToolTestFixture {
        let explorer =
            crate::mocks::MockExplorer::new(Default::default(), None).with_root(dir.to_path_buf());
        let project_manager = crate::mocks::MockProjectManager::new().with_project_path(
            "real",
            dir.to_path_buf(),
            Box::new(explorer),
        );
        ToolTestFixture::with_project_manager(project_manager).with_pty_sessions()
    }

    fn background_input(command_line: &str) -> ExecuteCommandInput {
        ExecuteCommandInput {
            project: "real".to_string(),
            command_line: command_line.to_string(),
            working_dir: None,
            ask_user_approval: false,
            background: true,
            tty: None,
            yield_time_ms: None,
        }
    }

    /// Poll the mock UI's live terminal text until it contains `needle` or the
    /// timeout elapses, returning the last observed text either way. Session
    /// mode spawns a login shell, whose startup latency on a loaded CI runner
    /// makes exact wall-clock timing of the first output unreliable.
    async fn wait_for_terminal_text(
        fixture: &ToolTestFixture,
        needle: &str,
        timeout: std::time::Duration,
    ) -> String {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let text = fixture.ui().unwrap().get_terminal_output_text();
            if text.contains(needle) || tokio::time::Instant::now() >= deadline {
                return text;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn session_mode_returns_session_id_while_running() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut fixture = session_mode_fixture(dir.path());
        let mut context = fixture.context();

        // Do not assume the login shell prints within the first yield window.
        // Gate output on stdin so a silent first response is exercised on every
        // run, not just when a loaded CI runner starts the shell slowly.
        let mut input = background_input("read -r release; echo started; read -r finish");
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(20),
            ExecuteCommandTool.execute(&mut context, &mut input),
        )
        .await
        .expect("session mode must yield without waiting for command output")?;

        assert!(result.running, "process should still be running");
        assert!(result.success, "a running session is not a failure");
        let session_id = result
            .pty_session_id
            .expect("session id for running process");
        assert_eq!(result.exit_code, None);

        drop(context);
        let manager = fixture.pty_sessions().unwrap();
        let session = manager.get(session_id).expect("session should be tracked");
        session.write(b"go\n")?;
        let mut output = result.output;
        let observed = tokio::time::timeout(std::time::Duration::from_secs(10), async {
            while !output.contains("started") {
                let chunk = session
                    .collect_output(std::time::Duration::from_millis(100))
                    .await;
                output.push_str(&chunk.output);
                if matches!(chunk.status, pty_session::PtySessionStatus::Exited(_)) {
                    break;
                }
            }
        })
        .await;
        session.terminate();
        assert!(
            observed.is_ok() && output.contains("started"),
            "output should arrive after releasing the command: {output:?}"
        );
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn session_mode_reports_exit_within_yield_window() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut fixture = session_mode_fixture(dir.path());
        let mut context = fixture.context();

        let mut input = background_input("echo done; exit 3");
        let result = ExecuteCommandTool.execute(&mut context, &mut input).await?;

        assert!(!result.running);
        assert!(!result.success);
        assert_eq!(result.exit_code, Some(3));
        assert_eq!(result.pty_session_id, None);
        assert!(result.output.contains("done"), "output: {}", result.output);

        drop(context);
        assert!(
            fixture.pty_sessions().unwrap().list().is_empty(),
            "exited processes should not be tracked"
        );
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn background_command_that_exits_quickly_returns_like_a_blocking_one() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut fixture = session_mode_fixture(dir.path());
        let mut context = fixture.context();

        let mut input = background_input("sleep 1; echo built");
        let result = ExecuteCommandTool.execute(&mut context, &mut input).await?;

        assert!(
            !result.running,
            "a quick command must not go to the background"
        );
        assert_eq!(result.exit_code, Some(0));
        assert!(result.output.contains("built"), "output: {}", result.output);
        Ok(())
    }

    #[test]
    fn former_session_parameters_select_background_mode() {
        let input = |extra: serde_json::Value| {
            let mut json = json!({"project": "p", "command_line": "make"});
            json.as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            serde_json::from_value::<ExecuteCommandInput>(json).unwrap()
        };
        assert!(!input(json!({})).runs_in_background());
        assert!(input(json!({"background": true})).runs_in_background());
        assert!(input(json!({"yield_time_ms": 1000})).runs_in_background());
        assert!(input(json!({"tty": false})).runs_in_background());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn session_mode_without_registry_fails_gracefully() {
        let dir = tempfile::tempdir().unwrap();
        let explorer = crate::mocks::MockExplorer::new(Default::default(), None)
            .with_root(dir.path().to_path_buf());
        let project_manager = crate::mocks::MockProjectManager::new().with_project_path(
            "real",
            dir.path().to_path_buf(),
            Box::new(explorer),
        );
        // No .with_pty_sessions() — e.g. the MCP server context.
        let mut fixture = ToolTestFixture::with_project_manager(project_manager);
        let mut context = fixture.context();

        let mut input = background_input("echo hi");
        let result = ExecuteCommandTool.execute(&mut context, &mut input).await;
        let error = result
            .err()
            .expect("session mode should fail without a registry");
        assert!(
            error.to_string().contains("not available"),
            "error: {error}"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn session_mode_streams_raw_chunks_and_plain_text() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut fixture = session_mode_fixture(dir.path())
            .with_ui()
            .with_tool_id("tool-stream-1".to_string());
        let mut context = fixture.context();

        let mut input = background_input("printf '\\033[32mgreen\\033[0m\\n'");
        let result = ExecuteCommandTool.execute(&mut context, &mut input).await?;

        assert!(!result.running);
        assert!(result.output.contains("green"), "output: {}", result.output);
        assert!(
            !result.output.contains('\u{1b}'),
            "LLM-facing output must be ANSI-free: {:?}",
            result.output
        );

        drop(context);
        let streaming = fixture.ui().unwrap().get_streaming_output();
        assert!(
            streaming.iter().any(|s| s.starts_with("[terminal-bytes:")),
            "raw terminal chunks should stream live: {streaming:?}"
        );
        assert!(
            streaming
                .iter()
                .any(|s| s.contains("green") && !s.contains('\u{1b}')),
            "a plain-text chunk should stream too: {streaming:?}"
        );
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn background_session_keeps_streaming_after_the_tool_call_returns() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut fixture = session_mode_fixture(dir.path())
            .with_ui()
            .with_tool_id("tool-bg-1".to_string());

        // The tool returns while the process is still running, before it
        // prints the delayed "LATE" marker. The gap between the
        // markers is generous so that login-shell startup latency (session
        // mode spawns `$SHELL -l -c ...`) on a loaded CI runner cannot blur
        // EARLY into LATE.
        let session_id = {
            let mut context = fixture.context();
            let mut input =
                background_input("printf 'EARLY\\n'; sleep 8; printf 'LATE\\n'; sleep 30");
            let result = ExecuteCommandTool.execute(&mut context, &mut input).await?;
            assert!(result.running, "process should outlive the tool call");
            result.pty_session_id.expect("running session has an id")
        };
        // The tool call is over (context dropped). The agent would now be
        // doing other work — no tool is polling the session.

        // The login shell may still be starting up when the tool returns, so
        // don't demand EARLY at that exact instant; poll for it (comfortably
        // within the 3s left of the gap before LATE). This is the "output keeps streaming
        // with no tool call polling the session" guarantee.
        let streamed_early =
            wait_for_terminal_text(&fixture, "EARLY", std::time::Duration::from_secs(2)).await;
        assert!(
            streamed_early.contains("EARLY"),
            "early output should have streamed: {streamed_early:?}"
        );
        assert!(
            !streamed_early.contains("LATE"),
            "the delayed output cannot have streamed yet: {streamed_early:?}"
        );

        // Wait past the delay without any tool call touching the session.
        let streamed_later =
            wait_for_terminal_text(&fixture, "LATE", std::time::Duration::from_secs(10)).await;
        assert!(
            streamed_later.contains("LATE"),
            "output produced between turns should keep streaming to the card: {streamed_later:?}"
        );

        fixture
            .pty_sessions()
            .unwrap()
            .get(session_id)
            .unwrap()
            .terminate();
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn background_job_exit_is_announced() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let (mut fixture, notifications) =
            session_mode_fixture(dir.path()).with_recorded_monitors();
        let mut context = fixture.context();

        let mut input = background_input("sleep 6; echo built; exit 2");
        let result = ExecuteCommandTool.execute(&mut context, &mut input).await?;
        assert!(result.running);
        assert!(result.notify_on_exit);
        let session_id = result.pty_session_id.unwrap();
        let rendered = result.render(&mut ResourcesTracker::new());
        assert!(
            rendered.contains(&format!("[background job {session_id} exited]")),
            "{rendered}"
        );

        let delivered = notifications.wait_for(1).await;
        assert_eq!(
            delivered,
            vec![crate::session::monitor::job_exited_message(
                session_id,
                "sleep 6; echo built; exit 2",
                Some(2)
            )]
        );

        // The output is still there to read.
        drop(context);
        let session = fixture.pty_sessions().unwrap().get(session_id).unwrap();
        let rest = session
            .collect_output(std::time::Duration::from_secs(1))
            .await;
        assert!(rest.output.contains("built"), "{}", rest.output);
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_stop_ends_the_first_wait_and_the_process_keeps_running() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut fixture = session_mode_fixture(dir.path());
        let cancellation = tools_core::RunCancellation::default();
        let mut context = fixture.context();
        context.cancellation = Some(cancellation.clone());

        let mut input = background_input("echo started; sleep 30");
        let stopper = tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(1000)).await;
            cancellation.cancel();
            std::time::Instant::now()
        });
        let result = ExecuteCommandTool.execute(&mut context, &mut input).await?;
        let took = stopper.await?.elapsed();

        assert!(took < std::time::Duration::from_millis(500), "{took:?}");
        assert!(result.running, "a background process outlives the stop");
        assert!(result.stopped);
        // No word on the output: the login shell may not have printed yet.
        let session_id = result
            .pty_session_id
            .expect("the model gets the session id");
        let rendered = result.render(&mut ResourcesTracker::new());
        assert!(rendered.contains("stopped by the user"), "{rendered}");
        assert!(
            rendered.contains(&format!("session_id: {session_id}")),
            "{rendered}"
        );

        drop(context);
        let manager = fixture.pty_sessions().unwrap();
        let session = manager.get(session_id).expect("the session is tracked");
        assert_eq!(session.status(), pty_session::PtySessionStatus::Running);
        manager.terminate_all();
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn session_mode_render_advertises_write_stdin() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut fixture = session_mode_fixture(dir.path());
        let mut context = fixture.context();

        let mut input = background_input("sleep 30");
        let result = ExecuteCommandTool.execute(&mut context, &mut input).await?;

        let mut tracker = ResourcesTracker::new();
        let rendered = result.render(&mut tracker);
        let session_id = result.pty_session_id.unwrap();
        assert!(rendered.contains("Still running"));
        assert!(rendered.contains(&format!("session_id: {session_id}")));
        assert!(rendered.contains("write_stdin"));

        drop(context);
        fixture.pty_sessions().unwrap().terminate_all();
        Ok(())
    }

    fn blocking_input(command_line: &str) -> ExecuteCommandInput {
        ExecuteCommandInput {
            background: false,
            ..background_input(command_line)
        }
    }

    /// Run a blocking `sleep` on the PTY executor and stop the run once it
    /// printed; returns the result and how long the call took after the
    /// stop. The stop lands just after the executor's 2-second output
    /// window turned over, so a stop seen only between windows would take
    /// almost a whole window.
    async fn stop_blocking_sleep(
        fixture: &mut ToolTestFixture,
    ) -> Result<(ExecuteCommandOutput, std::time::Duration)> {
        stop_blocking_sleep_on(fixture, &command_executor::PtyCommandExecutor).await
    }

    async fn stop_blocking_sleep_on(
        fixture: &mut ToolTestFixture,
        executor: &dyn command_executor::CommandExecutor,
    ) -> Result<(ExecuteCommandOutput, std::time::Duration)> {
        let cancellation = tools_core::RunCancellation::default();
        let mut context = fixture.context();
        context.command_executor = executor;
        context.cancellation = Some(cancellation.clone());
        let mut input = blocking_input("echo started; sleep 30");
        let stopper = tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(2200)).await;
            cancellation.cancel();
            std::time::Instant::now()
        });
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(20),
            ExecuteCommandTool.execute(&mut context, &mut input),
        )
        .await
        .expect("Stop did not end the command")?;
        let stopped_at = stopper.await?;
        Ok((result, stopped_at.elapsed()))
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn stop_ends_a_blocking_command_and_returns_its_output() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut fixture = session_mode_fixture(dir.path())
            .with_ui()
            .with_tool_id("tool-1".to_string());

        let (result, elapsed) = stop_blocking_sleep(&mut fixture).await?;

        assert!(
            elapsed < std::time::Duration::from_millis(1500),
            "{elapsed:?}"
        );
        assert!(!result.success);
        assert!(result.stopped);
        assert!(result.output.contains("started"), "{}", result.output);
        let rendered = result.render(&mut ResourcesTracker::new());
        assert!(rendered.contains("Stopped by the user"), "{rendered}");
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn stop_ends_a_blocking_command_without_a_ui() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut fixture = session_mode_fixture(dir.path());

        let (result, elapsed) = stop_blocking_sleep(&mut fixture).await?;

        assert!(
            elapsed < std::time::Duration::from_millis(1500),
            "{elapsed:?}"
        );
        assert!(result.stopped);
        assert!(result.output.contains("started"), "{}", result.output);
        Ok(())
    }

    /// Sub-agents run commands through the plain executor, without a card.
    #[tokio::test(flavor = "multi_thread")]
    async fn stop_ends_a_blocking_command_on_the_plain_executor() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut fixture = session_mode_fixture(dir.path());

        let (result, elapsed) =
            stop_blocking_sleep_on(&mut fixture, &command_executor::DefaultCommandExecutor).await?;

        assert!(
            elapsed < std::time::Duration::from_millis(1500),
            "{elapsed:?}"
        );
        assert!(result.stopped);
        assert!(result.output.contains("started"), "{}", result.output);
        Ok(())
    }
}
