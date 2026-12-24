//! Blocking command execution on a backend PTY.
//!
//! The PTY lives in the tokio world, output streams one-way to the UI as
//! raw ANSI chunks (via `StreamingCallback::on_terminal_output_chunk`), and
//! the agent loop never waits on the UI thread. The run itself is
//! [`crate::driver::run_to_end`], shared with the other local executors.

use crate::driver::{RunOptions, run_to_end};
use crate::{
    CommandExecutor, CommandOutput, PtySpawnSpec, SandboxCommandRequest, StreamingCallback,
};
use anyhow::Result;
use std::path::PathBuf;

pub struct PtyCommandExecutor;

#[async_trait::async_trait]
impl CommandExecutor for PtyCommandExecutor {
    async fn execute(
        &self,
        command_line: &str,
        working_dir: Option<&PathBuf>,
        sandbox_request: Option<&SandboxCommandRequest>,
    ) -> Result<CommandOutput> {
        // Non-streaming callers (format-on-save from the edit tools) don't
        // render a terminal card; skip the PTY overhead.
        crate::DefaultCommandExecutor
            .execute(command_line, working_dir, sandbox_request)
            .await
    }

    async fn execute_streaming(
        &self,
        command_line: &str,
        working_dir: Option<&PathBuf>,
        callback: Option<&dyn StreamingCallback>,
        _sandbox_request: Option<&SandboxCommandRequest>,
    ) -> Result<CommandOutput> {
        // When this executor is wrapped by SandboxedCommandExecutor and
        // restrictions apply, the wrapper prepares a seatbelt spec and runs
        // it through the driver itself, never reaching this inner executor.
        run_to_end(
            PtySpawnSpec::shell(command_line),
            working_dir,
            callback,
            RunOptions::pty(),
        )
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::time::Duration;

    #[derive(Default)]
    struct RecordingCallback {
        plain: Mutex<Vec<String>>,
        raw: Mutex<Vec<Vec<u8>>>,
        attached: AtomicBool,
        exits: Mutex<Vec<Option<i32>>>,
        cancel_after_polls: Option<usize>,
        polls: AtomicUsize,
    }

    impl StreamingCallback for RecordingCallback {
        fn on_output_chunk(&self, chunk: &str) -> Result<()> {
            self.plain.lock().unwrap().push(chunk.to_string());
            Ok(())
        }

        fn on_terminal_output_chunk(&self, bytes: &[u8]) -> Result<()> {
            self.raw.lock().unwrap().push(bytes.to_vec());
            Ok(())
        }

        fn on_terminal_attached(&self, _terminal_id: &str) -> Result<()> {
            self.attached.store(true, Ordering::Relaxed);
            Ok(())
        }

        fn on_terminal_exit(&self, exit_code: Option<i32>) -> Result<()> {
            self.exits.lock().unwrap().push(exit_code);
            Ok(())
        }

        fn should_continue(&self) -> bool {
            let polls = self.polls.fetch_add(1, Ordering::Relaxed);
            match self.cancel_after_polls {
                Some(limit) => polls < limit,
                None => true,
            }
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn runs_to_completion_with_both_stream_kinds() -> Result<()> {
        let callback = RecordingCallback::default();

        let result = PtyCommandExecutor
            .execute_streaming(
                "printf '\\033[35mmagenta\\033[0m\\n'; exit 0",
                None,
                Some(&callback),
                None,
            )
            .await?;

        assert!(result.success);
        assert!(result.output.contains("magenta"));
        assert!(
            !result.output.contains('\u{1b}'),
            "plain output must be ANSI-free: {:?}",
            result.output
        );

        let raw: Vec<u8> = callback.raw.lock().unwrap().concat();
        assert!(raw.contains(&0x1b), "raw stream should keep ANSI escapes");
        let plain = callback.plain.lock().unwrap().join("");
        assert!(plain.contains("magenta"));

        assert!(
            callback.attached.load(Ordering::Relaxed),
            "terminal should be announced at spawn"
        );
        assert_eq!(
            callback.exits.lock().unwrap().as_slice(),
            &[Some(0)],
            "exit should be signalled exactly once"
        );
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn nonzero_exit_reports_failure() -> Result<()> {
        let result = PtyCommandExecutor
            .execute_streaming("echo boom; exit 2", None, None, None)
            .await?;
        assert!(!result.success);
        assert_eq!(result.exit_code, Some(2));
        assert!(result.output.contains("boom"));
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn silent_command_attaches_terminal_and_can_be_cancelled() -> Result<()> {
        // `sleep` never prints anything: the terminal must still be
        // announced (so the UI can show the card with its stop button),
        // and cancellation must work without any output having flowed.
        let callback = RecordingCallback {
            cancel_after_polls: Some(1),
            ..Default::default()
        };

        let started = std::time::Instant::now();
        let result = PtyCommandExecutor
            .execute_streaming("sleep 30", None, Some(&callback), None)
            .await?;

        assert!(!result.success, "a cancelled command is not a success");
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "cancellation should end the command quickly"
        );
        assert!(
            callback.attached.load(Ordering::Relaxed),
            "terminal should be announced even without output"
        );
        assert_eq!(
            callback.exits.lock().unwrap().len(),
            1,
            "exit should be signalled exactly once on cancellation"
        );
        Ok(())
    }
}
