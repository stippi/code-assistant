//! The user's own terminal next to a session.
//!
//! A frontend can open a shell for a session (in its project directory) that
//! the *user* types into; the agent cannot. What the user does there is not
//! hidden from the agent, though:
//!
//! - Commands the user runs on their own are collected and reach the agent
//!   with the next message of the session, as an injected `<user-terminal>`
//!   block (hidden in the transcript) — they never start a turn.
//! - The agent can propose a command with the `suggest_command` tool. The
//!   frontend offers to put it into the terminal's prompt
//!   ([`UserTerminal::insert_suggestion`]); the user presses Enter (or edits
//!   it first). When it finishes, its output and exit code reach the agent as
//!   a `[terminal]` notification, which starts a turn like a monitor event.
//!
//! The shell is started with integration hooks ([`shell`]) that mark every
//! prompt, command line, output start and exit code in the output stream;
//! [`integration`] reads them. The raw bytes go to the frontend's terminal
//! emulator unchanged, and the emulator's replies (to cursor and color
//! queries) and the user's keys come back through [`UserTerminalHandle`].
//!
//! The process lives as long as the app or until the session is deleted or
//! the terminal closed; it is not persisted. See `docs/user-terminal.md`.

pub mod integration;
pub mod shell;

use anyhow::{Result, anyhow};
use integration::{CommandTracker, FinishedCommand, MarkerScanner};
use pty_session::{PtySession, PtySpawnConfig, TerminalOutputSink};
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, Weak};
use tokio::sync::mpsc;

/// Header of the notification carrying a suggested command's result.
pub const TERMINAL_FRAME: &str = "[terminal] ";
/// Raw output kept to draw the screen again for a frontend that connects.
const REPLAY_BYTES: usize = 512 * 1024;
/// Commands the user ran on their own that are kept for the agent; older
/// ones are only counted.
const MAX_UNSEEN_COMMANDS: usize = 10;
/// Output of a command the user ran on their own, as the agent reads it.
const ACTIVITY_OUTPUT_LINES: usize = 60;
const ACTIVITY_OUTPUT_CHARS: usize = 6_000;
/// Output of a suggested command, as the agent reads it.
const SUGGESTION_OUTPUT_LINES: usize = 200;
const SUGGESTION_OUTPUT_CHARS: usize = 16_000;
/// Command lines in a notification header are cut to this many characters.
const MAX_TITLE_CHARS: usize = 120;

/// The terminal's settings, persisted at `<config_dir>/terminal.json`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct UserTerminalConfig {
    /// The shell to start (a path, or a name looked up on the login `PATH`);
    /// the user's login shell (`$SHELL`) when empty.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub shell: Option<String>,
}

impl UserTerminalConfig {
    pub fn path() -> PathBuf {
        crate::config_dir::config_dir().join("terminal.json")
    }

    /// Load the settings; a missing or malformed file yields the defaults.
    pub fn load() -> Self {
        let path = Self::path();
        let Ok(content) = std::fs::read_to_string(&path) else {
            return Self::default();
        };
        serde_json::from_str(&content).unwrap_or_else(|e| {
            tracing::warn!("Failed to parse {}: {e}; using defaults", path.display());
            Self::default()
        })
    }

    pub fn save(&self) -> Result<()> {
        crate::utils::file_utils::atomic_write_json(&Self::path(), self)
    }

    /// The shell to start: the configured one, else the login shell.
    pub fn shell_program(&self) -> String {
        self.shell
            .as_deref()
            .map(str::trim)
            .filter(|shell| !shell.is_empty())
            .map(str::to_string)
            .unwrap_or_else(shell::user_shell)
    }
}

/// What a frontend showing the terminal receives.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UserTerminalUpdate {
    /// Raw output for the screen.
    Output(Vec<u8>),
    /// The shell exited (with its exit code, if known).
    Exited(Option<i32>),
}

/// A frontend's connection to a session's terminal.
pub struct UserTerminalConnection {
    pub handle: UserTerminalHandle,
    /// The recent output, to draw the screen as it is now.
    pub replay: Vec<u8>,
    /// Output from now on. Ends when another frontend connects or the
    /// terminal is closed.
    pub updates: mpsc::UnboundedReceiver<UserTerminalUpdate>,
}

/// Where the user's keys go. Holds the terminal weakly: once the terminal is
/// closed or its session deleted, writing does nothing.
#[derive(Clone)]
pub struct UserTerminalHandle(Weak<UserTerminal>);

impl UserTerminalHandle {
    /// Send `bytes` (keys, pasted text, the emulator's replies) to the shell.
    pub fn write(&self, bytes: &[u8]) {
        if let Some(terminal) = self.0.upgrade() {
            let _ = terminal.process.write(bytes);
        }
    }

    /// The terminal's grid changed size.
    pub fn resize(&self, cols: u16, rows: u16) {
        if let Some(terminal) = self.0.upgrade()
            && let Err(e) = terminal.process.resize(cols, rows)
        {
            tracing::debug!("Failed to resize the user terminal: {e:#}");
        }
    }

    /// Whether the terminal still exists (not closed, session not deleted).
    pub fn is_open(&self) -> bool {
        self.0.strong_count() > 0
    }
}

/// A command the agent suggested that was put into the prompt.
#[derive(Debug, Clone)]
struct Suggestion {
    tool_id: String,
    command: String,
}

/// A suggested command finished; delivered to the agent.
#[derive(Debug, Clone)]
pub struct SuggestionResult {
    pub tool_id: String,
    pub suggested: String,
    pub finished: FinishedCommand,
}

struct State {
    scanner: MarkerScanner,
    tracker: CommandTracker,
    replay: VecDeque<u8>,
    frontend: Option<mpsc::UnboundedSender<UserTerminalUpdate>>,
    /// Commands the user ran on their own, not yet shown to the agent.
    unseen: Vec<FinishedCommand>,
    /// Unseen commands dropped for [`MAX_UNSEEN_COMMANDS`].
    dropped: usize,
    suggestion: Option<Suggestion>,
    /// Commands the user runs on their own reach the agent.
    sharing: bool,
    exited: Option<Option<i32>>,
}

/// One session's terminal.
pub struct UserTerminal {
    process: PtySession,
    state: Arc<Mutex<State>>,
    shell: String,
    integrated_shell: bool,
}

/// Where finished suggestions go (the session service in production).
pub type SuggestionSender = mpsc::UnboundedSender<SuggestionResult>;

struct Sink {
    state: Arc<Mutex<State>>,
    suggestions: SuggestionSender,
}

impl TerminalOutputSink for Sink {
    fn emit(&self, bytes: &[u8]) {
        let mut state = self.state.lock().unwrap();
        state.replay.extend(bytes);
        let excess = state.replay.len().saturating_sub(REPLAY_BYTES);
        if excess > 0 {
            state.replay.drain(..excess);
        }
        if let Some(frontend) = &state.frontend
            && frontend
                .send(UserTerminalUpdate::Output(bytes.to_vec()))
                .is_err()
        {
            state.frontend = None;
        }
        let state = &mut *state;
        for item in state.scanner.scan(bytes) {
            let Some(finished) = state.tracker.feed(item) else {
                continue;
            };
            if let Some(suggestion) = state.suggestion.take() {
                let _ = self.suggestions.send(SuggestionResult {
                    tool_id: suggestion.tool_id,
                    suggested: suggestion.command,
                    finished,
                });
            } else if state.sharing {
                state.unseen.push(finished);
                if state.unseen.len() > MAX_UNSEEN_COMMANDS {
                    state.unseen.remove(0);
                    state.dropped += 1;
                }
            }
        }
    }

    fn on_exit(&self, exit_code: Option<i32>) {
        let mut state = self.state.lock().unwrap();
        state.exited = Some(exit_code);
        state.suggestion = None;
        if let Some(frontend) = &state.frontend {
            let _ = frontend.send(UserTerminalUpdate::Exited(exit_code));
        }
    }
}

/// How to start a terminal.
pub struct UserTerminalOptions {
    /// The directory the shell starts in.
    pub working_dir: Option<PathBuf>,
    /// The shell; the configured one ([`UserTerminalConfig`]) when not set.
    pub shell: Option<String>,
    /// The grid's size (`cols`, `rows`).
    pub size: Option<(u16, u16)>,
    /// Extra environment variables.
    pub env: Vec<(String, String)>,
}

impl UserTerminal {
    /// Start the user's shell. Finished suggested commands are sent to
    /// `suggestions`.
    pub fn spawn(options: UserTerminalOptions, suggestions: SuggestionSender) -> Result<Arc<Self>> {
        let program = options
            .shell
            .unwrap_or_else(|| UserTerminalConfig::load().shell_program());
        let launch = shell::launch(&program)?;
        let state = Arc::new(Mutex::new(State {
            scanner: MarkerScanner::default(),
            tracker: CommandTracker::default(),
            replay: VecDeque::new(),
            frontend: None,
            unseen: Vec::new(),
            dropped: 0,
            suggestion: None,
            sharing: true,
            exited: None,
        }));
        let mut config = PtySpawnConfig::from_argv(launch.argv);
        config.env = launch.env;
        config.env.extend(options.env);
        config.working_dir = options
            .working_dir
            .filter(|dir| dir.is_dir())
            .or_else(shell::fallback_dir);
        config.size = options.size;
        // The frontend's emulator answers the shell's queries.
        config.answer_cursor_queries = false;
        // Nobody collects output windows; the sink gets every byte.
        config.max_buffer_bytes = 4096;
        config.keep_alive = launch
            .scripts
            .map(|dir| Box::new(dir) as Box<dyn std::any::Any + Send>);
        config.output_sink = Some(Arc::new(Sink {
            state: state.clone(),
            suggestions,
        }));
        let process = PtySession::spawn(config)?;
        Ok(Arc::new(Self {
            process,
            state,
            shell: launch.program,
            integrated_shell: launch.kind != shell::ShellKind::Other,
        }))
    }

    /// Connect a frontend: it gets the recent output and everything from
    /// now on. A frontend connected before is disconnected.
    pub fn connect(self: &Arc<Self>) -> UserTerminalConnection {
        let (tx, rx) = mpsc::unbounded_channel();
        let mut state = self.state.lock().unwrap();
        if let Some(code) = state.exited {
            let _ = tx.send(UserTerminalUpdate::Exited(code));
        }
        state.frontend = Some(tx);
        UserTerminalConnection {
            handle: UserTerminalHandle(Arc::downgrade(self)),
            replay: state.replay.iter().copied().collect(),
            updates: rx,
        }
    }

    pub fn has_exited(&self) -> bool {
        self.state.lock().unwrap().exited.is_some()
    }

    /// The shell program.
    pub fn shell(&self) -> &str {
        &self.shell
    }

    /// Whether commands are reported: the shell has hooks, and (once it
    /// printed a prompt) they work.
    pub fn reports_commands(&self) -> bool {
        self.integrated_shell
    }

    pub fn sharing(&self) -> bool {
        self.state.lock().unwrap().sharing
    }

    /// Whether commands the user runs on their own reach the agent. Turning
    /// it off forgets what was not delivered yet.
    pub fn set_sharing(&self, sharing: bool) {
        let mut state = self.state.lock().unwrap();
        state.sharing = sharing;
        if !sharing {
            state.unseen.clear();
            state.dropped = 0;
        }
    }

    /// Wait (up to `timeout`) until a shell with hooks printed its first
    /// prompt, so a command put into it lands at the prompt with bracketed
    /// paste on. Returns at once for a shell without hooks.
    pub async fn wait_for_prompt(&self, timeout: std::time::Duration) {
        if !self.integrated_shell {
            return;
        }
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            {
                let state = self.state.lock().unwrap();
                if state.tracker.is_integrated() || state.exited.is_some() {
                    return;
                }
            }
            if tokio::time::Instant::now() >= deadline {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    }

    /// Put a suggested command into the prompt, without running it: the
    /// user presses Enter. When the next command finishes, it is reported as
    /// this suggestion's result (also when the user edited it first).
    pub fn insert_suggestion(&self, tool_id: &str, command: &str) -> Result<()> {
        let mut state = self.state.lock().unwrap();
        if state.exited.is_some() {
            return Err(anyhow!("The terminal's shell has exited"));
        }
        if let Some(running) = state.tracker.running_command() {
            return Err(anyhow!(
                "`{}` is still running in the terminal",
                title(running)
            ));
        }
        let command = command.trim_end_matches(['\n', '\r']).trim_start();
        if command.is_empty() {
            return Err(anyhow!("The suggested command is empty"));
        }
        let mut bytes = Vec::new();
        if state.tracker.at_prompt() {
            // Clear what is typed already (end of line, kill to its start).
            bytes.extend_from_slice(b"\x05\x15");
        }
        if state.scanner.bracketed_paste() {
            bytes.extend_from_slice(b"\x1b[200~");
            bytes.extend_from_slice(command.as_bytes());
            bytes.extend_from_slice(b"\x1b[201~");
        } else if command.contains('\n') {
            // Without bracketed paste, each line would run at once.
            return Err(anyhow!(
                "This shell cannot take a multi-line command without running it; copy it instead"
            ));
        } else {
            bytes.extend_from_slice(command.as_bytes());
        }
        self.process.write(&bytes)?;
        state.suggestion = Some(Suggestion {
            tool_id: tool_id.to_string(),
            command: command.to_string(),
        });
        Ok(())
    }

    /// Whether commands the user ran on their own wait for the agent.
    pub fn has_unseen_commands(&self) -> bool {
        !self.state.lock().unwrap().unseen.is_empty()
    }

    /// The commands the user ran on their own since the last call, as the
    /// block to add to the next message; `None` when there were none.
    pub fn take_activity(&self) -> Option<String> {
        let mut state = self.state.lock().unwrap();
        if state.unseen.is_empty() {
            return None;
        }
        let commands = std::mem::take(&mut state.unseen);
        let dropped = std::mem::take(&mut state.dropped);
        Some(activity_injection(&commands, dropped))
    }

    /// Stop the shell.
    pub fn terminate(&self) {
        self.process.terminate();
    }
}

/// The block telling the agent what the user ran in their terminal.
pub fn activity_injection(commands: &[FinishedCommand], dropped: usize) -> String {
    let mut body = String::from(
        "The user ran these commands in their own terminal (the Terminal panel next to this \
         conversation) since your last turn. This is context, not a request:",
    );
    if dropped > 0 {
        body.push_str(&format!("\n\n({dropped} earlier commands omitted)"));
    }
    for command in commands {
        body.push_str("\n\n");
        body.push_str(&describe_command(
            command,
            ACTIVITY_OUTPUT_LINES,
            ACTIVITY_OUTPUT_CHARS,
        ));
    }
    crate::injection::wrap("user-terminal", &body)
}

/// The notification delivering a suggested command's result.
pub fn suggestion_result_message(result: &SuggestionResult) -> String {
    let finished = &result.finished;
    let mut message = format!("{TERMINAL_FRAME}{}\n", title(&finished.command));
    if finished.command == result.suggested.trim() {
        message.push_str("The user ran the command you suggested in their terminal.");
    } else {
        message.push_str(&format!(
            "The user ran an edited version of the command you suggested (`{}`) in their \
             terminal.",
            title(&result.suggested)
        ));
    }
    message.push_str("\n\n");
    message.push_str(&describe_command(
        finished,
        SUGGESTION_OUTPUT_LINES,
        SUGGESTION_OUTPUT_CHARS,
    ));
    message
}

/// A command with its status line and output, for the agent.
fn describe_command(command: &FinishedCommand, max_lines: usize, max_chars: usize) -> String {
    let mut text = String::new();
    for (i, line) in command.command.lines().enumerate() {
        text.push_str(if i == 0 { "$ " } else { "> " });
        text.push_str(line);
        text.push('\n');
    }
    let status = match command.exit_code {
        Some(code) => format!("exit code {code}"),
        None => "no exit code".to_string(),
    };
    text.push_str(&format!("({status}, {}", format_duration(command.duration)));
    if let Some(cwd) = &command.cwd {
        text.push_str(&format!(", in {cwd}"));
    }
    text.push(')');
    if command.full_screen {
        text.push_str("\n(a full-screen program; its output is not captured)");
    } else if command.output.is_empty() {
        text.push_str("\n(no output)");
    } else {
        text.push('\n');
        text.push_str(&limit_output(&command.output, max_lines, max_chars));
        if command.omitted_bytes > 0 {
            text.push_str(&format!(
                "\n({} bytes of output were omitted in the middle)",
                command.omitted_bytes
            ));
        }
    }
    text
}

fn format_duration(duration: std::time::Duration) -> String {
    let seconds = duration.as_secs_f64();
    if seconds < 10.0 {
        format!("{seconds:.1}s")
    } else {
        format!("{}s", seconds.round() as u64)
    }
}

/// `output` cut to `max_lines` and `max_chars`, keeping its start and (most
/// of) its end, where errors and summaries usually are.
fn limit_output(output: &str, max_lines: usize, max_chars: usize) -> String {
    let lines: Vec<&str> = output.lines().collect();
    let mut text = if lines.len() > max_lines {
        let head = max_lines / 4;
        let tail = max_lines - head;
        format!(
            "{}\n… ({} lines omitted)\n{}",
            lines[..head].join("\n"),
            lines.len() - head - tail,
            lines[lines.len() - tail..].join("\n")
        )
    } else {
        output.to_string()
    };
    if text.chars().count() > max_chars {
        let head_chars = max_chars / 4;
        let tail_chars = max_chars - head_chars;
        let total = text.chars().count();
        let head: String = text.chars().take(head_chars).collect();
        let tail: String = text.chars().skip(total - tail_chars).collect();
        text = format!(
            "{head}\n… ({} characters omitted)\n{tail}",
            total - head_chars - tail_chars
        );
    }
    text
}

/// The first line of a command line, cut for a header.
fn title(command: &str) -> String {
    let first = command.trim().lines().next().unwrap_or_default();
    let mut title: String = first.chars().take(MAX_TITLE_CHARS).collect();
    if title.len() < first.len() || command.trim().lines().nth(1).is_some() {
        title.push('…');
    }
    title
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn finished(command: &str, exit_code: i32, output: &str) -> FinishedCommand {
        FinishedCommand {
            command: command.to_string(),
            exit_code: Some(exit_code),
            output: output.to_string(),
            omitted_bytes: 0,
            full_screen: false,
            cwd: Some("/work".to_string()),
            duration: Duration::from_millis(1500),
        }
    }

    #[test]
    fn suggestion_results_say_whether_the_user_edited_the_command() {
        let message = suggestion_result_message(&SuggestionResult {
            tool_id: "t1".into(),
            suggested: "cargo test".into(),
            finished: finished("cargo test", 0, "ok"),
        });
        assert_eq!(
            message,
            "[terminal] cargo test\nThe user ran the command you suggested in their \
             terminal.\n\n$ cargo test\n(exit code 0, 1.5s, in /work)\nok"
        );
        let edited = suggestion_result_message(&SuggestionResult {
            tool_id: "t1".into(),
            suggested: "cargo test".into(),
            finished: finished("cargo test -p x", 101, ""),
        });
        assert!(edited.contains("an edited version of the command you suggested (`cargo test`)"));
        assert!(edited.ends_with("(exit code 101, 1.5s, in /work)\n(no output)"));
    }

    #[test]
    fn an_empty_shell_setting_means_the_login_shell() {
        let config = UserTerminalConfig {
            shell: Some("  ".into()),
        };
        assert_eq!(config.shell_program(), shell::user_shell());
        let config = UserTerminalConfig {
            shell: Some("/opt/homebrew/bin/fish".into()),
        };
        assert_eq!(config.shell_program(), "/opt/homebrew/bin/fish");
        assert_eq!(
            serde_json::to_string(&UserTerminalConfig::default()).unwrap(),
            "{}"
        );
    }

    #[test]
    fn activity_is_an_injected_block() {
        let block = activity_injection(&[finished("ls", 0, "a\nb")], 2);
        assert!(crate::injection::is_injection(&block));
        assert!(block.contains("(2 earlier commands omitted)"));
        assert!(block.contains("$ ls\n(exit code 0, 1.5s, in /work)\na\nb"));
    }

    #[test]
    fn long_output_keeps_its_start_and_end() {
        let output = (1..=100)
            .map(|i| i.to_string())
            .collect::<Vec<_>>()
            .join("\n");
        let limited = limit_output(&output, 8, 10_000);
        assert_eq!(
            limited,
            "1\n2\n… (92 lines omitted)\n95\n96\n97\n98\n99\n100"
        );
        let limited = limit_output(&"x".repeat(100), 10, 20);
        assert!(limited.starts_with("xxxxx\n… (80 characters omitted)\n"));
    }

    /// The whole path with a real shell: a suggestion is put into the
    /// prompt, the user presses Enter, the result arrives.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_suggested_command_reports_its_result() {
        if !std::path::Path::new("/bin/bash").exists() {
            return;
        }
        let home = tempfile::tempdir().unwrap();
        let (tx, mut rx) = mpsc::unbounded_channel();
        let terminal = UserTerminal::spawn(
            UserTerminalOptions {
                working_dir: Some(home.path().to_path_buf()),
                shell: Some("/bin/bash".into()),
                size: Some((80, 24)),
                // An empty home: no user configuration interferes.
                env: vec![("HOME".into(), home.path().to_string_lossy().into_owned())],
            },
            tx,
        )
        .unwrap();
        let connection = terminal.connect();
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while !terminal.state.lock().unwrap().tracker.at_prompt() {
            assert!(std::time::Instant::now() < deadline, "no prompt");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        terminal
            .insert_suggestion("tool-1", "echo suggested")
            .unwrap();
        connection.handle.write(b"\r");
        let result = tokio::time::timeout(Duration::from_secs(10), rx.recv())
            .await
            .expect("no result")
            .unwrap();
        assert_eq!(result.tool_id, "tool-1");
        assert_eq!(result.finished.command, "echo suggested");
        assert_eq!(result.finished.output, "suggested");
        assert_eq!(result.finished.exit_code, Some(0));

        // A command of the user's own is kept for the next message.
        connection.handle.write(b"echo mine\r");
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        let activity = loop {
            if let Some(activity) = terminal.take_activity() {
                break activity;
            }
            assert!(std::time::Instant::now() < deadline, "no activity");
            tokio::time::sleep(Duration::from_millis(50)).await;
        };
        assert!(activity.contains("$ echo mine\n(exit code 0"), "{activity}");
        terminal.terminate();
    }
}
