//! Runs commands in the ACP client's terminals (`terminal/*` methods).
//!
//! The process lives in the client, so the local driver of
//! `command_executor` does not fit: output is read by polling a buffer the
//! client keeps (already decoded, and cut from the front at
//! `output_byte_limit`), and the client offers no interrupt, only a kill.
//! What is shared is the decision when to end a command,
//! [`command_executor::wait_for_interruption`] (timeout or stop), and the
//! shape of the result ([`CommandOutput::interrupted`]).
//!
//! The order follows the protocol: at a timeout or stop `terminal/kill`,
//! then `terminal/output` for the final output, then `terminal/release`.
//! The release is also sent when the call is dropped, which kills a command
//! still running.

use agent_client_protocol::schema as acp;
use anyhow::{Result, anyhow};
use async_trait::async_trait;
use std::path::PathBuf;
use std::sync::Arc;
use tokio::time::Duration;

use crate::ClientConn;
use command_executor::{
    CommandExecutor, CommandOutput, DEFAULT_TIMEOUT, SandboxCommandRequest, StreamingCallback,
    wait_for_interruption,
};

/// Output the client keeps per terminal; earlier output is cut off.
const OUTPUT_BYTE_LIMIT: u64 = 1_048_576;
const POLL_INTERVAL: Duration = Duration::from_millis(100);
/// How long each request of the ending (kill, final output) may take, so a
/// stopped command returns well within the agent loop's 3-second grace.
const END_REQUEST_LIMIT: Duration = Duration::from_secs(1);

/// The client's `terminal/*` methods the executor uses.
#[async_trait]
trait TerminalClient: Send + Sync {
    async fn create(&self, command_line: &str, cwd: Option<PathBuf>) -> Result<acp::TerminalId>;
    async fn output(&self, terminal_id: &acp::TerminalId) -> Result<acp::TerminalOutputResponse>;
    async fn kill(&self, terminal_id: &acp::TerminalId) -> Result<()>;
    /// Sent without waiting for the answer, so it also works from `Drop`.
    fn release(&self, terminal_id: &acp::TerminalId);
}

struct AcpTerminalClient {
    session_id: acp::SessionId,
    conn: ClientConn,
}

#[async_trait]
impl TerminalClient for AcpTerminalClient {
    async fn create(&self, command_line: &str, cwd: Option<PathBuf>) -> Result<acp::TerminalId> {
        // Pass the complete command line as the command parameter with empty args.
        // This avoids escaping issues on the Zed side when args are passed separately.
        let request =
            acp::CreateTerminalRequest::new(self.session_id.clone(), command_line.to_string())
                .cwd(cwd)
                .output_byte_limit(OUTPUT_BYTE_LIMIT);
        let response = self
            .conn
            .send_request(request)
            .block_task()
            .await
            .map_err(|e| anyhow!("Failed to create terminal: {e}"))?;
        Ok(response.terminal_id)
    }

    async fn output(&self, terminal_id: &acp::TerminalId) -> Result<acp::TerminalOutputResponse> {
        self.conn
            .send_request(acp::TerminalOutputRequest::new(
                self.session_id.clone(),
                terminal_id.clone(),
            ))
            .block_task()
            .await
            .map_err(|e| anyhow!("Failed to get terminal output: {e}"))
    }

    async fn kill(&self, terminal_id: &acp::TerminalId) -> Result<()> {
        self.conn
            .send_request(acp::KillTerminalRequest::new(
                self.session_id.clone(),
                terminal_id.clone(),
            ))
            .block_task()
            .await
            .map(|_| ())
            .map_err(|e| anyhow!("Failed to kill terminal: {e}"))
    }

    fn release(&self, terminal_id: &acp::TerminalId) {
        // The request is queued at once; its answer is not needed.
        drop(self.conn.send_request(acp::ReleaseTerminalRequest::new(
            self.session_id.clone(),
            terminal_id.clone(),
        )));
    }
}

/// CommandExecutor implementation that uses the ACP Terminal Protocol instead of
/// executing commands locally.
///
/// The SDK connection is `Send + Clone`, so the executor holds a
/// `ConnectionTo<Client>` and drives the `terminal/*` RPCs directly from the
/// agent task (no `spawn_local` worker needed).
pub struct ACPTerminalCommandExecutor {
    client: Arc<dyn TerminalClient>,
    timeout: Duration,
}

impl ACPTerminalCommandExecutor {
    pub fn new(session_id: acp::SessionId, conn: ClientConn) -> Self {
        Self {
            client: Arc::new(AcpTerminalClient { session_id, conn }),
            timeout: DEFAULT_TIMEOUT,
        }
    }
}

#[async_trait]
impl CommandExecutor for ACPTerminalCommandExecutor {
    async fn execute(
        &self,
        command_line: &str,
        working_dir: Option<&PathBuf>,
        sandbox_request: Option<&SandboxCommandRequest>,
    ) -> Result<CommandOutput> {
        self.execute_streaming(command_line, working_dir, None, sandbox_request)
            .await
    }

    async fn execute_streaming(
        &self,
        command_line: &str,
        working_dir: Option<&PathBuf>,
        callback: Option<&dyn StreamingCallback>,
        _sandbox_request: Option<&SandboxCommandRequest>,
    ) -> Result<CommandOutput> {
        self.run_command(command_line, working_dir.cloned(), callback)
            .await
    }
}

/// Releases the terminal when dropped: after the command's result was
/// read, or when the call is abandoned.
struct Release<'a> {
    client: &'a dyn TerminalClient,
    terminal_id: acp::TerminalId,
}

impl Drop for Release<'_> {
    fn drop(&mut self) {
        self.client.release(&self.terminal_id);
    }
}

impl ACPTerminalCommandExecutor {
    async fn run_command(
        &self,
        command_line: &str,
        cwd: Option<PathBuf>,
        callback: Option<&dyn StreamingCallback>,
    ) -> Result<CommandOutput> {
        let client = self.client.as_ref();
        let terminal_id = client.create(command_line, cwd).await?;
        let _release = Release {
            client,
            terminal_id: terminal_id.clone(),
        };

        if let Some(callback) = callback {
            let _ = callback.on_terminal_attached(terminal_id.0.as_ref());
        }

        let mut streamed = StreamedOutput::default();
        let ending = wait_for_interruption(callback, self.timeout);
        let mut ending = std::pin::pin!(ending);
        let interruption = loop {
            let response = tokio::select! {
                interruption = &mut ending => break interruption,
                response = client.output(&terminal_id) => response?,
            };
            streamed.forward(&response, callback);
            if let Some(status) = &response.exit_status {
                return Ok(CommandOutput::exited(
                    exit_code(status),
                    result_text(&response),
                ));
            }
            tokio::select! {
                interruption = &mut ending => break interruption,
                _ = tokio::time::sleep(POLL_INTERVAL) => {}
            }
        };

        // Kill, then read what it printed until then; the release follows
        // when `_release` drops.
        match tokio::time::timeout(END_REQUEST_LIMIT, client.kill(&terminal_id)).await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => tracing::warn!("{error}"),
            Err(_) => tracing::warn!("ACP client did not answer terminal/kill in time"),
        }
        let (exit_code, output) =
            match tokio::time::timeout(END_REQUEST_LIMIT, client.output(&terminal_id)).await {
                Ok(Ok(response)) => (
                    response.exit_status.as_ref().and_then(exit_code),
                    result_text(&response),
                ),
                outcome => {
                    if let Ok(Err(error)) = outcome {
                        tracing::warn!("{error}");
                    }
                    (None, streamed.last_output)
                }
            };
        Ok(CommandOutput::interrupted(interruption, exit_code, output))
    }
}

fn exit_code(status: &acp::TerminalExitStatus) -> Option<i32> {
    status.exit_code.map(|code| code as i32)
}

/// The output for the result; says so when the client cut off its start.
fn result_text(response: &acp::TerminalOutputResponse) -> String {
    if response.truncated {
        format!("[... earlier output omitted ...]\n{}", response.output)
    } else {
        response.output.clone()
    }
}

/// Streams what is new in each `terminal/output` answer.
#[derive(Default)]
struct StreamedOutput {
    /// Bytes of the client's buffer already streamed.
    seen: usize,
    last_output: String,
}

impl StreamedOutput {
    fn forward(
        &mut self,
        response: &acp::TerminalOutputResponse,
        callback: Option<&dyn StreamingCallback>,
    ) {
        let output = &response.output;
        // The client cut its buffer from the front: what is new can no
        // longer be told apart, so start over.
        if output.len() < self.seen || !output.is_char_boundary(self.seen) {
            self.seen = 0;
        }
        if output.len() > self.seen {
            if let Some(callback) = callback {
                let _ = callback.on_output_chunk(&output[self.seen..]);
            }
            self.seen = output.len();
        }
        self.last_output.clone_from(output);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, Ordering};

    /// A client terminal whose command prints `outputs` one per poll and
    /// exits with `exit` after the last one (never, if `None`).
    struct FakeClient {
        outputs: Mutex<Vec<String>>,
        exit: Option<u32>,
        truncated: bool,
        current: Mutex<String>,
        killed: AtomicBool,
        calls: Mutex<Vec<&'static str>>,
    }

    impl FakeClient {
        fn new(outputs: &[&str], exit: Option<u32>) -> Arc<Self> {
            Arc::new(Self {
                outputs: Mutex::new(outputs.iter().rev().map(|s| s.to_string()).collect()),
                exit,
                truncated: false,
                current: Mutex::new(String::new()),
                killed: AtomicBool::new(false),
                calls: Mutex::new(Vec::new()),
            })
        }

        fn calls(&self) -> Vec<&'static str> {
            self.calls.lock().unwrap().clone()
        }
    }

    #[async_trait]
    impl TerminalClient for FakeClient {
        async fn create(&self, _: &str, _: Option<PathBuf>) -> Result<acp::TerminalId> {
            self.calls.lock().unwrap().push("create");
            Ok(acp::TerminalId::new("term-1"))
        }

        async fn output(&self, _: &acp::TerminalId) -> Result<acp::TerminalOutputResponse> {
            self.calls.lock().unwrap().push("output");
            let mut outputs = self.outputs.lock().unwrap();
            let mut current = self.current.lock().unwrap();
            if let Some(next) = outputs.pop() {
                *current = next;
            }
            let status = if self.killed.load(Ordering::SeqCst) {
                Some(acp::TerminalExitStatus::new().signal("SIGKILL".to_string()))
            } else if outputs.is_empty() {
                self.exit
                    .map(|code| acp::TerminalExitStatus::new().exit_code(code))
            } else {
                None
            };
            Ok(
                acp::TerminalOutputResponse::new(current.clone(), self.truncated)
                    .exit_status(status),
            )
        }

        async fn kill(&self, _: &acp::TerminalId) -> Result<()> {
            self.calls.lock().unwrap().push("kill");
            self.killed.store(true, Ordering::SeqCst);
            Ok(())
        }

        fn release(&self, _: &acp::TerminalId) {
            self.calls.lock().unwrap().push("release");
        }
    }

    fn executor(client: Arc<FakeClient>, timeout: Duration) -> ACPTerminalCommandExecutor {
        ACPTerminalCommandExecutor { client, timeout }
    }

    #[derive(Default)]
    struct Recorder {
        plain: Mutex<String>,
        stopped: AtomicBool,
        signal: tokio::sync::Notify,
    }

    impl Recorder {
        fn stop(&self) {
            self.stopped.store(true, Ordering::SeqCst);
            self.signal.notify_waiters();
        }
    }

    impl StreamingCallback for Recorder {
        fn on_output_chunk(&self, chunk: &str) -> Result<()> {
            self.plain.lock().unwrap().push_str(chunk);
            Ok(())
        }

        fn should_continue(&self) -> bool {
            !self.stopped.load(Ordering::SeqCst)
        }

        fn stop_signal(
            &self,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>> {
            Box::pin(self.signal.notified())
        }
    }

    #[tokio::test]
    async fn a_command_that_exits_is_released_after_its_output_was_read() -> Result<()> {
        let client = FakeClient::new(&["hel", "hello\n"], Some(0));
        let recorder = Recorder::default();
        let result = executor(client.clone(), DEFAULT_TIMEOUT)
            .execute_streaming("echo hello", None, Some(&recorder), None)
            .await?;
        assert!(result.success);
        assert_eq!(result.output, "hello\n");
        assert_eq!(*recorder.plain.lock().unwrap(), "hello\n");
        assert_eq!(client.calls(), ["create", "output", "output", "release"]);
        Ok(())
    }

    #[tokio::test]
    async fn a_stop_kills_reads_the_output_and_releases_at_once() -> Result<()> {
        let client = FakeClient::new(&["started\n"], None);
        let recorder = Recorder::default();
        let executor = executor(client.clone(), DEFAULT_TIMEOUT);
        let run = executor.execute_streaming("sleep 600", None, Some(&recorder), None);
        let stop = async {
            while recorder.plain.lock().unwrap().is_empty() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            recorder.stop();
            tokio::time::Instant::now()
        };
        let (result, stopped_at) = tokio::join!(run, stop);
        assert!(stopped_at.elapsed() < Duration::from_millis(500));
        let result = result?;
        assert_eq!(
            result.interruption,
            Some(command_executor::Interruption::Stop)
        );
        assert_eq!(result.output, "started\n");
        assert_eq!(result.exit_code, None);
        let calls = client.calls();
        assert_eq!(calls[calls.len() - 3..], ["kill", "output", "release"]);
        Ok(())
    }

    #[tokio::test]
    async fn a_timeout_returns_the_output_so_far() -> Result<()> {
        let client = FakeClient::new(&["compiling\n"], None);
        let timeout = Duration::from_millis(300);
        let result = executor(client.clone(), timeout)
            .execute("make", None, None)
            .await?;
        assert_eq!(
            result.interruption,
            Some(command_executor::Interruption::Timeout(timeout))
        );
        assert_eq!(result.output, "compiling\n");
        assert_eq!(client.calls().last(), Some(&"release"));
        Ok(())
    }

    #[tokio::test]
    async fn a_dropped_call_releases_the_terminal() {
        let client = FakeClient::new(&["started\n"], None);
        let executor = executor(client.clone(), DEFAULT_TIMEOUT);
        let run = executor.execute("sleep 600", None, None);
        let dropped = tokio::time::timeout(Duration::from_millis(300), run).await;
        assert!(dropped.is_err(), "the command should still run");
        assert_eq!(client.calls().last(), Some(&"release"));
    }

    #[tokio::test]
    async fn output_cut_by_the_client_inside_a_character_does_not_panic() -> Result<()> {
        // 5 bytes seen; the client then cut the front, and byte 5 of the
        // new buffer lies inside "é".
        let client = Arc::new(FakeClient {
            truncated: true,
            ..Arc::into_inner(FakeClient::new(&["aaaaa", "abcdéz"], Some(0))).unwrap()
        });
        let recorder = Recorder::default();
        let result = executor(client, DEFAULT_TIMEOUT)
            .execute_streaming("cat big", None, Some(&recorder), None)
            .await?;
        assert_eq!(result.output, "[... earlier output omitted ...]\nabcdéz");
        Ok(())
    }
}
