//! Provides code-assistant's [`ToolServices`] bundle to each tool
//! invocation. The plan state moves into the services for the duration of a
//! sequential invocation and is taken back afterwards; detached (parallel)
//! invocations run without plan access.

use crate::agent::SubAgentRunner;
use crate::config::ProjectManager;
use crate::plugins::AgentAppState;
use crate::session::monitor::SessionMonitors;
use crate::session::wakeup::SessionWakeups;
use crate::tools::ToolServices;
use crate::ui::UserInterface;
use agent_core::hooks::ToolServicesProvider;
use std::any::Any;
use std::sync::Arc;

pub struct CodeAssistantToolServices {
    pub project_manager: Arc<dyn ProjectManager>,
    pub ui: Arc<dyn UserInterface>,
    pub sub_agent_runner: Option<Arc<dyn SubAgentRunner>>,

    pub wakeups: Option<SessionWakeups>,
    pub monitors: Option<SessionMonitors>,
    pub pty_sessions: Option<Arc<pty_session::PtySessionManager>>,
    pub terminal_interrupts: Option<Arc<crate::tools::TerminalInterrupts>>,
    pub browser_sessions: Option<Arc<web::BrowserSessionManager>>,
    pub session_source: Option<Arc<dyn crate::session_query::SessionSource>>,
    pub mcp_resources: Option<Arc<mcp_client::McpResourceServers>>,
    pub seen_files: Arc<crate::tools::seen_files::SeenFiles>,
    pub output_spill: Option<Arc<crate::tools::output_spill::OutputSpill>>,
    pub sandbox_policy: Option<sandbox::SandboxPolicy>,
}

impl ToolServicesProvider for CodeAssistantToolServices {
    fn begin(&self, loop_ext: &mut (dyn Any + Send), _tool_id: &str) -> Box<dyn Any + Send> {
        let plan = std::mem::take(&mut AgentAppState::of(loop_ext).plan);
        Box::new(ToolServices {
            project_manager: self.project_manager.clone(),
            plan: Some(plan),
            ui: Some(self.ui.clone()),
            sub_agent_runner: self.sub_agent_runner.clone(),
            wakeups: self.wakeups.clone(),
            monitors: self.monitors.clone(),
            pty_sessions: self.pty_sessions.clone(),
            terminal_interrupts: self.terminal_interrupts.clone(),
            browser_sessions: self.browser_sessions.clone(),
            session_source: self.session_source.clone(),
            mcp_resources: self.mcp_resources.clone(),
            seen_files: self.seen_files.clone(),
            output_spill: self.output_spill.clone(),
            sandbox_policy: self.sandbox_policy.clone(),
        })
    }

    fn end(&self, loop_ext: &mut (dyn Any + Send), mut services: Box<dyn Any + Send>) {
        if let Some(services) = services.downcast_mut::<ToolServices>() {
            AgentAppState::of(loop_ext).plan = services.plan.take().unwrap_or_default();
        }
    }

    fn detached(&self, _tool_id: &str) -> Box<dyn Any + Send> {
        Box::new(ToolServices {
            project_manager: self.project_manager.clone(),
            plan: None, // No plan access in detached execution
            ui: Some(self.ui.clone()),

            sub_agent_runner: self.sub_agent_runner.clone(),
            wakeups: self.wakeups.clone(),
            monitors: self.monitors.clone(),
            pty_sessions: self.pty_sessions.clone(),
            terminal_interrupts: self.terminal_interrupts.clone(),
            browser_sessions: self.browser_sessions.clone(),
            session_source: self.session_source.clone(),
            mcp_resources: self.mcp_resources.clone(),
            seen_files: self.seen_files.clone(),
            output_spill: self.output_spill.clone(),
            sandbox_policy: self.sandbox_policy.clone(),
        })
    }
}
