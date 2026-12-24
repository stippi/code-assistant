use crate::persistence::{BranchInfo, ChatMetadata, DraftAttachment, NodeId};
use crate::session::instance::SessionActivityState;
use crate::tools::core::ImageData;
use crate::types::PlanState;
use crate::ui::{DisplayFragment, ToolStatus};
use sandbox::SandboxPolicy;
use std::path::PathBuf;

/// Role of a message in the conversation.
#[derive(Debug, Clone, PartialEq)]
pub enum MessageRole {
    User,
    Assistant,
    /// System-level messages (e.g. compaction dividers) that have no author header
    System,
}

/// Data for a complete message with its display fragments
#[derive(Debug, Clone)]
pub struct MessageData {
    pub role: MessageRole,
    pub fragments: Vec<DisplayFragment>,
    /// Optional node ID for branching support
    pub node_id: Option<NodeId>,
    /// Optional branch info if this message is part of a branch
    pub branch_info: Option<BranchInfo>,
}

/// Tool execution result data for UI updates
#[derive(Debug, Clone)]
pub struct ToolResultData {
    pub tool_id: String,
    pub status: ToolStatus,
    pub message: Option<String>,
    pub output: Option<String>,
    /// Styled terminal output with ANSI color information preserved.
    pub styled_output: Option<Vec<terminal_output::StyledLine>>,
    /// Duration of the tool execution in seconds, computed from persisted ContentBlock timestamps.
    pub duration_seconds: Option<f64>,
    /// Image data from tools that produce visual output (e.g. view_images).
    pub images: Vec<ImageData>,
    /// The result is complete except for `output`, `styled_output` and
    /// `images`, which are left out because reading it is expensive (it is
    /// stored outside the session record). `SessionService::load_tool_outputs`
    /// returns it complete.
    pub output_deferred: bool,
}

impl UiEvent {
    /// Translate an agent-loop event into the application's event vocabulary.
    ///
    /// `session_id` scopes the events that address a specific session; events
    /// that need it are dropped (`None`) when it is absent, matching the
    /// loop's previous behavior of skipping those updates for anonymous
    /// agents (e.g. sub-agents).
    pub fn from_agent(
        event: agent_core::ui::AgentUiEvent,
        session_id: Option<&str>,
    ) -> Option<UiEvent> {
        use agent_core::ui::{AgentActivity, AgentUiEvent};

        Some(match event {
            AgentUiEvent::UserInputAppended { content, node_id } => UiEvent::DisplayUserInput {
                content,
                attachments: Vec::new(),
                node_id,
            },
            AgentUiEvent::StreamingStarted {
                request_id,
                node_id,
            } => UiEvent::StreamingStarted {
                request_id,
                node_id,
            },
            AgentUiEvent::StreamingStopped {
                request_id,
                cancelled,
                error,
            } => UiEvent::StreamingStopped {
                id: request_id,
                cancelled,
                error,
            },
            AgentUiEvent::RollbackStreaming { request_id } => {
                UiEvent::RollbackStreaming { id: request_id }
            }
            AgentUiEvent::UpdateToolParameter {
                tool_id,
                name,
                value,
                replace,
            } => UiEvent::UpdateToolParameter {
                tool_id,
                name,
                value,
                replace,
            },
            AgentUiEvent::UpdateToolStatus {
                tool_id,
                status,
                message,
                output,
                duration_seconds,
                images,
            } => UiEvent::UpdateToolStatus {
                tool_id,
                status,
                message,
                output,
                styled_output: None,
                duration_seconds,
                images,
            },
            AgentUiEvent::ShowTransientStatus { message } => {
                UiEvent::ShowTransientStatus { message }
            }
            AgentUiEvent::AnswerCutOff { message } => UiEvent::AnswerCutOff { message },
            AgentUiEvent::ActivityChanged { activity } => UiEvent::UpdateSessionActivityState {
                session_id: session_id?.to_string(),
                activity_state: match activity {
                    AgentActivity::Running => SessionActivityState::AgentRunning,
                    AgentActivity::WaitingForResponse => SessionActivityState::WaitingForResponse,
                },
            },
        })
    }
}

/// One MCP server offered to a session, with whether it is currently enabled
/// for that session. Carried by [`UiEvent::UpdateMcpServers`].
#[derive(Debug, Clone, PartialEq)]
pub struct McpServerToggle {
    /// The server's configuration name (its key in `mcp-servers.json` or the
    /// project's `.mcp.json`).
    pub name: String,
    /// Whether the server's tools are offered to this session (i.e. it is not
    /// in the session's disabled set).
    pub enabled: bool,
}

/// How an MCP server's connection is doing, process-wide (servers are shared
/// between sessions). Carried by [`UiEvent::McpServerStatusChanged`]; a
/// server without an entry is not connected (not used by any run yet).
#[derive(Debug, Clone, PartialEq)]
pub enum McpServerHealth {
    /// Launching or (re)connecting.
    Connecting,
    /// Connected, contributing this many tools.
    Connected { tools: usize },
    /// Could not connect, could not list its tools, or the connection died.
    Failed { error: String },
    /// The server demands an OAuth login the app does not hold (never logged
    /// in, or the login expired); see `SessionService::login_mcp_server`.
    NeedsLogin,
}

/// One built-in tool group offered to a session, with whether it is currently
/// on for that session. Carried by [`UiEvent::UpdateBuiltinTools`].
#[derive(Debug, Clone, PartialEq)]
pub struct BuiltinToolToggle {
    /// The group's id (see [`crate::tools::builtin_selection::GROUPS`]).
    pub id: String,
    /// Display name, e.g. "Browser".
    pub label: String,
    /// Whether the group's tools are offered to this session.
    pub enabled: bool,
}

/// Events for UI updates from the agent thread
#[derive(Debug, Clone)]
pub enum UiEvent {
    /// The session's browsers changed: one opened or closed, a tab
    /// navigated, finished loading or changed hands. Metadata only; frames go
    /// through a [`crate::session::browsers::BrowserView`].
    BrowsersChanged {
        browsers: Vec<crate::session::browsers::BrowserEntry>,
    },
    /// Display user input message with optional attachments
    DisplayUserInput {
        content: String,
        attachments: Vec<DraftAttachment>,
        /// Node ID for this message (for edit button support)
        node_id: Option<NodeId>,
    },
    /// Display a system-generated compaction divider message
    DisplayContextDivider {
        boundary: agent_core::ui::ContextBoundary,
        summary: String,
    },
    /// Append to the last text block
    AppendToTextBlock { content: String },
    /// Append to the last thinking block
    AppendToThinkingBlock { content: String },
    /// Start a tool invocation
    StartTool { name: String, id: String },
    /// Add or update a tool parameter.
    ///
    /// When `replace` is `false` (the default for streaming), the value is
    /// **appended** to any existing parameter with the same name.
    /// When `replace` is `true` (used by post-execution format-on-save updates),
    /// the value **replaces** the existing parameter value entirely.
    UpdateToolParameter {
        tool_id: String,
        name: String,
        value: String,
        /// If true, replace the parameter value instead of appending.
        replace: bool,
    },
    /// Update a tool status
    UpdateToolStatus {
        tool_id: String,
        status: ToolStatus,
        message: Option<String>,
        output: Option<String>,
        /// Styled terminal output with ANSI color information preserved.
        styled_output: Option<Vec<terminal_output::StyledLine>>,
        /// Execution duration in seconds, set from ContentBlock timestamps on completion.
        duration_seconds: Option<f64>,
        /// Image data from tools that produce visual output (e.g. view_images).
        images: Vec<ImageData>,
    },
    /// End a tool invocation
    EndTool { id: String },
    /// A hidden tool completed - UI may need paragraph break before next text
    HiddenToolCompleted,
    /// Add an image to the message
    AddImage { media_type: String, data: String },
    /// Append streaming tool output
    AppendToolOutput { tool_id: String, chunk: String },
    /// A backend terminal was attached for a tool (`execute_command`),
    /// possibly before any output exists. Frontends with a terminal
    /// emulator create the tool card's display terminal on this signal so
    /// the card shows a running terminal (and its stop button) even for
    /// commands that stay silent.
    AttachToolTerminal { tool_id: String },
    /// Append raw terminal output (ANSI escapes included) for frontends
    /// that render it in a terminal emulator
    AppendToolTerminalOutput { tool_id: String, bytes: Vec<u8> },
    /// The process backing a tool's terminal exited; mark the display-only
    /// terminal finished so the card stops showing the running spinner.
    SetToolTerminalExited {
        tool_id: String,
        exit_code: Option<i32>,
    },
    /// Update the session plan display
    UpdatePlan { plan: PlanState },
    /// Set all messages at once (for session loading, clears existing)
    SetMessages {
        messages: Vec<MessageData>,
        session_id: Option<String>,
        tool_results: Vec<ToolResultData>,
    },
    /// Streaming started for a request.
    /// The `node_id` is pre-allocated so the UI container is tagged from the start
    /// with the same ID that will be used when the message is persisted.
    StreamingStarted { request_id: u64, node_id: NodeId },
    /// Streaming stopped for a request
    StreamingStopped {
        id: u64,
        cancelled: bool,
        error: Option<String>,
    },
    /// Rollback all UI content produced by a failed streaming request.
    /// Sent before a retry so that UIs can discard the partial output.
    RollbackStreaming { id: u64 },
    /// Refresh the chat list from session manager
    RefreshChatList,
    /// Update the chat list display
    UpdateChatList { sessions: Vec<ChatMetadata> },
    /// Clear all messages
    ClearMessages,
    /// Update metadata for a single session without refreshing the entire list
    UpdateSessionMetadata { metadata: ChatMetadata },
    /// Outputs a frontend asked for with `SessionService::load_tool_outputs`
    /// arrived: complete results for tool blocks shown with
    /// [`ToolResultData::output_deferred`]. Not new content, so no reason to
    /// scroll; tool IDs are only unique per session.
    ToolOutputsLoaded {
        session_id: String,
        results: Vec<ToolResultData>,
    },
    /// A session's lifecycle record changed (visited, settled, un-settled).
    /// Relevant for every view's sidebar, not only the session's own.
    UpdateSessionLifecycle {
        session_id: String,
        lifecycle: crate::session::lifecycle::SessionLifecycle,
    },
    /// Update activity state for a single session
    UpdateSessionActivityState {
        session_id: String,
        activity_state: SessionActivityState,
    },
    /// The wakeups still to fire in a session changed (soonest first).
    /// Relevant for every view's sidebar, not only the session's own.
    UpdateArmedWakeups {
        session_id: String,
        wakeups: Vec<crate::session::wakeup::ArmedWakeupInfo>,
    },
    /// The monitors running in a session changed (oldest first). Relevant
    /// for every view's sidebar, not only the session's own.
    UpdateActiveMonitors {
        session_id: String,
        monitors: Vec<crate::session::monitor::ActiveMonitorInfo>,
    },
    /// A command the agent suggested (`suggest_command`, tool call `tool_id`)
    /// ran in the user's terminal and finished. Session-scoped.
    SuggestedCommandFinished {
        tool_id: String,
        exit_code: Option<i32>,
    },
    /// The sub-agents running in a session changed (oldest first),
    /// foreground and background ones.
    UpdateRunningSubAgents {
        session_id: String,
        agents: Vec<crate::agent::sub_agent::RunningSubAgentInfo>,
    },
    /// Update pending message display
    UpdatePendingMessage { message: Option<String> },
    /// Display an error message to the user
    DisplayError { message: String },
    /// The turn ended with an answer cut off at a token limit: tell the user
    /// why it stops where it does. Not an error, the session stays idle.
    AnswerCutOff { message: String },
    /// Clear the current error display
    ClearError,
    /// Show a brief, auto-dismissing status notification (e.g. "Stream interrupted — retrying")
    ShowTransientStatus { message: String },
    /// Clear the transient status notification (sent by the auto-dismiss timer)
    ClearTransientStatus,
    /// Start a new reasoning summary item
    StartReasoningSummaryItem,
    /// Append delta content to the current reasoning summary item
    AppendReasoningSummaryDelta { delta: String },
    /// Complete reasoning block
    CompleteReasoning,
    /// Update the current model selection in the UI
    UpdateCurrentModel { model_name: String },
    /// Update the reasoning effort levels and selection for the session's model
    UpdateEffort {
        choice: crate::session::effort::EffortChoice,
    },
    /// Update the models that may be selected for the active session.
    UpdateAllowedModels { models: Vec<String> },
    /// Update the current sandbox selection in the UI
    UpdateSandboxPolicy { policy: SandboxPolicy },
    /// Update the current permission tier selection in the UI
    UpdatePermissionTier {
        tier: tools_core::permissions::PermissionTier,
    },
    /// Update the MCP servers available to the active session and whether each
    /// is currently enabled for it (see [`McpServerToggle`]).
    UpdateMcpServers { servers: Vec<McpServerToggle> },
    /// App-scoped: the connection state of every MCP server, by config name
    /// (see [`McpServerHealth`]). When a project's server shares a global
    /// server's name, the one whose state changed last is reported.
    McpServerStatusChanged {
        statuses: std::collections::BTreeMap<String, McpServerHealth>,
    },
    /// App-scoped: the MCP servers whose expired login waits for the user's
    /// go-ahead before the browser opens, in the order they asked (empty when
    /// none waits). Answered via `SessionService::answer_mcp_login`.
    McpLoginsRequested { servers: Vec<String> },
    /// Update the built-in tool groups available to the active session and
    /// whether each is currently on for it (see [`BuiltinToolToggle`]).
    UpdateBuiltinTools { groups: Vec<BuiltinToolToggle> },
    /// The agent asks the user for permission to run a tool. Answered via
    /// `SessionService::respond_permission`; a
    /// [`UiEvent::ToolPermissionRequestResolved`] follows once settled.
    RequestToolPermission {
        request: crate::session::permissions::ToolPermissionRequestData,
    },
    /// A permission request was settled (answered, or dropped by a stop
    /// request); open prompts for it should dismiss.
    ToolPermissionRequestResolved { request_id: String },
    /// The agent asks the user multiple-choice questions (`ask_question`).
    /// Answered via `SessionService::answer_questions`; a
    /// [`UiEvent::UserQuestionsResolved`] follows once settled.
    RequestUserQuestions {
        request: crate::session::questions::UserQuestionRequest,
    },
    /// A question request was settled (answered, declined, or dropped by a
    /// stop request); an open prompt for it should dismiss.
    UserQuestionsResolved { request_id: String },
    /// `/new` or `/handoff` asks where the new context continues. Answered
    /// via `SessionService::respond_new_context_target`; a
    /// [`UiEvent::NewContextTargetResolved`] follows once settled.
    RequestNewContextTarget {
        request: crate::session::new_context::NewContextTargetRequest,
    },
    /// The target question was settled (answered, or dropped by a stop
    /// request); an open prompt for it should dismiss.
    NewContextTargetResolved { request_id: String },
    /// The session's work continues in the new session `to` (`/new`,
    /// `/handoff`); a frontend viewing this session should switch to it.
    SessionHandedOff { to: String },
    /// A handoff prompt was prepared while the session was idle; a
    /// frontend puts `/new <prompt>` into the session's composer if it is
    /// empty.
    HandoffPrepared { prompt: String },
    /// A message the session did not act on goes back to its composer: a
    /// `/new` or `/handoff` that waited for a run that was stopped or
    /// failed. A frontend puts it in front of whatever the user has typed
    /// since, so nothing is lost.
    DraftReturned {
        text: String,
        attachments: Vec<DraftAttachment>,
    },

    /// Schedule a debounced save of the per-session UI state file.
    /// Sent after any mutation to the UI state (tool collapse toggle, plan
    /// toggle, etc.).  The handler cancels any pending save timer and starts
    /// a new one.
    PersistUiState,

    // === Session Branching Events ===
    /// The transcript was truncated for a message edit and the message
    /// content should be loaded into the input area. Emitted by the GPUI
    /// edit flow after `SessionService::start_message_edit`.
    MessageEditReady {
        /// The text content of the message
        content: String,
        /// Any attachments from the original message
        attachments: Vec<DraftAttachment>,
        /// The edited message and whether sending replaces it
        edit: crate::persistence::MessageEdit,
        /// Messages up to (but not including) the message being edited
        messages: Vec<MessageData>,
        /// Tool results for the truncated path
        tool_results: Vec<ToolResultData>,
    },
    /// Update the branch info for a specific message node
    /// Used when a new branch is created to update the UI for the parent message
    UpdateBranchInfo {
        /// The node ID whose branch info should be updated
        node_id: NodeId,
        /// The updated branch info (siblings at this branch point)
        branch_info: BranchInfo,
    },

    // === Cross-instance awareness ===
    /// Another process modified the session file on disk for the currently
    /// viewed session.  The UI should reload messages from persistence.
    RefreshCurrentSession { session_id: String },
    /// Append new messages to the current session display (incremental update).
    /// Used by the file watcher when an external agent appends messages.
    AppendMessages {
        messages: Vec<MessageData>,
        tool_results: Vec<ToolResultData>,
    },

    // === Resource Events (for tool operations) ===
    /// A file was loaded/read by a tool
    ResourceLoaded { project: String, path: PathBuf },
    /// A file was written/modified by a tool
    ResourceWritten { project: String, path: PathBuf },
    /// A directory was listed by a tool
    DirectoryListed { project: String, path: PathBuf },
    /// A file was deleted by a tool
    ResourceDeleted { project: String, path: PathBuf },

    // === Git Worktree Events ===
    /// Updated worktree/branch listing from the backend
    UpdateWorktreeData {
        worktrees: Vec<git::Worktree>,
        current_worktree_path: Option<PathBuf>,
        is_git_repo: bool,
    },

    // === Review Panel Events ===
    /// The Review panel's changed-files listing changed. Pure notification —
    /// the data itself is mirrored into the UI layer's state by the sender.
    UpdateReviewFiles,

    // === Configuration Events ===
    /// Configuration files (providers, model selection, ...) were changed on disk.
    /// The UI should reload model lists, settings sections, etc.
    ConfigChanged,

    // === Pull requests (app-scoped) ===
    /// A cached part of a pull request changed: a background refresh
    /// landed, or a write invalidated it. Views showing that pull request
    /// read the part again.
    PullRequestChanged {
        pr: github::PullRequestRef,
        part: crate::pull_requests::PullRequestPart,
    },
    /// The cached lists of a repository's pull requests changed; views
    /// listing them read again.
    PullRequestListChanged { repo: github::RepoRef },

    // === Voice mode (app-scoped) ===
    /// The voice agent's state changed.
    VoiceStatusChanged { status: crate::voice::VoiceStatus },
    /// A line of the voice conversation: something said, a tool call, or a
    /// notification delivered to the voice model.
    VoiceTranscript {
        entry: crate::voice::TranscriptEntry,
    },

    // === Self-update (app-scoped) ===
    /// The self-update's state changed (a check, download progress, an
    /// install).
    UpdateStateChanged { state: crate::updates::UpdateState },
}
