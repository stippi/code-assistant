use super::render::Render;
use super::result::ToolResult;
use super::spec::ToolSpec;
use crate::permissions::{
    PermissionDecision, PermissionMediator, PermissionRequest, PermissionRequestReason,
    ToolPermissions,
};
use anyhow::{Result, anyhow};
use command_executor::CommandExecutor;
use serde::{Deserialize, Serialize, de::DeserializeOwned};

/// Context provided to tools during execution.
///
/// The context itself is application-agnostic: it carries only generic
/// services. Application-specific services (project manager, UI, plan state,
/// sub-agent runner, …) travel in `extensions` as owned handles; tools
/// downcast them to the concrete type their application registered.
pub struct ToolContext<'a> {
    /// Command executor for running shell commands
    pub command_executor: &'a dyn CommandExecutor,
    /// Optional current tool ID for streaming output
    pub tool_id: Option<String>,
    /// The session this invocation runs in, when the embedding runtime has
    /// one — for tools that key state per session (e.g. schedulers).
    pub session_id: Option<String>,
    /// Optional permission handler for potentially sensitive operations
    pub permission_handler: Option<&'a dyn PermissionMediator>,
    /// The session's permission state, for tools that ask for escalations
    /// of their own and remember an "always (session)" answer.
    pub permissions: Option<&'a ToolPermissions>,
    /// Application-specific services for tools that need more than the fields
    /// above. Tools downcast this to the concrete type they were registered
    /// with, keeping the context itself application-agnostic.
    pub extensions: Option<&'a mut (dyn std::any::Any + Send)>,
}

impl<'a> ToolContext<'a> {
    /// Downcast the application-specific extensions to a concrete type.
    pub fn extension<T: 'static>(&self) -> Option<&T> {
        self.extensions
            .as_deref()
            .and_then(|ext| ext.downcast_ref::<T>())
    }

    /// Downcast the application-specific extensions to a concrete type, mutably.
    pub fn extension_mut<T: 'static>(&mut self) -> Option<&mut T> {
        self.extensions
            .as_deref_mut()
            .and_then(|ext| ext.downcast_mut::<T>())
    }

    /// Ask for an escalation a tool needs beyond the call itself (e.g.
    /// reading outside the project). The tier may grant it without asking
    /// (see [`crate::PermissionTier::grants_escalation`]); otherwise the
    /// question goes to the mediator. An "always (session)" answer is
    /// remembered under `grant_key`, so later requests pass without asking.
    ///
    /// Returns whether the escalation was granted, or an error when this
    /// frontend cannot ask the user. `&mut` for `Send`: the context is not
    /// `Sync`.
    pub async fn request_escalation(
        &mut self,
        grant_key: &str,
        tool_name: &str,
        reason: PermissionRequestReason<'_>,
    ) -> Result<bool> {
        if self
            .permissions
            .is_some_and(|p| p.tier.grants_escalation(&reason))
        {
            return Ok(true);
        }
        // One question at a time per session; the grant is checked after
        // waiting, since the question before may have granted it.
        let _turn = match self.permissions {
            Some(permissions) => Some(permissions.escalation_turn().await),
            None => None,
        };
        if self.permissions.is_some_and(|p| p.is_granted(grant_key)) {
            return Ok(true);
        }
        let handler = self
            .permission_handler
            .ok_or_else(|| anyhow!("This frontend cannot ask the user for permission"))?;
        let decision = handler
            .request_permission(PermissionRequest {
                tool_id: self.tool_id.as_deref(),
                tool_name,
                reason,
            })
            .await?;
        Ok(match decision {
            PermissionDecision::Denied => false,
            PermissionDecision::GrantedOnce => true,
            PermissionDecision::GrantedSession | PermissionDecision::GrantedPersistent => {
                if let Some(permissions) = self.permissions {
                    permissions.grant(grant_key);
                }
                true
            }
        })
    }
}

/// Core trait for tools, defining the execution interface
#[async_trait::async_trait]
pub trait Tool: Send + Sync + 'static {
    /// Input type for this tool, must be deserializable from JSON
    type Input: DeserializeOwned + Serialize + Send;

    /// Output type for this tool, must implement Render, ToolResult and Serialize/Deserialize
    type Output: Render + ToolResult + Serialize + for<'de> Deserialize<'de> + Send + Sync;

    /// Get the metadata for this tool
    fn spec(&self) -> ToolSpec;

    /// Execute the tool with the given context and input
    /// The input may be modified during execution (e.g., for format-on-save)
    async fn execute<'a>(
        &self,
        context: &mut ToolContext<'a>,
        input: &mut Self::Input,
    ) -> Result<Self::Output>;

    /// Deserialize a JSON value into this tool's output type
    fn deserialize_output(&self, json: serde_json::Value) -> Result<Self::Output> {
        serde_json::from_value(json).map_err(|e| anyhow!("Failed to deserialize output: {e}"))
    }
}

#[cfg(test)]
mod escalation_tests {
    use super::*;
    use crate::permissions::FileAccess;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// Answers "always (session)" after giving other tasks a chance to run,
    /// counting the questions.
    struct SlowSessionGrant {
        asked: AtomicUsize,
    }

    #[async_trait::async_trait]
    impl PermissionMediator for SlowSessionGrant {
        async fn request_permission(
            &self,
            _request: PermissionRequest<'_>,
        ) -> Result<PermissionDecision> {
            self.asked.fetch_add(1, Ordering::SeqCst);
            for _ in 0..10 {
                tokio::task::yield_now().await;
            }
            Ok(PermissionDecision::GrantedSession)
        }
    }

    #[tokio::test]
    async fn parallel_escalations_ask_once_when_the_first_answer_grants_the_session() {
        let executor = command_executor::DefaultCommandExecutor;
        let mediator = SlowSessionGrant {
            asked: AtomicUsize::new(0),
        };
        let permissions = ToolPermissions::new(crate::PermissionTier::AllTools);
        let paths = [PathBuf::from("/elsewhere")];
        let context = || ToolContext {
            command_executor: &executor,
            tool_id: None,
            session_id: None,
            permission_handler: Some(&mediator),
            permissions: Some(&permissions),
            extensions: None,
        };
        let reason = || PermissionRequestReason::OutsideProject {
            access: FileAccess::Read,
            paths: &paths,
        };
        let (mut first, mut second) = (context(), context());

        let (a, b) = tokio::join!(
            first.request_escalation("key", "tool", reason()),
            second.request_escalation("key", "tool", reason()),
        );

        assert!(a.unwrap() && b.unwrap());
        assert_eq!(mediator.asked.load(Ordering::SeqCst), 1);
    }
    #[tokio::test]
    async fn bypass_grants_escalations_without_asking() {
        let executor = command_executor::DefaultCommandExecutor;
        let mediator = SlowSessionGrant {
            asked: AtomicUsize::new(0),
        };
        let permissions = ToolPermissions::new(crate::PermissionTier::BypassAll);
        let paths = [PathBuf::from("/elsewhere")];
        let mut context = ToolContext {
            command_executor: &executor,
            tool_id: None,
            session_id: None,
            permission_handler: Some(&mediator),
            permissions: Some(&permissions),
            extensions: None,
        };
        let granted = context
            .request_escalation(
                "key",
                "tool",
                PermissionRequestReason::OutsideProject {
                    access: FileAccess::Write,
                    paths: &paths,
                },
            )
            .await
            .unwrap();
        assert!(granted);
        assert_eq!(mediator.asked.load(Ordering::SeqCst), 0);
    }
}
