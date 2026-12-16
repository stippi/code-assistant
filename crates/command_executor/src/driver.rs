//! Runs a local command to its end: the one loop behind every local
//! executor.
//!
//! The command is spawned as a [`PtySession`], on a PTY (colored output,
//! for terminal cards) or on plain pipes. The driver then waits for
//! whichever comes first:
//! - the process exits: the result carries its exit code and output;
//! - the timeout elapses, or the callback asks to stop
//!   ([`StreamingCallback::should_continue`], woken by
//!   [`StreamingCallback::stop_signal`]): the process is ended and the result
//!   carries the output so far and the [`Interruption`].
//!
//! Meanwhile output is decoded (a character split between two reads stays
//! whole, invalid bytes are replaced) and streamed to the callback: raw
//! bytes for a terminal emulator (PTY only) and plain text.
//!
//! The ACP terminal executor cannot use this loop (its process lives in the
//! client, see `ui_acp`), but shares [`wait_for_interruption`].

use crate::{CommandOutput, Interruption, PtySpawnSpec, StreamingCallback};
use anyhow::{Result, anyhow};
use pty_session::{OutputRead, PtySession, PtySpawnConfig, sanitize_terminal_output};
use std::path::PathBuf;
use std::time::Duration;
use tokio::time::Instant;

/// How long a command may run before it is ended.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(300);

/// How often `should_continue` is polled, and how long plain text may wait
/// before it is streamed.
const POLL_INTERVAL: Duration = Duration::from_millis(200);

/// Plain text waiting to be streamed is sent at this size at the latest.
const STREAM_CHUNK_BYTES: usize = 64 * 1024;

/// After the interrupt at a timeout or stop, how long the process may take
/// to exit (and print its last words) before its process group is killed.
/// With [`KILL_DRAIN`] and the [`POLL_INTERVAL`] it may take to notice a
/// stop without a signal, this stays well below the 3 seconds after which
/// the agent loop abandons a stopped tool.
const INTERRUPT_GRACE: Duration = Duration::from_secs(1);

/// After the kill, how long to wait for the exit and the last output.
const KILL_DRAIN: Duration = Duration::from_millis(500);

/// Output a command may keep in memory for its result: a bound against a
/// command that prints without end, far above what the agent loop moves to
/// a file (`large_tool_output`, 32 KiB by default), which needs the whole
/// result.
pub const MAX_OUTPUT_BYTES: usize = 16 * 1024 * 1024;

/// Synthetic terminal id reported via `on_terminal_attached`. Frontends key
/// terminal cards by tool_id (carried by the callback itself), so the id
/// only signals "a backend terminal now exists for this tool".
const BACKEND_TERMINAL_ID: &str = "backend-pty";

pub(crate) struct RunOptions {
    /// Run on a PTY: colored raw output for terminal cards, escape
    /// sequences stripped from the text. Otherwise plain pipes.
    pub tty: bool,
    pub timeout: Duration,
    /// Output kept for the result: its start and its end, each half of
    /// this; what lies between is replaced by a note saying how much.
    pub max_output_bytes: usize,
}

impl RunOptions {
    pub fn pty() -> Self {
        Self {
            tty: true,
            timeout: DEFAULT_TIMEOUT,
            max_output_bytes: MAX_OUTPUT_BYTES,
        }
    }

    pub fn pipes() -> Self {
        Self {
            tty: false,
            ..Self::pty()
        }
    }
}

/// Resolves when the command should be ended: at `timeout`, or once the
/// callback asks to stop. `should_continue` is checked at once when
/// `stop_signal` resolves, and polled in between for stop requests that
/// come without a signal (a terminal card's stop button).
pub async fn wait_for_interruption(
    callback: Option<&dyn StreamingCallback>,
    timeout: Duration,
) -> Interruption {
    let deadline = Instant::now() + timeout;
    let mut stop_signal = callback.map(|callback| callback.stop_signal());
    loop {
        if callback.is_some_and(|callback| !callback.should_continue()) {
            return Interruption::Stop;
        }
        let signalled = async {
            match stop_signal.as_mut() {
                Some(signal) => signal.await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            _ = tokio::time::sleep_until(deadline) => return Interruption::Timeout(timeout),
            _ = signalled => {
                // Checked at the top. A signal that resolved without a stop
                // would resolve again at once; polling remains.
                if callback.is_some_and(|callback| callback.should_continue()) {
                    stop_signal = None;
                }
            }
            _ = tokio::time::sleep(POLL_INTERVAL) => {}
        }
    }
}

/// Run `spec` until it exits, times out, or the callback stops it.
///
/// Lifecycle guarantees towards the callback (PTY only, where a terminal
/// card exists):
/// - `on_terminal_attached` fires right after the spawn, **before any
///   output**, so a UI can show a live terminal card (with its stop button)
///   even for commands that stay silent, like `sleep`;
/// - `on_terminal_exit` fires exactly once on every path (exit, stop,
///   timeout), so a card never keeps spinning.
pub(crate) async fn run_to_end(
    spec: PtySpawnSpec,
    working_dir: Option<&PathBuf>,
    callback: Option<&dyn StreamingCallback>,
    options: RunOptions,
) -> Result<CommandOutput> {
    check_working_dir(working_dir)?;
    let mut config = PtySpawnConfig::from_argv(spec.argv);
    config.env = spec.env;
    config.keep_alive = spec.keep_alive;
    config.working_dir = working_dir.cloned();
    config.tty = options.tty;
    if options.tty {
        // A PTY makes programs believe they are interactive: git & co.
        // would start a pager that waits forever for a key. Nothing can
        // answer a command that runs to its end, so disable pagers unless
        // the caller set them. Background sessions (execute_command's
        // session mode) keep them.
        for (key, value) in [("PAGER", "cat"), ("GIT_PAGER", "cat")] {
            if !config.env.iter().any(|(k, _)| k == key) {
                config.env.push((key.to_string(), value.to_string()));
            }
        }
    }

    let session = PtySession::spawn(config)?;
    // Until the command exits by itself, dropping this future (the agent
    // loop abandoned the call) kills the whole process group.
    let mut guard = KillOnDrop(Some(&session));
    let terminal = callback.filter(|_| options.tty);
    if let Some(callback) = terminal {
        let _ = callback.on_terminal_attached(BACKEND_TERMINAL_ID);
    }

    let mut output = Output::new(options.tty, callback, options.max_output_bytes);
    let interruption = {
        let ending = wait_for_interruption(callback, options.timeout);
        let mut ending = std::pin::pin!(ending);
        loop {
            tokio::select! {
                read = session.read_output() => match read {
                    OutputRead::Output(bytes) => output.push(&bytes),
                    OutputRead::Exited(code) => {
                        // What it left running in the background is its own.
                        guard.0 = None;
                        if let Some(callback) = terminal {
                            let _ = callback.on_terminal_exit(code);
                        }
                        return Ok(CommandOutput::exited(code, output.finish()));
                    }
                },
                interruption = &mut ending => break interruption,
                _ = tokio::time::sleep_until(output.next_flush()), if output.has_pending() => {
                    output.flush(false);
                }
            }
        }
    };

    let exit_code = end_process(&session, &mut output).await;
    guard.0 = None;
    if let Some(callback) = terminal {
        let _ = callback.on_terminal_exit(exit_code);
    }
    Ok(CommandOutput::interrupted(
        interruption,
        exit_code,
        output.finish(),
    ))
}

/// End a process that is still running: interrupt it (Ctrl-C), give it a
/// moment to exit and print what it has to say, then kill its process
/// group, which also ends children that ignored the interrupt or outlived
/// the shell. Returns the exit code, if it exited and reported one.
async fn end_process(session: &PtySession, output: &mut Output<'_>) -> Option<i32> {
    session.interrupt();
    let exited = read_until_exit(session, output, INTERRUPT_GRACE).await;
    session.kill_process_group();
    match exited {
        Some(code) => code,
        None => read_until_exit(session, output, KILL_DRAIN).await.flatten(),
    }
}

/// Kills the session's process group when dropped, unless cleared.
struct KillOnDrop<'a>(Option<&'a PtySession>);

impl Drop for KillOnDrop<'_> {
    fn drop(&mut self) {
        if let Some(session) = self.0 {
            session.kill_process_group();
        }
    }
}

/// Read output until the process exits or `limit` elapses; `Some(code)`
/// when it exited.
async fn read_until_exit(
    session: &PtySession,
    output: &mut Output<'_>,
    limit: Duration,
) -> Option<Option<i32>> {
    let deadline = Instant::now() + limit;
    loop {
        tokio::select! {
            read = session.read_output() => match read {
                OutputRead::Output(bytes) => output.push(&bytes),
                OutputRead::Exited(code) => return Some(code),
            },
            _ = tokio::time::sleep_until(deadline) => return None,
        }
    }
}

fn check_working_dir(working_dir: Option<&PathBuf>) -> Result<()> {
    if let Some(dir) = working_dir {
        if !dir.exists() {
            return Err(anyhow!(
                "Working directory does not exist: {}",
                dir.display()
            ));
        }
        if !dir.is_dir() {
            return Err(anyhow!("Path is not a directory: {}", dir.display()));
        }
    }
    Ok(())
}

/// The output of one command: collected for the result, and streamed to
/// the callback as it arrives.
struct Output<'a> {
    tty: bool,
    callback: Option<&'a dyn StreamingCallback>,
    collected: Collected,
    /// Raw bytes not yet streamed as plain text.
    pending: Vec<u8>,
    last_flush: Instant,
}

impl<'a> Output<'a> {
    fn new(tty: bool, callback: Option<&'a dyn StreamingCallback>, max_bytes: usize) -> Self {
        Self {
            tty,
            callback,
            collected: Collected::new(max_bytes),
            pending: Vec::new(),
            last_flush: Instant::now(),
        }
    }

    fn push(&mut self, bytes: &[u8]) {
        self.collected.push(bytes);
        let Some(callback) = self.callback else {
            return;
        };
        if self.tty {
            let _ = callback.on_terminal_output_chunk(bytes);
        }
        self.pending.extend_from_slice(bytes);
        if self.pending.len() >= STREAM_CHUNK_BYTES || Instant::now() >= self.next_flush() {
            self.flush(false);
        }
    }

    fn has_pending(&self) -> bool {
        !self.pending.is_empty()
    }

    fn next_flush(&self) -> Instant {
        self.last_flush + POLL_INTERVAL
    }

    /// Stream the pending text; unless `last`, an incomplete end (a cut
    /// character or escape sequence) waits for the next bytes.
    fn flush(&mut self, last: bool) {
        self.last_flush = Instant::now();
        let Some(callback) = self.callback else {
            return;
        };
        let keep = match (last, self.tty) {
            (true, _) => 0,
            (false, true) => pty_session::decode::incomplete_terminal_suffix(&self.pending),
            (false, false) => pty_session::decode::incomplete_utf8_suffix(&self.pending),
        };
        let rest = self.pending.split_off(self.pending.len() - keep);
        let ready = std::mem::replace(&mut self.pending, rest);
        let text = self.decode(&ready);
        if !text.is_empty() {
            let _ = callback.on_output_chunk(&text);
        }
    }

    fn decode(&self, bytes: &[u8]) -> String {
        decode(self.tty, bytes)
    }

    /// Stream what is left and return the text for the result.
    fn finish(&mut self) -> String {
        self.flush(true);
        let tty = self.tty;
        std::mem::replace(&mut self.collected, Collected::new(0)).finish(|bytes| decode(tty, bytes))
    }
}

fn decode(tty: bool, bytes: &[u8]) -> String {
    if tty {
        sanitize_terminal_output(bytes)
    } else {
        String::from_utf8_lossy(bytes).into_owned()
    }
}

/// The output kept for the result: the first and the last half of
/// `max_bytes`, and how many bytes in between were dropped.
struct Collected {
    head: Vec<u8>,
    head_cap: usize,
    tail: std::collections::VecDeque<u8>,
    tail_cap: usize,
    omitted: usize,
}

impl Collected {
    fn new(max_bytes: usize) -> Self {
        let head_cap = max_bytes / 2;
        Self {
            head: Vec::new(),
            head_cap,
            tail: std::collections::VecDeque::new(),
            tail_cap: max_bytes - head_cap,
            omitted: 0,
        }
    }

    fn push(&mut self, mut bytes: &[u8]) {
        if self.head.len() < self.head_cap {
            let take = (self.head_cap - self.head.len()).min(bytes.len());
            self.head.extend_from_slice(&bytes[..take]);
            bytes = &bytes[take..];
        }
        if bytes.len() >= self.tail_cap {
            self.omitted += self.tail.len() + bytes.len() - self.tail_cap;
            self.tail.clear();
            bytes = &bytes[bytes.len() - self.tail_cap..];
        }
        self.tail.extend(bytes);
        let excess = self.tail.len().saturating_sub(self.tail_cap);
        if excess > 0 {
            self.tail.drain(..excess);
            self.omitted += excess;
        }
    }

    /// The text, with a note in place of the dropped middle. Characters
    /// cut at its edges count as dropped.
    fn finish(self, decode: impl Fn(&[u8]) -> String) -> String {
        let mut head = self.head;
        let tail: Vec<u8> = self.tail.into();
        if self.omitted == 0 {
            head.extend_from_slice(&tail);
            return decode(&head);
        }
        let cut = pty_session::decode::incomplete_utf8_suffix(&head);
        head.truncate(head.len() - cut);
        let skip = tail
            .iter()
            .take(3)
            .take_while(|&&byte| byte & 0xC0 == 0x80)
            .count();
        let missing = self.omitted + cut + skip;
        format!(
            "{}\n[... {missing} bytes omitted ...]\n{}",
            decode(&head),
            decode(&tail[skip..])
        )
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, Ordering};
    use tokio::sync::Notify;

    /// Records what the driver tells it; `stop()` asks to stop, with or
    /// without waking the driver through `stop_signal`.
    #[derive(Default)]
    pub(crate) struct Recorder {
        pub plain: Mutex<String>,
        pub raw: Mutex<Vec<u8>>,
        pub exits: Mutex<Vec<Option<i32>>>,
        stopped: AtomicBool,
        signal: Notify,
        /// Without a signal, only polling notices the stop.
        pub silent_stop: bool,
    }

    impl Recorder {
        pub fn stop(&self) {
            self.stopped.store(true, Ordering::SeqCst);
            if !self.silent_stop {
                self.signal.notify_waiters();
            }
        }

        pub fn plain(&self) -> String {
            self.plain.lock().unwrap().clone()
        }

        /// Wait until the plain stream contains `needle`.
        pub async fn wait_for_text(&self, needle: &str) {
            tokio::time::timeout(Duration::from_secs(10), async {
                while !self.plain().contains(needle) {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap_or_else(|_| panic!("{needle:?} never streamed: {:?}", self.plain()));
        }
    }

    impl StreamingCallback for Recorder {
        fn on_output_chunk(&self, chunk: &str) -> Result<()> {
            self.plain.lock().unwrap().push_str(chunk);
            Ok(())
        }

        fn on_terminal_output_chunk(&self, bytes: &[u8]) -> Result<()> {
            self.raw.lock().unwrap().extend_from_slice(bytes);
            Ok(())
        }

        fn on_terminal_exit(&self, exit_code: Option<i32>) -> Result<()> {
            self.exits.lock().unwrap().push(exit_code);
            Ok(())
        }

        fn should_continue(&self) -> bool {
            !self.stopped.load(Ordering::SeqCst)
        }

        fn stop_signal(
            &self,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>> {
            Box::pin(async {
                if !self.stopped.load(Ordering::SeqCst) {
                    self.signal.notified().await;
                }
            })
        }
    }

    pub(crate) fn options(tty: bool) -> RunOptions {
        RunOptions {
            tty,
            ..RunOptions::pty()
        }
    }

    async fn run(
        command_line: &str,
        callback: Option<&dyn StreamingCallback>,
        options: RunOptions,
    ) -> CommandOutput {
        tokio::time::timeout(
            Duration::from_secs(30),
            run_to_end(PtySpawnSpec::shell(command_line), None, callback, options),
        )
        .await
        .expect("the command should end")
        .expect("the command should run")
    }

    const MODES: [bool; 2] = [false, true];

    #[tokio::test(flavor = "multi_thread")]
    async fn a_command_runs_to_its_exit() {
        for tty in MODES {
            let recorder = Recorder::default();
            let result = run("echo hello; exit 3", Some(&recorder), options(tty)).await;
            assert_eq!(result.exit_code, Some(3), "tty={tty}");
            assert!(!result.success);
            assert_eq!(result.interruption, None);
            assert_eq!(result.output.trim(), "hello", "tty={tty}");
            assert_eq!(recorder.plain().trim(), "hello", "tty={tty}");
            let exits = recorder.exits.lock().unwrap().clone();
            assert_eq!(exits, if tty { vec![Some(3)] } else { vec![] });
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_timeout_returns_the_output_so_far() {
        for tty in MODES {
            let timeout = Duration::from_secs(1);
            let result = run(
                "echo before-timeout; sleep 30",
                None,
                RunOptions {
                    tty,
                    timeout,
                    ..RunOptions::pty()
                },
            )
            .await;
            assert_eq!(result.interruption, Some(Interruption::Timeout(timeout)));
            assert!(!result.success);
            assert!(
                result.output.contains("before-timeout"),
                "tty={tty}: {:?}",
                result.output
            );
        }
    }

    async fn stop_a_silent_sleep(tty: bool, silent_stop: bool) {
        let recorder = Recorder {
            silent_stop,
            ..Default::default()
        };
        let run = run("echo started; sleep 30", Some(&recorder), options(tty));
        let stop = async {
            recorder.wait_for_text("started").await;
            recorder.stop();
            Instant::now()
        };
        let (result, stopped_at) = tokio::join!(run, stop);
        let took = stopped_at.elapsed();
        assert!(took < Duration::from_secs(2), "tty={tty}: took {took:?}");
        assert_eq!(result.interruption, Some(Interruption::Stop));
        assert!(result.output.contains("started"), "{:?}", result.output);
        if tty {
            assert_eq!(recorder.exits.lock().unwrap().len(), 1);
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_stop_ends_a_silent_command_at_once() {
        for tty in MODES {
            stop_a_silent_sleep(tty, false).await;
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_stop_without_a_signal_is_noticed_by_polling() {
        for tty in MODES {
            stop_a_silent_sleep(tty, true).await;
        }
    }

    #[cfg(target_family = "unix")]
    #[tokio::test(flavor = "multi_thread")]
    async fn a_timeout_ends_the_children_too() {
        use crate::executor_tests::{Pids, SHELL_AND_CHILD};
        for tty in MODES {
            let recorder = Recorder::default();
            let timeout = Duration::from_secs(2);
            let run = run(
                SHELL_AND_CHILD,
                Some(&recorder),
                RunOptions {
                    tty,
                    timeout,
                    ..RunOptions::pty()
                },
            );
            let (result, pids) = tokio::join!(run, Pids::wait_reported(&recorder));
            assert_eq!(result.interruption, Some(Interruption::Timeout(timeout)));
            assert!(pids.gone().await, "tty={tty}: {:?} survived", pids.0);
        }
    }

    #[cfg(target_family = "unix")]
    #[tokio::test(flavor = "multi_thread")]
    async fn a_command_that_ignores_the_interrupt_is_killed_within_the_stop_grace() {
        use crate::executor_tests::Pids;
        for tty in MODES {
            let recorder = Recorder::default();
            let run = run(
                "trap '' INT; sleep 30 & echo pids=$$,$!; wait",
                Some(&recorder),
                options(tty),
            );
            let stop = async {
                let pids = Pids::wait_reported(&recorder).await;
                recorder.stop();
                (pids, Instant::now())
            };
            let (result, (pids, stopped_at)) = tokio::join!(run, stop);
            let took = stopped_at.elapsed();
            // The agent loop abandons a tool 3 s after a stop.
            assert!(
                took < Duration::from_millis(2500),
                "tty={tty}: took {took:?}"
            );
            assert_eq!(result.interruption, Some(Interruption::Stop));
            assert!(pids.gone().await, "tty={tty}: {:?} survived", pids.0);
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn output_beyond_the_bound_keeps_start_and_end_and_counts_the_rest() {
        // 6 + 10000 * 11 + 4 bytes on pipes.
        let command = "printf 'START\\n'; yes 0123456789 | head -n 10000; printf 'END\\n'";
        for tty in MODES {
            let recorder = Recorder::default();
            let result = run(
                command,
                Some(&recorder),
                RunOptions {
                    tty,
                    max_output_bytes: 1000,
                    ..RunOptions::pty()
                },
            )
            .await;
            assert_eq!(result.exit_code, Some(0));
            let output = &result.output;
            assert!(
                output.starts_with("START\n0123456789\n"),
                "tty={tty}: {output:?}"
            );
            assert!(
                output.ends_with("0123456789\nEND\n"),
                "tty={tty}: {output:?}"
            );
            assert!(output.len() < 1200, "tty={tty}: {}", output.len());
            if !tty {
                assert!(
                    output.contains("\n[... 109010 bytes omitted ...]\n"),
                    "{output:?}"
                );
            } else {
                assert!(output.contains(" bytes omitted ...]"), "{output:?}");
            }
            // Streaming is not bounded: the card sees everything.
            assert_eq!(recorder.plain().matches("0123456789").count(), 10000);
        }
    }

    #[test]
    fn a_cut_through_a_character_counts_its_bytes_as_omitted() {
        let mut collected = Collected::new(4);
        collected.push("aäbcdéf".as_bytes()); // 9 bytes: a C3A4 b c d C3A9 f
        let text = collected.finish(|bytes| String::from_utf8_lossy(bytes).into_owned());
        // Head "a" + half of "ä", tail half of "é" + "f": the halves are
        // omitted, not replaced.
        assert_eq!(text, "a\n[... 7 bytes omitted ...]\nf");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_character_split_between_two_reads_stays_whole() {
        for tty in MODES {
            let recorder = Recorder::default();
            let result = run(
                "printf 'x\\303'; sleep 0.5; printf '\\244y\\n'",
                Some(&recorder),
                options(tty),
            )
            .await;
            assert_eq!(result.output.trim_end(), "x\u{e4}y", "tty={tty}");
            assert_eq!(recorder.plain().trim_end(), "x\u{e4}y", "tty={tty}");
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn invalid_bytes_are_replaced() {
        for tty in MODES {
            let recorder = Recorder::default();
            let result = run("printf 'a\\377b\\n'", Some(&recorder), options(tty)).await;
            assert_eq!(result.output.trim_end(), "a\u{fffd}b", "tty={tty}");
            assert_eq!(recorder.plain().trim_end(), "a\u{fffd}b", "tty={tty}");
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn output_streams_before_the_command_ends() {
        for tty in MODES {
            let recorder = Recorder::default();
            let run = run(
                "echo early; sleep 1; echo late",
                Some(&recorder),
                options(tty),
            );
            let watch = async {
                recorder.wait_for_text("early").await;
                assert!(!recorder.plain().contains("late"), "tty={tty}");
            };
            let (result, ()) = tokio::join!(run, watch);
            assert!(result.output.contains("late"));
        }
    }
}
