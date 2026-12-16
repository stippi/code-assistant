//! Runs commands locally on plain pipes, without a terminal (stdin closed,
//! stdout and stderr merged).

use crate::driver::{RunOptions, run_to_end};
use crate::{
    CommandExecutor, CommandOutput, PtySpawnSpec, SandboxCommandRequest, StreamingCallback,
};
use anyhow::Result;
use std::path::PathBuf;

pub struct DefaultCommandExecutor;

#[async_trait::async_trait]
impl CommandExecutor for DefaultCommandExecutor {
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
        run_to_end(
            PtySpawnSpec::shell(command_line),
            working_dir,
            callback,
            RunOptions::pipes(),
        )
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn nonzero_exit_reports_exit_code() -> Result<()> {
        let result = DefaultCommandExecutor
            .execute_streaming("echo warn; exit 3", None, None, None)
            .await?;
        assert!(!result.success);
        assert_eq!(result.exit_code, Some(3));
        assert!(result.output.contains("warn"));
        Ok(())
    }

    #[tokio::test]
    async fn stdin_is_closed() -> Result<()> {
        // A command that reads stdin must not wait for (or eat) the input
        // of the process that runs it.
        let result = DefaultCommandExecutor
            .execute("cat; echo after-cat", None, None)
            .await?;
        assert!(result.output.contains("after-cat"), "{:?}", result.output);
        Ok(())
    }

    #[tokio::test]
    async fn a_missing_working_dir_is_an_error() {
        let missing = PathBuf::from("/definitely/not/here");
        let error = DefaultCommandExecutor
            .execute("true", Some(&missing), None)
            .await
            .expect_err("a missing working dir fails");
        assert!(error.to_string().contains("does not exist"), "{error}");
    }
}
