use anyhow::Result;
use std::path::{Path, PathBuf};

mod default_executor;
mod driver;
#[cfg(test)]
mod executor_tests;
mod pty_executor;
mod sandboxed_executor;
mod shell;
pub use default_executor::DefaultCommandExecutor;
pub use driver::{DEFAULT_TIMEOUT, wait_for_interruption};
pub use pty_executor::PtyCommandExecutor;
pub use sandboxed_executor::SandboxedCommandExecutor;
pub use shell::{Shell, ShellKind, shell};

#[derive(Clone, Debug, Default)]
pub struct CommandOutput {
    pub success: bool,
    /// The process's exit code; `None` when it was killed by a signal,
    /// interrupted, or the backend reports no code.
    pub exit_code: Option<i32>,
    pub output: String,
    /// Set when the command did not end by itself: it was ended at its
    /// timeout or at a stop request, and `output` is what it printed until
    /// then.
    pub interruption: Option<Interruption>,
}

/// Why a command was ended before it finished.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Interruption {
    /// It ran longer than this timeout.
    Timeout(std::time::Duration),
    /// The caller asked to stop it (`StreamingCallback::should_continue`).
    Stop,
}

impl CommandOutput {
    /// A process that exited with `exit_code`; only code 0 is a success.
    pub fn exited(exit_code: Option<i32>, output: impl Into<String>) -> Self {
        Self {
            success: exit_code == Some(0),
            exit_code,
            output: output.into(),
            interruption: None,
        }
    }

    /// A process that was ended for `interruption`; never a success.
    /// `exit_code` is what it reported when it went, if anything.
    pub fn interrupted(
        interruption: Interruption,
        exit_code: Option<i32>,
        output: impl Into<String>,
    ) -> Self {
        Self {
            success: false,
            exit_code,
            output: output.into(),
            interruption: Some(interruption),
        }
    }

    /// A process that exited with code 0.
    pub fn success(output: impl Into<String>) -> Self {
        Self::exited(Some(0), output)
    }
}

#[derive(Clone, Debug, Default)]
pub struct SandboxCommandRequest {
    pub writable_roots: Vec<PathBuf>,
    pub read_only: bool,
    pub bypass_sandbox: bool,
}

/// Callback trait for streaming command output
pub trait StreamingCallback: Send + Sync {
    fn on_output_chunk(&self, chunk: &str) -> Result<()>;

    /// Raw terminal output (ANSI escape sequences included), for frontends
    /// that render it in a terminal emulator. Plain-text consumers keep
    /// using `on_output_chunk` and can ignore this.
    fn on_terminal_output_chunk(&self, _bytes: &[u8]) -> Result<()> {
        Ok(())
    }

    fn on_terminal_attached(&self, _terminal_id: &str) -> Result<()> {
        Ok(())
    }

    /// The process exited (`exit_code` is `None` when no code is known).
    /// Lets a terminal-emulator frontend mark its display-only terminal
    /// finished; plain-text consumers can ignore it.
    fn on_terminal_exit(&self, _exit_code: Option<i32>) -> Result<()> {
        Ok(())
    }

    /// Returns the tool invocation ID associated with this callback, if any.
    fn tool_id(&self) -> Option<&str> {
        None
    }

    /// Whether the command should keep running. Executors poll this (see
    /// [`wait_for_interruption`]); returning `false` makes them end the
    /// command and return its output so far with [`Interruption::Stop`]
    /// (used by the UI's terminal-card stop button and the run's Stop).
    /// Default `true`.
    fn should_continue(&self) -> bool {
        true
    }

    /// Resolves when `should_continue` may have turned `false`, so an
    /// executor checks it at once instead of at its next poll. Default:
    /// never; `should_continue` is still polled.
    fn stop_signal(&self) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>> {
        Box::pin(std::future::pending())
    }
}

/// A prepared spawn for a long-lived interactive (PTY) session: the argv to
/// run, extra environment, and an opaque guard the spawned session must keep
/// alive (e.g. the temp file holding a sandbox profile the argv references).
pub struct PtySpawnSpec {
    pub argv: Vec<String>,
    pub env: Vec<(String, String)>,
    pub keep_alive: Option<Box<dyn std::any::Any + Send>>,
}

impl PtySpawnSpec {
    /// Plain, unsandboxed "run through the user's shell" spawn.
    pub fn shell(command_line: &str) -> Self {
        let argv = shell().argv(command_line);
        Self {
            argv,
            env: Vec::new(),
            keep_alive: None,
        }
    }
}

#[async_trait::async_trait]
pub trait CommandExecutor: Send + Sync {
    async fn execute(
        &self,
        command_line: &str,
        working_dir: Option<&PathBuf>,
        sandbox_request: Option<&SandboxCommandRequest>,
    ) -> Result<CommandOutput>;

    /// Execute command with streaming output callback
    async fn execute_streaming(
        &self,
        command_line: &str,
        working_dir: Option<&PathBuf>,
        callback: Option<&dyn StreamingCallback>,
        sandbox_request: Option<&SandboxCommandRequest>,
    ) -> Result<CommandOutput>;

    /// Prepare the argv (and env/guard) for spawning `command_line` as a
    /// long-lived interactive session, applying the executor's sandbox
    /// wrapping. The caller spawns the process itself — sessions outlive a
    /// single `execute` call, so they can't run through the executor.
    fn prepare_pty_spawn(
        &self,
        command_line: &str,
        _working_dir: &Path,
        _sandbox_request: Option<&SandboxCommandRequest>,
    ) -> Result<PtySpawnSpec> {
        Ok(PtySpawnSpec::shell(command_line))
    }
}

/// Quote a path for the current platform so spaces and special chars are preserved when passed
/// through the shell. This is a best-effort helper; it does not aim to be a full shell-quoting lib.
pub fn shell_quote_path(path: &Path) -> String {
    #[cfg(target_family = "unix")]
    {
        let s = path.to_string_lossy();
        // Only quote if whitespace is present; basic behavior for tests
        if s.chars().any(|c| c.is_whitespace()) {
            let escaped = s.replace('\'', "'\\''");
            format!("'{escaped}'")
        } else {
            s.to_string()
        }
    }

    #[cfg(target_family = "windows")]
    {
        let s = path.to_string_lossy();
        if s.chars().any(|c| c.is_whitespace()) {
            // Surround with double quotes and escape internal quotes by doubling them
            let escaped = s.replace('"', "\"\"");
            format!("\"{escaped}\"")
        } else {
            s.to_string()
        }
    }
}

/// Build a formatter command line from a template. If the template contains the {path} placeholder,
/// it will be replaced with the (quoted) relative path. If not present, the template is returned as-is.
pub fn build_format_command(template: &str, relative_path: &Path) -> String {
    if template.contains("{path}") {
        let quoted = shell_quote_path(relative_path);
        template.replace("{path}", &quoted)
    } else {
        template.to_string()
    }
}
