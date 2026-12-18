//! Reading the shell integration's markers out of the terminal's output.
//!
//! The shell in the user's terminal is started with hooks ([`super::shell`])
//! that print invisible escape sequences around every command, the ones
//! other terminals use for the same purpose (FinalTerm's OSC 133, VS Code's
//! OSC 633):
//!
//! ```text
//! ESC ] 133 ; A BEL                  a prompt starts
//! ESC ] 633 ; E ; <command> BEL      the command line about to run (escaped)
//! ESC ] 133 ; C BEL                  its output starts
//! ESC ] 133 ; D ; <exit code> BEL    it finished
//! ESC ] 633 ; P ; Cwd=<path> BEL     the working directory (escaped)
//! ```
//!
//! [`MarkerScanner`] finds them in the raw byte stream (sequences may be split
//! across chunks) and [`CommandTracker`] turns them into finished commands
//! with their output. The bytes still go to the terminal emulator unchanged;
//! it ignores sequences it does not know.

use pty_session::HeadTailBuffer;
use std::time::{Duration, Instant};

/// Longest escape sequence kept while looking for its end; a longer one is
/// not ours and passes as output.
const MAX_SEQUENCE_BYTES: usize = 16 * 1024;
/// Raw output kept per command (head and tail), before cleaning.
const MAX_CAPTURED_BYTES: usize = 256 * 1024;

/// A marker the shell integration printed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ShellEvent {
    /// A prompt is about to be drawn: the shell waits for input.
    PromptStart,
    /// The command line that is about to run.
    CommandLine(String),
    /// The command started; what follows is its output.
    OutputStart,
    /// The command finished with this exit code.
    CommandFinished(Option<i32>),
    /// The shell's working directory.
    Cwd(String),
}

/// What [`MarkerScanner::scan`] found, in stream order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Scanned {
    /// Bytes for the screen (escape sequences other than ours included).
    Output(Vec<u8>),
    Event(ShellEvent),
    /// A program switched to the alternate screen (full-screen programs
    /// like editors and pagers) or back.
    AlternateScreen(bool),
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum State {
    #[default]
    Ground,
    /// After ESC.
    Escape,
    /// Inside `ESC ]`, until BEL or `ESC \`.
    Osc,
    /// Inside an OSC, right after an ESC (maybe the start of `ESC \`).
    OscEscape,
    /// Inside `ESC [`, until a final byte.
    Csi,
}

/// Finds the shell integration's markers in a terminal's output, and tracks
/// the terminal modes the core needs to know about.
#[derive(Debug, Default)]
pub struct MarkerScanner {
    state: State,
    /// The escape sequence read so far.
    sequence: Vec<u8>,
    /// The shell asked for bracketed paste (`ESC [ ? 2004 h`): text pasted
    /// between `ESC [ 200 ~` and `ESC [ 201 ~` is inserted, not run.
    bracketed_paste: bool,
    /// A full-screen program switched to the alternate screen.
    alternate_screen: bool,
}

impl MarkerScanner {
    pub fn bracketed_paste(&self) -> bool {
        self.bracketed_paste
    }

    pub fn alternate_screen(&self) -> bool {
        self.alternate_screen
    }

    /// Scan the next chunk of output.
    pub fn scan(&mut self, bytes: &[u8]) -> Vec<Scanned> {
        let mut found = Vec::new();
        let mut output = Vec::new();
        for &byte in bytes {
            match self.state {
                State::Ground => {
                    if byte == 0x1b {
                        self.state = State::Escape;
                        self.sequence.push(byte);
                    } else {
                        output.push(byte);
                    }
                }
                State::Escape => {
                    self.sequence.push(byte);
                    self.state = match byte {
                        b']' => State::Osc,
                        b'[' => State::Csi,
                        _ => {
                            output.append(&mut self.sequence);
                            State::Ground
                        }
                    };
                }
                State::Osc => {
                    if byte == 0x07 {
                        let end = self.sequence.len();
                        self.sequence.push(byte);
                        self.finish_osc(end, &mut output, &mut found);
                    } else if byte == 0x1b {
                        self.sequence.push(byte);
                        self.state = State::OscEscape;
                    } else {
                        self.sequence.push(byte);
                        self.overflow(&mut output);
                    }
                }
                State::OscEscape => {
                    self.sequence.push(byte);
                    if byte == b'\\' {
                        let end = self.sequence.len() - 2;
                        self.finish_osc(end, &mut output, &mut found);
                    } else {
                        self.state = State::Osc;
                        self.overflow(&mut output);
                    }
                }
                State::Csi => {
                    self.sequence.push(byte);
                    if (0x40..=0x7e).contains(&byte) {
                        let switched = self.finish_csi();
                        output.append(&mut self.sequence);
                        self.state = State::Ground;
                        if let Some(alternate) = switched {
                            found.push(Scanned::Output(std::mem::take(&mut output)));
                            found.push(Scanned::AlternateScreen(alternate));
                        }
                    } else {
                        self.overflow(&mut output);
                    }
                }
            }
        }
        if !output.is_empty() {
            found.push(Scanned::Output(output));
        }
        found
    }

    /// An over-long sequence is not one of ours: let it pass as output.
    fn overflow(&mut self, output: &mut Vec<u8>) {
        if self.sequence.len() > MAX_SEQUENCE_BYTES {
            output.append(&mut self.sequence);
            self.state = State::Ground;
        }
    }

    /// The OSC in `self.sequence` (terminator included) ended; its payload
    /// runs from after `ESC ]` to `payload_end`.
    fn finish_osc(&mut self, payload_end: usize, output: &mut Vec<u8>, found: &mut Vec<Scanned>) {
        self.state = State::Ground;
        let event = std::str::from_utf8(&self.sequence[2..payload_end])
            .ok()
            .and_then(parse_marker);
        match event {
            Some(event) => {
                if !output.is_empty() {
                    found.push(Scanned::Output(std::mem::take(output)));
                }
                found.push(Scanned::Event(event));
                self.sequence.clear();
            }
            None => output.append(&mut self.sequence),
        }
    }

    /// Track the modes the CSI in `self.sequence` sets; returns the
    /// alternate screen's new state when it switched.
    fn finish_csi(&mut self) -> Option<bool> {
        let text = std::str::from_utf8(&self.sequence[2..]).ok()?;
        let private = text.strip_prefix('?')?;
        let (params, set) = match private.as_bytes().last() {
            Some(b'h') => (&private[..private.len() - 1], true),
            Some(b'l') => (&private[..private.len() - 1], false),
            _ => return None,
        };
        let mut switched = None;
        for mode in params.split(';') {
            match mode {
                "2004" => self.bracketed_paste = set,
                "47" | "1047" | "1049" if self.alternate_screen != set => {
                    self.alternate_screen = set;
                    switched = Some(set);
                }
                _ => {}
            }
        }
        switched
    }
}

/// Parse an OSC payload as one of the integration's markers.
fn parse_marker(payload: &str) -> Option<ShellEvent> {
    if let Some(rest) = payload.strip_prefix("133;") {
        let mut parts = rest.splitn(2, ';');
        return match parts.next()? {
            "A" => Some(ShellEvent::PromptStart),
            "C" => Some(ShellEvent::OutputStart),
            "D" => Some(ShellEvent::CommandFinished(
                parts.next().and_then(|code| code.trim().parse().ok()),
            )),
            _ => None,
        };
    }
    let rest = payload.strip_prefix("633;")?;
    if let Some(command) = rest.strip_prefix("E;") {
        // VS Code appends `;<nonce>`; our hooks escape `;` never, so a
        // command line can contain one. Take everything.
        return Some(ShellEvent::CommandLine(unescape(command)));
    }
    if let Some(property) = rest.strip_prefix("P;") {
        let cwd = property.strip_prefix("Cwd=")?;
        return Some(ShellEvent::Cwd(unescape(cwd)));
    }
    None
}

/// Undo the hooks' escaping: `\\`, `\n`, `\r`, `\a`, `\e`, `\xHH`.
fn unescape(text: &str) -> String {
    let mut result = String::with_capacity(text.len());
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            result.push(c);
            continue;
        }
        match chars.next() {
            Some('\\') => result.push('\\'),
            Some('n') => result.push('\n'),
            Some('r') => result.push('\r'),
            Some('a') => result.push('\u{7}'),
            Some('e') => result.push('\u{1b}'),
            Some('x') => {
                let hex: String = chars.by_ref().take(2).collect();
                match u8::from_str_radix(&hex, 16) {
                    Ok(byte) => result.push(byte as char),
                    Err(_) => {
                        result.push_str("\\x");
                        result.push_str(&hex);
                    }
                }
            }
            Some(other) => {
                result.push('\\');
                result.push(other);
            }
            None => result.push('\\'),
        }
    }
    result
}

/// A command the user's shell ran, with what it printed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FinishedCommand {
    pub command: String,
    pub exit_code: Option<i32>,
    /// The output as text: escape sequences removed, overwritten lines
    /// (progress bars) resolved.
    pub output: String,
    /// Bytes dropped from the middle of a very long output.
    pub omitted_bytes: usize,
    /// It ran a full-screen program (an editor, a pager); its output is
    /// screen drawing, not text.
    pub full_screen: bool,
    pub cwd: Option<String>,
    pub duration: Duration,
}

/// Where the shell is.
#[derive(Default)]
enum Phase {
    /// Nothing seen yet (no integration, or still starting).
    #[default]
    Unknown,
    /// At a prompt, waiting for input.
    Prompt,
    /// A command line was accepted and is about to start.
    Accepted { command: String },
    /// A command runs.
    Running(Box<RunningCommand>),
}

struct RunningCommand {
    command: String,
    started: Instant,
    output: HeadTailBuffer,
    full_screen: bool,
}

/// Follows the shell through its markers and collects each command's output.
#[derive(Default)]
pub struct CommandTracker {
    phase: Phase,
    cwd: Option<String>,
    /// The integration announced itself at least once.
    integrated: bool,
}

impl CommandTracker {
    /// The shell integration is known to work in this terminal.
    pub fn is_integrated(&self) -> bool {
        self.integrated
    }

    /// The shell waits at its prompt (no command runs).
    pub fn at_prompt(&self) -> bool {
        matches!(self.phase, Phase::Prompt)
    }

    /// The command running right now, if any.
    pub fn running_command(&self) -> Option<&str> {
        match &self.phase {
            Phase::Accepted { command } => Some(command),
            Phase::Running(running) => Some(&running.command),
            _ => None,
        }
    }

    pub fn cwd(&self) -> Option<&str> {
        self.cwd.as_deref()
    }

    /// Feed what the [`MarkerScanner`] found; returns the command that
    /// finished, if one did.
    pub fn feed(&mut self, item: Scanned) -> Option<FinishedCommand> {
        match item {
            Scanned::Output(bytes) => {
                if let Phase::Running(running) = &mut self.phase {
                    running.output.append(&bytes);
                }
                None
            }
            Scanned::AlternateScreen(true) => {
                if let Phase::Running(running) = &mut self.phase {
                    running.full_screen = true;
                }
                None
            }
            Scanned::AlternateScreen(false) => None,
            Scanned::Event(event) => self.on_event(event),
        }
    }

    fn on_event(&mut self, event: ShellEvent) -> Option<FinishedCommand> {
        self.integrated = true;
        match event {
            ShellEvent::PromptStart => {
                // A prompt without a finish marker (the hooks were replaced,
                // the shell was interrupted oddly): the command is lost.
                self.phase = Phase::Prompt;
                None
            }
            ShellEvent::CommandLine(command) => {
                self.phase = Phase::Accepted { command };
                None
            }
            ShellEvent::OutputStart => {
                let command = match std::mem::take(&mut self.phase) {
                    Phase::Accepted { command } => command,
                    _ => String::new(),
                };
                self.phase = Phase::Running(Box::new(RunningCommand {
                    command,
                    started: Instant::now(),
                    output: HeadTailBuffer::new(MAX_CAPTURED_BYTES),
                    full_screen: false,
                }));
                None
            }
            ShellEvent::CommandFinished(exit_code) => {
                let Phase::Running(running) = std::mem::take(&mut self.phase) else {
                    return None;
                };
                let RunningCommand {
                    command,
                    started,
                    mut output,
                    full_screen,
                } = *running;
                let captured = output.take_bytes();
                let output = if full_screen {
                    String::new()
                } else {
                    clean_output(&captured.bytes)
                };
                Some(FinishedCommand {
                    command: command.trim().to_string(),
                    exit_code,
                    output,
                    omitted_bytes: captured.omitted_bytes,
                    full_screen,
                    cwd: self.cwd.clone(),
                    duration: started.elapsed(),
                })
            }
            ShellEvent::Cwd(cwd) => {
                self.cwd = Some(cwd);
                None
            }
        }
    }
}

/// Terminal output as text: escape sequences removed, CRLF made LF, a line
/// overwritten after a lone CR (progress bars, spinners) reduced to what it
/// showed last, backspaces applied, trailing blanks dropped.
pub fn clean_output(raw: &[u8]) -> String {
    let stripped = strip_escape_sequences(raw);
    let text = String::from_utf8_lossy(&stripped);
    let mut lines: Vec<String> = Vec::new();
    for line in text.split('\n') {
        let line = line.strip_suffix('\r').unwrap_or(line);
        // What remains visible after the last carriage return that was
        // followed by something.
        let visible = line
            .rsplit('\r')
            .find(|part| !part.is_empty())
            .unwrap_or_default();
        let mut cleaned = String::with_capacity(visible.len());
        for c in visible.chars() {
            match c {
                '\u{8}' => {
                    cleaned.pop();
                }
                c if c.is_control() && c != '\t' => {}
                c => cleaned.push(c),
            }
        }
        lines.push(cleaned.trim_end().to_string());
    }
    while lines.last().is_some_and(|line| line.is_empty()) {
        lines.pop();
    }
    while lines.first().is_some_and(|line| line.is_empty()) {
        lines.remove(0);
    }
    lines.join("\n")
}

/// `bytes` without escape sequences (CSI, OSC, DCS and the like, and
/// two-byte escapes); control characters stay.
fn strip_escape_sequences(bytes: &[u8]) -> Vec<u8> {
    let mut result = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] != 0x1b {
            result.push(bytes[i]);
            i += 1;
            continue;
        }
        i += 1;
        match bytes.get(i) {
            Some(b'[') => {
                i += 1;
                while i < bytes.len() && !(0x40..=0x7e).contains(&bytes[i]) {
                    i += 1;
                }
                i += 1;
            }
            // OSC, DCS, SOS, PM, APC: until BEL or ST.
            Some(b']' | b'P' | b'X' | b'^' | b'_') => {
                i += 1;
                while i < bytes.len() {
                    if bytes[i] == 0x07 {
                        i += 1;
                        break;
                    }
                    if bytes[i] == 0x1b && bytes.get(i + 1) == Some(&b'\\') {
                        i += 2;
                        break;
                    }
                    i += 1;
                }
            }
            // Character set selection takes one more byte.
            Some(b'(' | b')' | b'*' | b'+' | b'#') => i += 2,
            Some(_) => i += 1,
            None => {}
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    fn events(found: &[Scanned]) -> Vec<ShellEvent> {
        found
            .iter()
            .filter_map(|item| match item {
                Scanned::Event(event) => Some(event.clone()),
                _ => None,
            })
            .collect()
    }

    fn output(found: &[Scanned]) -> Vec<u8> {
        found
            .iter()
            .filter_map(|item| match item {
                Scanned::Output(bytes) => Some(bytes.clone()),
                _ => None,
            })
            .flatten()
            .collect()
    }

    #[test]
    fn finds_markers_and_keeps_other_sequences_as_output() {
        let mut scanner = MarkerScanner::default();
        let found = scanner.scan(
            b"\x1b]133;A\x07$ \x1b[1mbold\x1b[0m\x1b]0;title\x07\x1b]633;E;ls -la\x07\x1b]133;C\x07",
        );
        assert_eq!(
            events(&found),
            vec![
                ShellEvent::PromptStart,
                ShellEvent::CommandLine("ls -la".into()),
                ShellEvent::OutputStart,
            ]
        );
        assert_eq!(
            output(&found),
            b"$ \x1b[1mbold\x1b[0m\x1b]0;title\x07".to_vec()
        );
    }

    #[test]
    fn markers_split_across_chunks_are_found() {
        let stream = b"out\x1b]133;D;127\x1b\\\x1b]633;P;Cwd=/tmp/a\\x3bb\x07";
        for split in 0..stream.len() {
            let mut scanner = MarkerScanner::default();
            let mut found = scanner.scan(&stream[..split]);
            found.extend(scanner.scan(&stream[split..]));
            assert_eq!(
                events(&found),
                vec![
                    ShellEvent::CommandFinished(Some(127)),
                    ShellEvent::Cwd("/tmp/a;b".into()),
                ],
                "split at {split}"
            );
            assert_eq!(output(&found), b"out".to_vec(), "split at {split}");
        }
    }

    #[test]
    fn command_lines_are_unescaped() {
        let mut scanner = MarkerScanner::default();
        let found = scanner.scan(b"\x1b]633;E;echo a\\\\b\\nsecond; x\x07");
        assert_eq!(
            events(&found),
            vec![ShellEvent::CommandLine("echo a\\b\nsecond; x".into())]
        );
    }

    #[test]
    fn tracks_bracketed_paste_and_alternate_screen() {
        let mut scanner = MarkerScanner::default();
        scanner.scan(b"\x1b[?2004h");
        assert!(scanner.bracketed_paste());
        scanner.scan(b"\x1b[?10");
        scanner.scan(b"49h");
        assert!(scanner.alternate_screen());
        scanner.scan(b"\x1b[?1049l\x1b[?2004l");
        assert!(!scanner.alternate_screen());
        assert!(!scanner.bracketed_paste());
    }

    fn run(
        tracker: &mut CommandTracker,
        scanner: &mut MarkerScanner,
        bytes: &[u8],
    ) -> Vec<FinishedCommand> {
        let mut finished = Vec::new();
        for item in scanner.scan(bytes) {
            if let Some(command) = tracker.feed(item) {
                finished.push(command);
            }
        }
        finished
    }

    #[test]
    fn a_command_is_reported_with_its_output() {
        let mut tracker = CommandTracker::default();
        let mut scanner = MarkerScanner::default();
        assert!(
            run(
                &mut tracker,
                &mut scanner,
                b"\x1b]633;P;Cwd=/work\x07\x1b]133;A\x07% "
            )
            .is_empty()
        );
        assert!(tracker.at_prompt());
        run(
            &mut tracker,
            &mut scanner,
            b"cargo build\r\n\x1b]633;E;cargo build\x07\x1b]133;C\x07",
        );
        assert_eq!(tracker.running_command(), Some("cargo build"));
        run(
            &mut tracker,
            &mut scanner,
            b"\x1b[32m   Compiling\x1b[0m x\r\n",
        );
        let finished = run(
            &mut tracker,
            &mut scanner,
            b"error: oops\r\n\x1b]133;D;101\x07\x1b]133;A\x07% ",
        );
        assert_eq!(finished.len(), 1);
        let command = &finished[0];
        assert_eq!(command.command, "cargo build");
        assert_eq!(command.exit_code, Some(101));
        assert_eq!(command.output, "   Compiling x\nerror: oops");
        assert_eq!(command.cwd.as_deref(), Some("/work"));
        assert!(!command.full_screen);
        assert!(tracker.at_prompt());
    }

    #[test]
    fn full_screen_programs_report_no_output() {
        let mut tracker = CommandTracker::default();
        let mut scanner = MarkerScanner::default();
        let finished = run(
            &mut tracker,
            &mut scanner,
            b"\x1b]633;E;vim x\x07\x1b]133;C\x07\x1b[?1049hscreen\x1b[?1049l\x1b]133;D;0\x07",
        );
        assert_eq!(finished.len(), 1);
        assert!(finished[0].full_screen);
        assert_eq!(finished[0].output, "");
    }

    #[test]
    fn empty_prompts_report_nothing() {
        let mut tracker = CommandTracker::default();
        let mut scanner = MarkerScanner::default();
        let finished = run(
            &mut tracker,
            &mut scanner,
            b"\x1b]133;A\x07% \r\n\x1b]133;A\x07% ",
        );
        assert!(finished.is_empty());
        assert!(tracker.is_integrated());
    }

    #[test]
    fn cleaning_resolves_progress_bars_and_backspaces() {
        assert_eq!(
            clean_output(b"\r\n 10%\r 50%\r100%\r\ndone\x08\x08NE  \r\n\r\n"),
            "100%\ndoNE"
        );
    }
}
