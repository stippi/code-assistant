use std::path::PathBuf;
use std::sync::Arc;

use anyhow::Result;
#[cfg(target_os = "macos")]
use anyhow::bail;
use async_trait::async_trait;
use sandbox::{SandboxContext, SandboxPolicy};
#[cfg(not(target_os = "macos"))]
use tracing::warn;

use crate::{CommandExecutor, CommandOutput, SandboxCommandRequest, StreamingCallback};

/// Wraps a command executor with a sandbox policy. On macOS restricted
/// policies are enforced with seatbelt (`sandbox-exec`); on other platforms
/// commands run unrestricted with a warning.
pub struct SandboxedCommandExecutor {
    inner: Box<dyn CommandExecutor>,
    policy: SandboxPolicy,
    sandbox_context: Option<Arc<SandboxContext>>,
}

impl SandboxedCommandExecutor {
    /// `_session_id` is not used; the parameter stays for API compatibility.
    pub fn new(
        inner: Box<dyn CommandExecutor>,
        policy: SandboxPolicy,
        sandbox_context: Option<Arc<SandboxContext>>,
        _session_id: Option<String>,
    ) -> Self {
        Self {
            inner,
            policy,
            sandbox_context,
        }
    }

    pub fn policy(&self) -> &SandboxPolicy {
        &self.policy
    }
}

#[async_trait]
impl CommandExecutor for SandboxedCommandExecutor {
    async fn execute(
        &self,
        command_line: &str,
        working_dir: Option<&PathBuf>,
        sandbox_request: Option<&SandboxCommandRequest>,
    ) -> Result<CommandOutput> {
        if self.should_bypass(sandbox_request) {
            return self
                .inner
                .execute(command_line, working_dir, sandbox_request)
                .await;
        }

        if !self.policy.requires_restrictions() {
            return self
                .inner
                .execute(command_line, working_dir, sandbox_request)
                .await;
        }

        // Without a callback there is no terminal card: plain pipes, through
        // the same driver as everything else.
        #[cfg(target_os = "macos")]
        {
            let cwd = canonical_working_dir(working_dir)?;
            let spec = self.prepare_pty_spawn(command_line, &cwd, sandbox_request)?;
            return crate::driver::run_to_end(
                spec,
                working_dir,
                None,
                crate::driver::RunOptions::pipes(),
            )
            .await;
        }

        #[cfg(not(target_os = "macos"))]
        {
            let policy = self.effective_policy(sandbox_request);
            warn!(
                "Sandbox policy {:?} requested but sandboxing is not supported on this platform; running unrestricted",
                policy
            );
            self.inner
                .execute(command_line, working_dir, sandbox_request)
                .await
        }
    }

    async fn execute_streaming(
        &self,
        command_line: &str,
        working_dir: Option<&PathBuf>,
        callback: Option<&dyn StreamingCallback>,
        sandbox_request: Option<&SandboxCommandRequest>,
    ) -> Result<CommandOutput> {
        if self.should_bypass(sandbox_request) {
            return self
                .inner
                .execute_streaming(command_line, working_dir, callback, sandbox_request)
                .await;
        }

        if !self.policy.requires_restrictions() {
            return self
                .inner
                .execute_streaming(command_line, working_dir, callback, sandbox_request)
                .await;
        }

        // Restricted streaming runs on a backend PTY through the driver with
        // a seatbelt-wrapped spawn spec; sandboxed commands are no special
        // case: they get the same live raw-output streaming, terminal
        // lifecycle callbacks, timeout and stop as unsandboxed ones.
        #[cfg(target_os = "macos")]
        {
            let cwd = canonical_working_dir(working_dir)?;
            let spec = self.prepare_pty_spawn(command_line, &cwd, sandbox_request)?;
            return crate::driver::run_to_end(
                spec,
                working_dir,
                callback,
                crate::driver::RunOptions::pty(),
            )
            .await;
        }

        #[cfg(not(target_os = "macos"))]
        {
            warn!(
                "Sandbox policy {:?} requested but sandboxing is not supported on this platform; running unrestricted",
                self.policy
            );
            self.inner
                .execute_streaming(command_line, working_dir, callback, sandbox_request)
                .await
        }
    }

    fn prepare_pty_spawn(
        &self,
        command_line: &str,
        working_dir: &std::path::Path,
        sandbox_request: Option<&SandboxCommandRequest>,
    ) -> Result<crate::PtySpawnSpec> {
        if self.should_bypass(sandbox_request) || !self.policy.requires_restrictions() {
            return self
                .inner
                .prepare_pty_spawn(command_line, working_dir, sandbox_request);
        }

        #[cfg(target_os = "macos")]
        {
            let policy = self.effective_policy(sandbox_request);
            let mut spec = crate::PtySpawnSpec::shell(command_line);
            let invocation = sandbox::build_seatbelt_invocation(spec.argv, &policy, working_dir)
                .map_err(|e| anyhow::anyhow!("Failed to prepare seatbelt invocation: {e}"))?;

            let mut argv = vec![invocation.executable.to_string_lossy().into_owned()];
            argv.extend(invocation.args);
            spec.argv = argv;
            spec.env
                .push(("CODE_ASSISTANT_SANDBOX".to_string(), "seatbelt".to_string()));
            if !policy.has_full_network_access() {
                spec.env.push((
                    "CODE_ASSISTANT_SANDBOX_NETWORK_DISABLED".to_string(),
                    "1".to_string(),
                ));
            }
            // The profile temp file must outlive the session, not just the
            // spawn: sandbox-exec reads it during startup.
            spec.keep_alive = Some(Box::new(invocation.policy_path));
            Ok(spec)
        }

        #[cfg(not(target_os = "macos"))]
        {
            warn!(
                "Sandbox policy {:?} requested but sandboxing is not supported on this platform; running PTY session unrestricted",
                self.policy
            );
            self.inner
                .prepare_pty_spawn(command_line, working_dir, sandbox_request)
        }
    }
}

impl SandboxedCommandExecutor {
    fn should_bypass(&self, request: Option<&SandboxCommandRequest>) -> bool {
        request.is_some_and(|req| req.bypass_sandbox)
    }

    fn effective_policy(&self, request: Option<&SandboxCommandRequest>) -> SandboxPolicy {
        let mut policy = if request.is_some_and(|req| req.read_only) {
            SandboxPolicy::ReadOnly
        } else {
            self.policy.clone()
        };

        if let SandboxPolicy::WorkspaceWrite {
            ref mut writable_roots,
            ..
        } = policy
        {
            if let Some(context) = &self.sandbox_context {
                for root in context.roots() {
                    push_unique_root(writable_roots, root);
                }
            }
            if let Some(req) = request {
                for root in &req.writable_roots {
                    push_unique_root(writable_roots, root.clone());
                }
            }
        }

        policy
    }
}

fn push_unique_root(roots: &mut Vec<PathBuf>, candidate: PathBuf) {
    if !roots
        .iter()
        .any(|existing| existing.starts_with(&candidate) || candidate.starts_with(existing))
    {
        roots.push(candidate);
    }
}

#[cfg(target_os = "macos")]
fn canonical_working_dir(working_dir: Option<&PathBuf>) -> Result<PathBuf> {
    match working_dir {
        Some(dir) => {
            if !dir.exists() {
                bail!("Working directory does not exist: {}", dir.display());
            }
            if !dir.is_dir() {
                bail!("Path is not a directory: {}", dir.display());
            }
            Ok(dir.canonicalize().unwrap_or_else(|_| dir.clone()))
        }
        None => Ok(std::env::current_dir()?),
    }
}
