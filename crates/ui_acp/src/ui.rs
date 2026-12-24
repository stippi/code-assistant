use agent_client_protocol::schema as acp;
use async_trait::async_trait;
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use tokio::sync::{mpsc, oneshot};

use serde_json::{Map as JsonMap, Value as JsonValue};

use crate::types::{fragment_to_content_block, map_tool_kind, map_tool_status};
use code_assistant_core::ui::{DisplayFragment, UIError, UiEvent, UserInterface};
use tools_core::ToolRegistry;

/// A queued ACP session notification together with an acknowledgement channel.
///
/// The application's notification-forwarding task reads from the receiver side
/// of this channel and forwards each notification to the client via
/// `ConnectionTo::send_notification`, then signals the ack so callers that need
/// ordering/backpressure (`send_session_update`) can await delivery.
pub type SessionUpdateMessage = (acp::SessionNotification, oneshot::Sender<()>);

/// Tracks the last type of content for paragraph breaks after hidden tools
#[derive(Debug, Clone, Copy, PartialEq)]
enum LastContentType {
    None,
    Text,
    Thinking,
}

/// UserInterface implementation that sends session/update notifications via ACP
pub struct ACPUserUI {
    session_id: acp::SessionId,
    session_update_tx: mpsc::UnboundedSender<SessionUpdateMessage>,
    // Track tool calls for status updates
    tool_calls: Arc<Mutex<HashMap<String, ToolCallState>>>,
    base_path: Option<PathBuf>,
    // Track if we should continue streaming (atomic for lock-free access from sync callbacks)
    should_continue: Arc<AtomicBool>,
    last_error: Arc<Mutex<Option<String>>>,
    /// The turn ended with an answer cut off at a token limit; the prompt
    /// then ends with `StopReason::MaxTokens`.
    answer_cut_off: Arc<AtomicBool>,
    // Track last content type for paragraph breaks after hidden tools
    last_content_type: Arc<Mutex<LastContentType>>,
    // Flag indicating a hidden tool completed and we may need a paragraph break
    needs_paragraph_break_after_hidden_tool: Arc<Mutex<bool>>,
    // Registry for tool title templates
    tool_registry: Arc<ToolRegistry>,
    /// Maximum context window (in tokens) for the active model, used to compute
    /// the `UsageUpdate` ratio reported to the client. `None` disables usage
    /// reporting for this UI instance.
    context_token_limit: Option<u64>,
    /// Dedup state so we don't spam the client with identical title/usage updates.
    last_reported_title: Arc<Mutex<Option<String>>>,
    last_reported_usage: Arc<Mutex<Option<(u64, u64)>>>,
}

#[derive(Default, Clone)]
struct ParameterValue {
    value: String,
}

impl ParameterValue {
    fn append(&mut self, chunk: &str) {
        self.value.push_str(chunk);
    }

    fn replace(&mut self, value: &str) {
        self.value.clear();
        self.value.push_str(value);
    }
}

struct ToolCallState {
    id: acp::ToolCallId,
    tool_name: Option<String>,
    title: Option<String>,
    kind: Option<acp::ToolKind>,
    status: acp::ToolCallStatus,
    parameters: BTreeMap<String, ParameterValue>,
    output_stream: Option<String>,
    final_output: Option<String>,
    status_message: Option<String>,
    terminal_id: Option<acp::TerminalId>,
}

impl ToolCallState {
    fn new(id: &str) -> Self {
        Self {
            id: acp::ToolCallId::new(id.to_string()),
            tool_name: None,
            title: None,
            kind: None,
            status: acp::ToolCallStatus::Pending,
            parameters: BTreeMap::new(),
            output_stream: None,
            final_output: None,
            status_message: None,
            terminal_id: None,
        }
    }

    fn set_tool_name(&mut self, name: &str) {
        self.tool_name = Some(name.to_string());
        self.title.get_or_insert_with(|| name.to_string());
        self.kind.get_or_insert_with(|| map_tool_kind(name));
    }

    fn kind(&self) -> acp::ToolKind {
        self.kind.unwrap_or(acp::ToolKind::Other)
    }

    fn status(&self) -> acp::ToolCallStatus {
        self.status
    }

    fn append_parameter(&mut self, name: &str, value: &str, registry: &ToolRegistry) {
        let entry = self.parameters.entry(name.to_string()).or_default();
        entry.append(value);

        // Update title if we have a template for this tool
        if let Some(tool_name) = &self.tool_name {
            let tool_name = tool_name.clone(); // Clone to avoid borrow issues
            self.update_title_from_template(&tool_name, registry);
        }
    }

    fn replace_parameter(&mut self, name: &str, value: &str, registry: &ToolRegistry) {
        let entry = self.parameters.entry(name.to_string()).or_default();
        entry.replace(value);
        if let Some(tool_name) = &self.tool_name {
            let tool_name = tool_name.clone();
            self.update_title_from_template(&tool_name, registry);
        }
    }

    fn update_title_from_template(&mut self, tool_name: &str, registry: &ToolRegistry) {
        // Convert parameters to HashMap<String, String> for shared title function
        let params: std::collections::HashMap<String, String> = self
            .parameters
            .iter()
            .map(|(k, v)| (k.clone(), v.value.clone()))
            .collect();

        if let Some(new_title) = tools_core::generate_tool_title(tool_name, &params, registry) {
            self.title = Some(new_title);
        }
    }

    fn update_status(
        &mut self,
        status: acp::ToolCallStatus,
        message: Option<String>,
        output: Option<String>,
    ) {
        self.status = status;
        if let Some(message) = message
            && !message.is_empty()
        {
            self.status_message = Some(message);
        }
        if let Some(output) = output {
            self.final_output = Some(output);
        }
    }

    fn ensure_completed(&mut self) {
        if matches!(
            self.status,
            acp::ToolCallStatus::Pending | acp::ToolCallStatus::InProgress
        ) {
            self.status = acp::ToolCallStatus::Completed;
        }
    }

    fn append_output_chunk(&mut self, chunk: &str) {
        if self.terminal_id.is_some() {
            return;
        }
        if chunk.is_empty() {
            return;
        }
        self.output_stream
            .get_or_insert_with(String::new)
            .push_str(chunk);
    }

    fn set_terminal(&mut self, terminal_id: &str) {
        if terminal_id.is_empty() {
            return;
        }

        self.terminal_id = Some(acp::TerminalId::new(terminal_id.to_string()));
    }

    fn raw_input(&self) -> Option<JsonValue> {
        if self.parameters.is_empty() {
            return None;
        }

        let mut map = JsonMap::new();
        for (key, value) in &self.parameters {
            map.insert(key.clone(), parse_parameter_value(&value.value));
        }
        Some(JsonValue::Object(map))
    }

    fn output_text(&self) -> Option<String> {
        if let Some(final_output) = &self.final_output {
            Some(final_output.clone())
        } else {
            self.output_stream.clone()
        }
    }

    fn raw_output(&self) -> Option<JsonValue> {
        self.output_text().map(JsonValue::String)
    }

    fn diff_content(&self, base_path: Option<&Path>) -> Option<acp::ToolCallContent> {
        let tool_name = self.tool_name.as_deref()?;
        if !matches!(tool_name, "edit" | "write_file" | "replace_in_file") {
            return None;
        }

        let path = self.parameters.get("path")?.value.trim();
        if path.is_empty() {
            return None;
        }

        let (new_text, old_text) = match tool_name {
            "edit" => {
                let new_text = self.parameters.get("new_text")?.value.clone();
                let old_text = self.parameters.get("old_text").map(|v| v.value.clone());
                (new_text, old_text)
            }
            "write_file" => {
                let new_text = self.parameters.get("content")?.value.clone();
                // Extract original_content from the render_for_ui() JSON output
                let old_text = self.final_output.as_ref().and_then(|output| {
                    serde_json::from_str::<serde_json::Value>(output)
                        .ok()?
                        .get("original_content")?
                        .as_str()
                        .map(|s| s.to_string())
                });
                (new_text, old_text)
            }
            "replace_in_file" => {
                let diff_param = self.parameters.get("diff")?.value.clone();
                // Try to parse the search/replace blocks. If there's exactly one,
                // use its search/replace as old_text/new_text for a proper diff.
                match code_assistant_core::tools::parse_search_replace_blocks(&diff_param) {
                    Ok(replacements) if replacements.len() == 1 => {
                        let r = &replacements[0];
                        (r.replace.clone(), Some(r.search.clone()))
                    }
                    _ => {
                        // Multiple blocks or parse failure: fall back to showing
                        // the raw diff parameter as new_text.
                        (diff_param, None)
                    }
                }
            }
            _ => return None,
        };

        let diff = acp::Diff::new(resolve_path(path, base_path), new_text).old_text(old_text);

        Some(acp::ToolCallContent::Diff(diff))
    }

    /// Deletion diffs (old content -> empty) for `delete_files`, parsed from
    /// the `deleted_contents` JSON emitted by the tool's `render_for_ui()`.
    fn delete_diffs(&self, base_path: Option<&Path>) -> Option<Vec<acp::ToolCallContent>> {
        if self.tool_name.as_deref() != Some("delete_files") {
            return None;
        }
        let output = self.final_output.as_ref()?;
        let parsed = serde_json::from_str::<serde_json::Value>(output).ok()?;
        let contents = parsed.get("deleted_contents")?.as_array()?;

        let diffs: Vec<acp::ToolCallContent> = contents
            .iter()
            .filter_map(|entry| {
                let path = entry.get("path")?.as_str()?;
                let content = entry.get("content")?.as_str()?;
                let diff = acp::Diff::new(resolve_path(path, base_path), String::new())
                    .old_text(Some(content.to_string()));
                Some(acp::ToolCallContent::Diff(diff))
            })
            .collect();

        (!diffs.is_empty()).then_some(diffs)
    }

    fn build_content(&self, base_path: Option<&Path>) -> Option<Vec<acp::ToolCallContent>> {
        let mut content = Vec::new();
        let is_failed = matches!(self.status, acp::ToolCallStatus::Failed);

        // Always add terminal content first if present
        if let Some(terminal_id) = &self.terminal_id {
            content.push(acp::ToolCallContent::Terminal(acp::Terminal::new(
                terminal_id.clone(),
            )));
        }

        // For file modification tools (edit, write_file, replace_in_file), use diff content
        if let Some(diff_content) = self.diff_content(base_path) {
            content.push(diff_content);
        } else if let Some(delete_diffs) = self.delete_diffs(base_path) {
            content.extend(delete_diffs);
        } else if self.terminal_id.is_some() && !self.parameters.is_empty() {
            // For terminal tools, show parameters (like the command being run)
            let mut lines = Vec::new();
            for (name, value) in &self.parameters {
                lines.push(format!("{name}: {}", value.value));
            }
            content.push(text_content(lines.join("\n")));
        } else {
            // For all other tools, put the full output as the primary content
            if let Some(output) = self.output_text()
                && !output.is_empty()
            {
                // For spawn_agent, try to render as markdown
                if self.tool_name.as_deref() == Some("spawn_agent") {
                    if let Some(markdown) = render_sub_agent_output_as_markdown(&output) {
                        content.push(text_content(markdown));
                    } else {
                        content.push(text_content(output));
                    }
                } else if self.tool_name.as_deref() == Some("schedule_wakeup") {
                    content.push(text_content(
                        render_wakeup_output(&output).unwrap_or(output),
                    ));
                } else {
                    content.push(text_content(output));
                }
            }
        }

        // Add error messages for failed tools
        if is_failed
            && let Some(message) = &self.status_message
            && !message.is_empty()
        {
            // Only add status message if it's different from the output
            let should_add_status = self
                .output_text()
                .map(|output| message.trim() != output.trim())
                .unwrap_or(true);

            if should_add_status {
                content.push(text_content(message.clone()));
            }
        }

        if content.is_empty() {
            None
        } else {
            Some(content)
        }
    }

    fn build_locations(&self, base_path: Option<&Path>) -> Option<Vec<acp::ToolCallLocation>> {
        let path_value = self.parameters.get("path")?.value.trim();
        if path_value.is_empty() {
            return None;
        }

        let resolved = resolve_path(path_value, base_path);

        let line = self
            .parameters
            .get("line")
            .or_else(|| self.parameters.get("line_number"))
            .and_then(|value| value.value.trim().parse::<u32>().ok());

        Some(vec![acp::ToolCallLocation::new(resolved).line(line)])
    }

    /// `_meta` extension carrying data ACP has no field for, namespaced under
    /// "code-assistant" (consumed by our VS Code extension, e.g. for per-tool icons).
    fn meta(&self) -> Option<acp::Meta> {
        let tool_name = self.tool_name.as_ref()?;
        let mut extension = serde_json::Map::new();
        extension.insert("toolName".to_string(), JsonValue::String(tool_name.clone()));
        let mut meta = serde_json::Map::new();
        meta.insert("code-assistant".to_string(), JsonValue::Object(extension));
        Some(meta)
    }

    fn to_tool_call(&self, base_path: Option<&Path>) -> acp::ToolCall {
        let title = self
            .title
            .clone()
            .or_else(|| self.tool_name.clone())
            .unwrap_or_default();

        acp::ToolCall::new(self.id.clone(), title)
            .kind(self.kind())
            .status(self.status())
            .content(self.build_content(base_path).unwrap_or_default())
            .locations(self.build_locations(base_path).unwrap_or_default())
            .raw_input(self.raw_input())
            .raw_output(self.raw_output())
            .meta(self.meta())
    }

    fn to_update(&self, base_path: Option<&Path>) -> acp::ToolCallUpdate {
        let fields = acp::ToolCallUpdateFields::new()
            .kind(self.kind)
            .status(self.status())
            .title(self.title.clone())
            .content(self.build_content(base_path))
            .locations(self.build_locations(base_path))
            .raw_input(self.raw_input())
            .raw_output(self.raw_output());

        acp::ToolCallUpdate::new(self.id.clone(), fields).meta(self.meta())
    }
}

fn parse_parameter_value(raw: &str) -> JsonValue {
    if raw.is_empty() {
        return JsonValue::String(String::new());
    }

    let trimmed = raw.trim();
    if let Ok(value) = serde_json::from_str::<JsonValue>(trimmed) {
        return value;
    }

    JsonValue::String(raw.to_string())
}

fn text_content(text: String) -> acp::ToolCallContent {
    acp::ToolCallContent::Content(acp::Content::new(acp::ContentBlock::Text(
        acp::TextContent::new(text),
    )))
}

/// Render SubAgentOutput JSON as markdown for ACP display.
/// Returns None if the JSON is not valid SubAgentOutput.
/// `schedule_wakeup` reports its result as JSON for frontends; say it in words.
fn render_wakeup_output(json_str: &str) -> Option<String> {
    use code_assistant_core::tools::impls::wakeup::ScheduleWakeupOutput;
    let output = ScheduleWakeupOutput::from_ui_output(json_str)?;
    if let Some(schedule) = &output.schedule {
        let first = output.fires_at.map(|fires_at| {
            fires_at
                .with_timezone(&chrono::Local)
                .format("%Y-%m-%d %H:%M")
                .to_string()
        });
        return Some(match first {
            Some(first) => format!(
                "Recurring wakeup #{} armed ({}), first fires at {first}",
                output.wakeup_id, schedule.cron
            ),
            None => format!(
                "Recurring wakeup #{} armed ({})",
                output.wakeup_id, schedule.cron
            ),
        });
    }
    Some(match output.fires_at {
        Some(fires_at) => format!(
            "Wakeup #{} armed, fires at {}",
            output.wakeup_id,
            fires_at
                .with_timezone(&chrono::Local)
                .format("%Y-%m-%d %H:%M:%S")
        ),
        None => format!(
            "Wakeup #{} armed, fires in {}s",
            output.wakeup_id, output.delay_seconds
        ),
    })
}

fn render_sub_agent_output_as_markdown(json_str: &str) -> Option<String> {
    use code_assistant_core::agent::sub_agent::{SubAgentOutput, SubAgentToolStatus};

    let output: SubAgentOutput = serde_json::from_str(json_str).ok()?;

    let mut lines = Vec::new();
    // Render tool calls as a bullet list
    if !output.tools.is_empty() {
        for tool in &output.tools {
            // Use title if available, otherwise tool name
            let display_text = tool
                .title
                .as_ref()
                .filter(|t| !t.is_empty())
                .cloned()
                .or_else(|| tool.message.as_ref().filter(|m| !m.is_empty()).cloned())
                .unwrap_or_else(|| tool.name.replace('_', " "));

            let suffix = match tool.status {
                SubAgentToolStatus::Error => " (failed)",
                _ => "",
            };

            lines.push(format!("- {display_text}{suffix}"));
        }
    }

    // Render error if present
    if let Some(error) = &output.error {
        lines.push(format!("**Error:** {error}"));
    }

    // Render final response
    if let Some(response) = &output.response
        && !response.is_empty()
    {
        if !lines.is_empty() {
            lines.push(String::new()); // Blank line before response
        }
        lines.push(response.clone());
    }

    if lines.is_empty() {
        None
    } else {
        Some(lines.join("\n"))
    }
}

fn resolve_path(path: &str, base_path: Option<&Path>) -> PathBuf {
    let candidate = PathBuf::from(path);
    if candidate.is_absolute() {
        candidate
    } else if let Some(root) = base_path {
        root.join(candidate)
    } else {
        candidate
    }
}

impl ACPUserUI {
    pub fn new(
        session_id: acp::SessionId,
        session_update_tx: mpsc::UnboundedSender<SessionUpdateMessage>,
        base_path: Option<PathBuf>,
        tool_registry: Arc<ToolRegistry>,
        context_token_limit: Option<u64>,
    ) -> Self {
        Self {
            session_id,
            session_update_tx,
            tool_calls: Arc::new(Mutex::new(HashMap::new())),
            base_path,
            should_continue: Arc::new(AtomicBool::new(true)),
            last_error: Arc::new(Mutex::new(None)),
            answer_cut_off: Arc::new(AtomicBool::new(false)),
            last_content_type: Arc::new(Mutex::new(LastContentType::None)),
            needs_paragraph_break_after_hidden_tool: Arc::new(Mutex::new(false)),
            tool_registry,
            context_token_limit,
            last_reported_title: Arc::new(Mutex::new(None)),
            last_reported_usage: Arc::new(Mutex::new(None)),
        }
    }

    /// Signal that the operation should be cancelled
    /// This is called by the cancel() method to stop the prompt() loop
    pub fn signal_cancel(&self) {
        self.should_continue.store(false, Ordering::Relaxed);
    }

    pub(crate) fn content_chunk(content: acp::ContentBlock) -> acp::ContentChunk {
        acp::ContentChunk::new(content)
    }

    /// Send a session update notification
    async fn send_session_update(&self, update: acp::SessionUpdate) -> Result<(), UIError> {
        tracing::debug!("ACPUserUI: Sending session update: {:?}", update);
        let (tx, rx) = oneshot::channel();
        self.session_update_tx
            .send((
                acp::SessionNotification::new(self.session_id.clone(), update),
                tx,
            ))
            .map_err(|_| {
                tracing::error!("ACPUserUI: Channel closed when sending update");
                UIError::IOError(std::io::Error::other("Channel closed"))
            })?;

        // Wait for acknowledgment
        rx.await.map_err(|_| {
            tracing::error!("ACPUserUI: Failed to receive acknowledgment");
            UIError::IOError(std::io::Error::other("Failed to receive ack"))
        })?;

        tracing::debug!("ACPUserUI: Update sent and acknowledged");
        Ok(())
    }

    fn update_tool_call<F>(&self, tool_id: &str, updater: F) -> acp::ToolCallUpdate
    where
        F: FnOnce(&mut ToolCallState),
    {
        let tool_id = tool_id.to_string();
        let base_path = self.base_path.as_deref();

        {
            let mut tool_calls = self.tool_calls.lock().unwrap();
            let state = tool_calls
                .entry(tool_id.clone())
                .or_insert_with(|| ToolCallState::new(&tool_id));
            updater(state);
            state.to_update(base_path)
        }
    }

    fn get_tool_call<F>(&self, tool_id: &str, mutator: F) -> acp::ToolCall
    where
        F: FnOnce(&mut ToolCallState),
    {
        let tool_id = tool_id.to_string();
        let base_path = self.base_path.as_deref();

        {
            let mut tool_calls = self.tool_calls.lock().unwrap();
            let state = tool_calls
                .entry(tool_id.clone())
                .or_insert_with(|| ToolCallState::new(&tool_id));
            mutator(state);
            state.to_tool_call(base_path)
        }
    }

    pub(crate) fn queue_session_update(&self, update: acp::SessionUpdate) {
        let (ack_tx, _ack_rx) = oneshot::channel();
        let notification = acp::SessionNotification::new(self.session_id.clone(), update);

        if let Err(e) = self.session_update_tx.send((notification, ack_tx)) {
            tracing::error!("ACPUserUI: Failed to send queued update: {:?}", e);
        } else {
            tracing::trace!("ACPUserUI: Queued session update");
        }
    }

    /// Emit a `SessionInfoUpdate` (title) and `UsageUpdate` (context window
    /// occupancy) derived from the latest session metadata. Deduplicates so we
    /// only send when values actually change.
    fn report_session_metadata(&self, metadata: &code_assistant_core::persistence::ChatMetadata) {
        // Title -> SessionInfoUpdate
        let title = metadata.name.trim();
        if !title.is_empty() {
            let mut last = self.last_reported_title.lock().unwrap();
            if last.as_deref() != Some(title) {
                *last = Some(title.to_string());
                drop(last);
                let info = acp::SessionInfoUpdate::new().title(title.to_string());
                self.queue_session_update(acp::SessionUpdate::SessionInfoUpdate(info));
            }
        }

        // Context window usage -> UsageUpdate
        if let Some(limit) = self.context_token_limit.filter(|l| *l > 0) {
            // All token categories of the last request occupy the context
            // window: input and cache-write tokens are both part of the prompt,
            // cache-read tokens were replayed from the cache into the prompt,
            // and the output tokens become part of the prompt on the next
            // request.
            let used = metadata.last_usage.input_tokens as u64
                + metadata.last_usage.cache_creation_input_tokens as u64
                + metadata.last_usage.cache_read_input_tokens as u64
                + metadata.last_usage.output_tokens as u64;
            if used > 0 {
                let mut last = self.last_reported_usage.lock().unwrap();
                if *last != Some((used, limit)) {
                    *last = Some((used, limit));
                    drop(last);
                    let usage = acp::UsageUpdate::new(used, limit);
                    self.queue_session_update(acp::SessionUpdate::UsageUpdate(usage));
                }
            }
        }
    }

    /// Check if we need a paragraph break after a hidden tool and emit it if so
    fn maybe_emit_paragraph_break(&self, current_type: LastContentType) -> Result<(), UIError> {
        let mut needs_break = self.needs_paragraph_break_after_hidden_tool.lock().unwrap();
        if !*needs_break {
            return Ok(());
        }

        // Reset the flag
        *needs_break = false;

        // Check if the content type matches the last one
        let last_type = *self.last_content_type.lock().unwrap();
        if last_type == current_type {
            // Same type as before the hidden tool - emit paragraph break
            let content = acp::ContentBlock::Text(acp::TextContent::new("\n\n"));
            let chunk = Self::content_chunk(content);

            // Use the appropriate update type based on content type
            let update = match current_type {
                LastContentType::Thinking => acp::SessionUpdate::AgentThoughtChunk(chunk),
                _ => acp::SessionUpdate::AgentMessageChunk(chunk),
            };
            self.queue_session_update(update);
        }

        Ok(())
    }

    pub fn tool_call_update(&self, tool_id: &str) -> Option<acp::ToolCallUpdate> {
        let base_path = self.base_path.as_deref();
        let tool_calls = self.tool_calls.lock().unwrap();
        tool_calls
            .get(tool_id)
            .map(|state| state.to_update(base_path))
    }

    /// Whether the turn ended with an answer cut off at a token limit, and
    /// forget it.
    pub fn take_answer_cut_off(&self) -> bool {
        self.answer_cut_off.swap(false, Ordering::SeqCst)
    }

    pub fn take_last_error(&self) -> Option<String> {
        self.last_error
            .lock()
            .ok()
            .and_then(|mut guard| guard.take())
    }
}

#[async_trait]
impl UserInterface for ACPUserUI {
    async fn send_event(&self, event: UiEvent) -> Result<(), UIError> {
        match event {
            UiEvent::DisplayUserInput {
                content,
                attachments,
                node_id: _, // ACP doesn't use node_id for branching
            } => {
                // Send user message content
                self.send_session_update(acp::SessionUpdate::UserMessageChunk(
                    Self::content_chunk(acp::ContentBlock::Text(acp::TextContent::new(content))),
                ))
                .await?;

                // Send attachments as additional content blocks
                for attachment in attachments {
                    #[allow(clippy::single_match)]
                    match attachment {
                        code_assistant_core::persistence::DraftAttachment::Image {
                            content,
                            mime_type,
                            ..
                        } => {
                            self.send_session_update(acp::SessionUpdate::UserMessageChunk(
                                Self::content_chunk(acp::ContentBlock::Image(
                                    acp::ImageContent::new(content, mime_type),
                                )),
                            ))
                            .await?;
                        }
                        _ => {} // Ignore other attachment types for now
                    }
                }
            }

            UiEvent::UpdateToolStatus {
                tool_id,
                status,
                message,
                output,
                ..
            } => {
                let tool_status = map_tool_status(status);
                let message_clone = message.clone();
                let output_clone = output.clone();
                let tool_call_update = self.update_tool_call(&tool_id, |state| {
                    state.update_status(tool_status, message_clone.clone(), output_clone.clone());
                });
                self.send_session_update(acp::SessionUpdate::ToolCallUpdate(tool_call_update))
                    .await?;
            }

            UiEvent::UpdatePlan { plan } => {
                let entries = plan
                    .entries
                    .into_iter()
                    .map(|entry| {
                        let priority = match entry.priority {
                            code_assistant_core::types::PlanItemPriority::High => {
                                acp::PlanEntryPriority::High
                            }
                            code_assistant_core::types::PlanItemPriority::Medium => {
                                acp::PlanEntryPriority::Medium
                            }
                            code_assistant_core::types::PlanItemPriority::Low => {
                                acp::PlanEntryPriority::Low
                            }
                        };
                        let status = match entry.status {
                            code_assistant_core::types::PlanItemStatus::Pending => {
                                acp::PlanEntryStatus::Pending
                            }
                            code_assistant_core::types::PlanItemStatus::InProgress => {
                                acp::PlanEntryStatus::InProgress
                            }
                            code_assistant_core::types::PlanItemStatus::Completed => {
                                acp::PlanEntryStatus::Completed
                            }
                        };
                        let meta = entry.meta.and_then(|v| v.as_object().cloned());
                        acp::PlanEntry::new(entry.content, priority, status).meta(meta)
                    })
                    .collect();

                let plan_meta = plan.meta.and_then(|v| v.as_object().cloned());
                let acp_plan = acp::Plan::new(entries).meta(plan_meta);

                self.send_session_update(acp::SessionUpdate::Plan(acp_plan))
                    .await?;
            }

            UiEvent::AppendToTextBlock { .. }
            | UiEvent::AppendToThinkingBlock { .. }
            | UiEvent::StartTool { .. } => {
                tracing::trace!(
                    "ACPUserUI: streaming event received via send_event; handled via display_fragment"
                );
            }

            UiEvent::UpdateToolParameter {
                tool_id,
                name,
                value,
                replace,
            } => {
                if tool_id.is_empty() {
                    tracing::warn!("ACPUserUI: UpdateToolParameter with empty tool_id");
                } else {
                    let name = name.clone();
                    let value = value.clone();

                    let registry = self.tool_registry.clone();
                    let tool_call_update = self.update_tool_call(&tool_id, |state| {
                        if replace {
                            state.replace_parameter(&name, &value, registry.as_ref());
                        } else {
                            // Streaming: append (ACP already handled this correctly
                            // via display_fragment, but for consistency handle it here too)
                            state.replace_parameter(&name, &value, registry.as_ref());
                        }
                    });
                    self.send_session_update(acp::SessionUpdate::ToolCallUpdate(tool_call_update))
                        .await?;
                }
            }
            UiEvent::EndTool { .. }
            | UiEvent::AddImage { .. }
            | UiEvent::AppendToolOutput { .. }
            | UiEvent::AttachToolTerminal { .. }
            | UiEvent::AppendToolTerminalOutput { .. }
            | UiEvent::SetToolTerminalExited { .. }
            | UiEvent::StartReasoningSummaryItem
            | UiEvent::AppendReasoningSummaryDelta { .. }
            | UiEvent::CompleteReasoning => {
                tracing::trace!(
                    "ACPUserUI: streaming event received via send_event; handled via display_fragment"
                );
            }

            // Resource events - could be used for "follow mode" in ACP
            UiEvent::ResourceLoaded { project, path } => {
                tracing::trace!(
                    "ACPUserUI: ResourceLoaded - project: {}, path: {}",
                    project,
                    path.display()
                );
            }
            UiEvent::ResourceWritten { project, path } => {
                tracing::trace!(
                    "ACPUserUI: ResourceWritten - project: {}, path: {}",
                    project,
                    path.display()
                );
            }
            UiEvent::DirectoryListed { project, path } => {
                tracing::trace!(
                    "ACPUserUI: DirectoryListed - project: {}, path: {}",
                    project,
                    path.display()
                );
            }
            UiEvent::ResourceDeleted { project, path } => {
                tracing::trace!(
                    "ACPUserUI: ResourceDeleted - project: {}, path: {}",
                    project,
                    path.display()
                );
            }

            // Session metadata: forward the (LLM-generated) session title and
            // the current context-window occupancy to the client.
            UiEvent::UpdateSessionMetadata { metadata } => {
                self.report_session_metadata(&metadata);
            }

            UiEvent::AppendMessages {
                messages,
                tool_results,
            } => {
                // Cross-instance awareness: replay new messages that another
                // code-assistant instance appended to the currently connected session.
                use code_assistant_core::ui::ui_events::MessageRole;

                for message_data in &messages {
                    match message_data.role {
                        MessageRole::User => {
                            for fragment in &message_data.fragments {
                                match fragment {
                                    DisplayFragment::PlainText(text) => {
                                        let content = acp::ContentBlock::Text(
                                            acp::TextContent::new(text.clone()),
                                        );
                                        let chunk = Self::content_chunk(content);
                                        self.queue_session_update(
                                            acp::SessionUpdate::UserMessageChunk(chunk),
                                        );
                                    }
                                    DisplayFragment::ContextDivider { .. } => {
                                        self.display_fragment(fragment)?;
                                    }
                                    _ => {}
                                }
                            }
                        }
                        MessageRole::Assistant => {
                            for fragment in &message_data.fragments {
                                self.display_fragment(fragment)?;
                            }
                        }
                        MessageRole::System => {
                            for fragment in &message_data.fragments {
                                self.display_fragment(fragment)?;
                            }
                        }
                    }
                }

                // Replay tool results as ToolCallUpdate with final status
                for tool_result in &tool_results {
                    let status = match tool_result.status {
                        code_assistant_core::ui::ToolStatus::Success => {
                            acp::ToolCallStatus::Completed
                        }
                        code_assistant_core::ui::ToolStatus::Error => acp::ToolCallStatus::Failed,
                        _ => acp::ToolCallStatus::InProgress,
                    };

                    let output_content: Vec<acp::ToolCallContent> = tool_result
                        .output
                        .as_ref()
                        .map(|o| {
                            vec![acp::ToolCallContent::Content(acp::Content::new(
                                acp::ContentBlock::Text(acp::TextContent::new(o.clone())),
                            ))]
                        })
                        .unwrap_or_default();

                    let mut update_fields = acp::ToolCallUpdateFields::new().status(status);
                    if !output_content.is_empty() {
                        update_fields = update_fields.content(output_content);
                    }

                    let tool_call_update = acp::ToolCallUpdate::new(
                        acp::ToolCallId::new(tool_result.tool_id.clone()),
                        update_fields,
                    );

                    self.queue_session_update(acp::SessionUpdate::ToolCallUpdate(tool_call_update));
                }
            }

            // Events that don't translate to ACP
            UiEvent::SetMessages { .. }
            | UiEvent::DisplayContextDivider { .. }
            | UiEvent::StreamingStarted { .. }
            | UiEvent::StreamingStopped { .. }
            | UiEvent::RefreshChatList
            | UiEvent::UpdateChatList { .. }
            | UiEvent::UpdateSessionLifecycle { .. }
            | UiEvent::ClearMessages
            | UiEvent::UpdateSessionActivityState { .. }
            | UiEvent::UpdateArmedWakeups { .. }
            | UiEvent::UpdateActiveMonitors { .. }
            | UiEvent::UpdateRunningSubAgents { .. }
            | UiEvent::UpdatePendingMessage { .. }
            | UiEvent::ClearError
            | UiEvent::UpdateCurrentModel { .. }
            | UiEvent::UpdateEffort { .. }
            | UiEvent::UpdateSandboxPolicy { .. }
            | UiEvent::UpdatePermissionTier { .. }
            | UiEvent::UpdateMcpServers { .. }
            | UiEvent::McpServerStatusChanged { .. }
            | UiEvent::McpLoginsRequested { .. }
            | UiEvent::UpdateBuiltinTools { .. }
            | UiEvent::BrowsersChanged { .. }
            // Permission prompts reach ACP clients through the protocol's
            // requestPermission RPC (AcpPermissionMediator), not the stream.
            | UiEvent::RequestToolPermission { .. }
            | UiEvent::ToolPermissionRequestResolved { .. }
            | UiEvent::RequestNewContextTarget { .. }
            | UiEvent::NewContextTargetResolved { .. }
            // ACP has no question RPC; `ask_question` fails with an error.
            | UiEvent::RequestUserQuestions { .. }
            | UiEvent::UserQuestionsResolved { .. }
            | UiEvent::SessionHandedOff { .. }
            | UiEvent::HandoffPrepared { .. }
            | UiEvent::DraftReturned { .. }
            | UiEvent::HiddenToolCompleted
            | UiEvent::MessageEditReady { .. }
            | UiEvent::UpdateBranchInfo { .. }
            | UiEvent::RollbackStreaming { .. }
            | UiEvent::ShowTransientStatus { .. }
            | UiEvent::ClearTransientStatus
            | UiEvent::RefreshCurrentSession { .. } => {
                // These are UI management events, not relevant for ACP
                // (RollbackStreaming: ACP cannot retract already-sent notifications)
            }

            UiEvent::AnswerCutOff { message } => {
                tracing::warn!("ACPUserUI: {message}");
                self.answer_cut_off.store(true, Ordering::SeqCst);
            }
            UiEvent::DisplayError { message } => {
                tracing::error!("ACPUserUI: Received DisplayError event: {}", message);
                if let Ok(mut last_error) = self.last_error.lock() {
                    *last_error = Some(message);
                }
            }
            UiEvent::UpdateWorktreeData { .. } => {
                // Worktree management not supported in ACP UI
            }
            UiEvent::UpdateReviewFiles => {
                // Review panel is GPUI-specific.
            }
            UiEvent::ToolOutputsLoaded { .. } => {
                // Deferred tool outputs are only asked for by GPUI.
            }
            UiEvent::UpdateAllowedModels { .. } => {
                // Model dropdown filtering is GPUI-specific.
            }
            UiEvent::PersistUiState => {
                // GPUI-specific, not applicable to ACP UI
            }
            UiEvent::ConfigChanged => {
                // Config file changes not relevant in ACP mode
            }
            UiEvent::VoiceStatusChanged { .. } | UiEvent::VoiceTranscript { .. } => {
                // Voice mode is GPUI-specific.
            }
            UiEvent::PullRequestChanged { .. } | UiEvent::PullRequestListChanged { .. } => {
                // The pull request view is GPUI-specific.
            }
            UiEvent::UpdateStateChanged { .. } => {
                // Only the GPUI app updates itself.
            }
        }
        Ok(())
    }

    fn display_fragment(&self, fragment: &DisplayFragment) -> Result<(), UIError> {
        match fragment {
            DisplayFragment::PlainText(text) => {
                // Check if we need a paragraph break after a hidden tool
                self.maybe_emit_paragraph_break(LastContentType::Text)?;

                // Track content type for future hidden tool events
                *self.last_content_type.lock().unwrap() = LastContentType::Text;

                let content = acp::ContentBlock::Text(acp::TextContent::new(text.clone()));
                let chunk = Self::content_chunk(content);
                self.queue_session_update(acp::SessionUpdate::AgentMessageChunk(chunk));
            }
            DisplayFragment::Image { .. } => {
                let content = fragment_to_content_block(fragment);
                let chunk = Self::content_chunk(content);
                self.queue_session_update(acp::SessionUpdate::AgentMessageChunk(chunk));
            }
            DisplayFragment::ContextDivider { .. } => {
                let content = fragment_to_content_block(fragment);
                let chunk = Self::content_chunk(content);
                self.queue_session_update(acp::SessionUpdate::AgentMessageChunk(chunk));
            }

            DisplayFragment::ThinkingText { text, .. } => {
                // Check if we need a paragraph break after a hidden tool
                self.maybe_emit_paragraph_break(LastContentType::Thinking)?;

                // Track content type for future hidden tool events
                *self.last_content_type.lock().unwrap() = LastContentType::Thinking;

                let content = acp::ContentBlock::Text(acp::TextContent::new(text.clone()));
                let chunk = Self::content_chunk(content);
                self.queue_session_update(acp::SessionUpdate::AgentThoughtChunk(chunk));
            }
            DisplayFragment::ToolName { name, id, .. } => {
                if id.is_empty() {
                    tracing::warn!(
                        "ACPUserUI: StreamingProcessor provided empty tool ID for tool '{}'",
                        name
                    );
                    return Err(UIError::IOError(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        format!("Empty tool ID for tool '{name}'"),
                    )));
                }

                let tool_call = self.get_tool_call(id, |state| {
                    state.set_tool_name(name);
                });

                self.queue_session_update(acp::SessionUpdate::ToolCall(tool_call));
            }
            DisplayFragment::ToolParameter {
                name,
                value,
                tool_id,
            } => {
                if tool_id.is_empty() {
                    tracing::warn!(
                        "ACPUserUI: StreamingProcessor provided empty tool ID for parameter '{}'",
                        name
                    );
                    return Err(UIError::IOError(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        format!("Empty tool ID for parameter '{name}'"),
                    )));
                }

                let name = name.clone();
                let value = value.clone();
                let registry = self.tool_registry.clone();
                let tool_call_update = self.update_tool_call(tool_id, |state| {
                    state.append_parameter(&name, &value, registry.as_ref());
                });

                self.queue_session_update(acp::SessionUpdate::ToolCallUpdate(tool_call_update));
            }
            DisplayFragment::ToolEnd { id } => {
                if id.is_empty() {
                    tracing::warn!(
                        "ACPUserUI: StreamingProcessor provided empty tool ID for ToolEnd"
                    );
                    return Err(UIError::IOError(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        "Empty tool ID for ToolEnd".to_string(),
                    )));
                }

                let tool_call_update = self.update_tool_call(id, |state| {
                    state.ensure_completed();
                });

                self.queue_session_update(acp::SessionUpdate::ToolCallUpdate(tool_call_update));
            }
            DisplayFragment::ToolOutput { tool_id, chunk } => {
                if tool_id.is_empty() {
                    tracing::warn!(
                        "ACPUserUI: StreamingProcessor provided empty tool ID for ToolOutput"
                    );
                    return Err(UIError::IOError(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        "Empty tool ID for ToolOutput".to_string(),
                    )));
                }

                let chunk = chunk.clone();
                let tool_call_update = self.update_tool_call(tool_id, |state| {
                    state.append_output_chunk(&chunk);
                });

                self.queue_session_update(acp::SessionUpdate::ToolCallUpdate(tool_call_update));
            }

            DisplayFragment::ToolTerminalOutput { .. } => {
                // Raw ANSI bytes are for frontends with a terminal
                // emulator; ACP clients get the plain ToolOutput chunks.
            }
            DisplayFragment::ToolTerminalExited { .. } => {
                // Terminal exit is for frontends with a display-only
                // terminal card; ACP clients track completion via ToolCall
                // status updates.
            }
            DisplayFragment::ToolTerminal {
                tool_id,
                terminal_id,
            } => {
                if tool_id.is_empty() || terminal_id.is_empty() {
                    tracing::warn!(
                        "ACPUserUI: ToolTerminal fragment missing tool_id or terminal_id"
                    );
                    return Err(UIError::IOError(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        "ToolTerminal fragment missing identifiers".to_string(),
                    )));
                }

                let terminal_id = terminal_id.clone();
                let tool_call_update = self.update_tool_call(tool_id, |state| {
                    state.set_terminal(&terminal_id);
                });

                self.queue_session_update(acp::SessionUpdate::ToolCallUpdate(tool_call_update));
            }

            DisplayFragment::ReasoningStarted
            | DisplayFragment::ReasoningSummaryStart
            | DisplayFragment::ReasoningComplete { .. } => {
                // No ACP representation needed
            }
            DisplayFragment::HiddenToolCompleted => {
                // Mark that a hidden tool completed - paragraph break may be needed before next text
                *self.needs_paragraph_break_after_hidden_tool.lock().unwrap() = true;
            }
            DisplayFragment::ReasoningSummaryDelta(delta) => {
                // Reasoning summaries are emitted as AgentThoughtChunk, same as ThinkingText
                self.queue_session_update(acp::SessionUpdate::AgentThoughtChunk(
                    Self::content_chunk(acp::ContentBlock::Text(acp::TextContent::new(
                        delta.clone(),
                    ))),
                ));
            }
        }
        Ok(())
    }

    fn should_streaming_continue(&self) -> bool {
        self.should_continue.load(Ordering::Relaxed)
    }

    fn notify_rate_limit(&self, _seconds_remaining: u64) {
        // Could send a custom meta field with rate limit info
    }

    fn clear_rate_limit(&self) {
        // No action needed
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use code_assistant_core::types::{PlanItem, PlanItemPriority, PlanItemStatus, PlanState};
    use serde_json::json;
    use tokio::sync::{mpsc, oneshot};

    fn create_ui() -> (
        ACPUserUI,
        mpsc::UnboundedReceiver<(acp::SessionNotification, oneshot::Sender<()>)>,
    ) {
        let (tx, rx) = mpsc::unbounded_channel();
        let ui = ACPUserUI::new(
            acp::SessionId::new("session-1"),
            tx,
            None,
            code_assistant_core::tools::test_registry(),
            None,
        );
        (ui, rx)
    }

    /// A turn that ended with a cut-off answer ends the prompt with
    /// `MaxTokens` instead of failing it.
    #[tokio::test]
    async fn an_answer_cut_off_is_remembered_once_and_is_no_error() {
        let (ui, _rx) = create_ui();
        ui.send_event(UiEvent::AnswerCutOff {
            message: "cut off".into(),
        })
        .await
        .unwrap();
        assert!(ui.take_last_error().is_none());
        assert!(ui.take_answer_cut_off());
        assert!(!ui.take_answer_cut_off());
    }

    #[test]
    fn tool_call_state_includes_terminal_content() {
        let mut state = ToolCallState::new("tool-1");
        state.set_tool_name("execute_command");
        state.append_parameter(
            "command",
            "npm test",
            &code_assistant_core::tools::test_registry(),
        );
        state.append_output_chunk("running…\n");

        state.set_terminal("term-123");
        let content = state
            .build_content(None)
            .expect("content should be emitted");

        assert!(matches!(
            content.first(),
            Some(acp::ToolCallContent::Terminal(terminal))
                if terminal.terminal_id.0.as_ref() == "term-123"
        ));

        assert!(content.iter().any(|item| matches!(
            item,
            acp::ToolCallContent::Content(content)
                if matches!(&content.content, acp::ContentBlock::Text(text_content)
                    if text_content.text.contains("command: npm test"))
        )));
    }

    #[test]
    fn tool_output_stops_streaming_after_terminal_attached() {
        let mut state = ToolCallState::new("tool-1");
        state.append_output_chunk("line one\n");
        assert_eq!(state.output_text().as_deref(), Some("line one\n"));

        state.set_terminal("term-123");
        state.append_output_chunk("line two\n");

        assert_eq!(state.output_text().as_deref(), Some("line one\n"));
    }

    #[test]
    fn tool_name_fragment_emits_tool_call_notification() {
        let (ui, mut rx) = create_ui();

        ui.display_fragment(&DisplayFragment::tool_name("execute_command", "tool-1"))
            .unwrap();

        let (notification, _ack) = rx.try_recv().expect("expected tool call notification");
        match notification.update {
            acp::SessionUpdate::ToolCall(call) => {
                assert_eq!(call.tool_call_id.0.as_ref(), "tool-1");
                assert_eq!(call.kind, acp::ToolKind::Execute);
                assert_eq!(call.title, "execute_command");
            }
            other => panic!("unexpected update: {other:?}"),
        }
    }

    #[test]
    fn tool_call_notifications_carry_tool_name_meta() {
        let (ui, mut rx) = create_ui();

        ui.display_fragment(&DisplayFragment::tool_name("execute_command", "tool-1"))
            .unwrap();

        let (notification, _ack) = rx.try_recv().expect("expected tool call notification");
        let meta = match notification.update {
            acp::SessionUpdate::ToolCall(call) => call.meta.expect("tool call should have meta"),
            other => panic!("unexpected update: {other:?}"),
        };
        assert_eq!(
            meta.get("code-assistant")
                .and_then(|value| value.get("toolName"))
                .and_then(|value| value.as_str()),
            Some("execute_command")
        );

        ui.display_fragment(&DisplayFragment::ToolOutput {
            tool_id: "tool-1".into(),
            chunk: "output".into(),
        })
        .unwrap();
        let (notification, _ack) = rx.try_recv().expect("expected tool call update");
        let meta = match notification.update {
            acp::SessionUpdate::ToolCallUpdate(update) => {
                update.meta.expect("tool call update should have meta")
            }
            other => panic!("unexpected update: {other:?}"),
        };
        assert_eq!(
            meta.get("code-assistant")
                .and_then(|value| value.get("toolName"))
                .and_then(|value| value.as_str()),
            Some("execute_command")
        );
    }

    #[test]
    fn tool_output_fragments_accumulate_raw_output() {
        let (ui, mut rx) = create_ui();

        ui.display_fragment(&DisplayFragment::tool_name("read_files", "tool-1"))
            .unwrap();
        rx.try_recv().unwrap(); // discard ToolCall notification

        ui.display_fragment(&DisplayFragment::ToolOutput {
            tool_id: "tool-1".into(),
            chunk: "part one".into(),
        })
        .unwrap();
        let (notification, _ack) = rx.try_recv().expect("first tool update");
        let update = match notification.update {
            acp::SessionUpdate::ToolCallUpdate(update) => update,
            other => panic!("unexpected update: {other:?}"),
        };
        assert_eq!(
            update
                .fields
                .raw_output
                .clone()
                .and_then(|value| value.as_str().map(str::to_owned)),
            Some("part one".to_string())
        );

        ui.display_fragment(&DisplayFragment::ToolOutput {
            tool_id: "tool-1".into(),
            chunk: "part two".into(),
        })
        .unwrap();
        let (notification, _ack) = rx.try_recv().expect("second tool update");
        let update = match notification.update {
            acp::SessionUpdate::ToolCallUpdate(update) => update,
            other => panic!("unexpected update: {other:?}"),
        };
        assert_eq!(
            update
                .fields
                .raw_output
                .and_then(|value| value.as_str().map(str::to_owned)),
            Some("part onepart two".to_string())
        );
    }

    #[tokio::test]
    async fn send_event_streams_user_message() {
        let (ui, mut rx) = create_ui();

        let send_future = ui.send_event(UiEvent::DisplayUserInput {
            content: "Hello".into(),
            attachments: vec![],
            node_id: None,
        });
        let receive_future = async {
            let (notification, ack) = rx.recv().await.expect("session update");
            ack.send(()).unwrap();
            notification
        };

        let (send_result, notification) = tokio::join!(send_future, receive_future);
        send_result.unwrap();

        match notification.update {
            acp::SessionUpdate::UserMessageChunk(chunk) => match chunk.content {
                acp::ContentBlock::Text(text) => assert_eq!(text.text, "Hello"),
                other => panic!("unexpected content: {other:?}"),
            },
            other => panic!("unexpected update: {other:?}"),
        }
    }

    #[test]
    fn tool_call_content_prioritizes_output_over_parameters() {
        let mut state = ToolCallState::new("tool-1");
        state.set_tool_name("read_files");
        state.append_parameter(
            "paths",
            "[\"file1.txt\", \"file2.txt\"]",
            &code_assistant_core::tools::test_registry(),
        );
        state.append_output_chunk("Successfully loaded the following file(s):\n");
        state.append_output_chunk(">>>>> FILE: file1.txt\nContent of file 1\n");
        state.append_output_chunk(">>>>> FILE: file2.txt\nContent of file 2\n");

        let content = state
            .build_content(None)
            .expect("content should be emitted");

        assert_eq!(content.len(), 1);
        match &content[0] {
            acp::ToolCallContent::Content(content) => {
                if let acp::ContentBlock::Text(text_content) = &content.content {
                    assert!(
                        text_content
                            .text
                            .contains("Successfully loaded the following file(s)")
                    );
                    assert!(text_content.text.contains("Content of file 1"));
                    assert!(text_content.text.contains("Content of file 2"));
                    assert!(
                        !text_content
                            .text
                            .contains("paths: [\"file1.txt\", \"file2.txt\"]")
                    );
                } else {
                    panic!("expected text content");
                }
            }
            other => panic!("expected text content, got {other:?}"),
        }
    }

    #[test]
    fn edit_tool_still_uses_diff_content() {
        let mut state = ToolCallState::new("tool-1");
        state.set_tool_name("edit");
        state.append_parameter(
            "path",
            "test.txt",
            &code_assistant_core::tools::test_registry(),
        );
        state.append_parameter(
            "old_text",
            "old content",
            &code_assistant_core::tools::test_registry(),
        );
        state.append_parameter(
            "new_text",
            "new content",
            &code_assistant_core::tools::test_registry(),
        );
        state.append_output_chunk("File edited successfully");

        let content = state
            .build_content(None)
            .expect("content should be emitted");

        assert_eq!(content.len(), 1);
        match &content[0] {
            acp::ToolCallContent::Diff(diff) => {
                assert_eq!(diff.path.to_string_lossy(), "test.txt");
                assert_eq!(diff.old_text.as_deref(), Some("old content"));
                assert_eq!(diff.new_text, "new content");
            }
            other => panic!("expected diff content, got {other:?}"),
        }
    }

    #[test]
    fn delete_files_tool_emits_deletion_diffs() {
        let mut state = ToolCallState::new("tool-1");
        state.set_tool_name("delete_files");
        state.append_parameter(
            "paths",
            r#"["a.txt", "b.txt"]"#,
            &code_assistant_core::tools::test_registry(),
        );
        state.update_status(
            acp::ToolCallStatus::Completed,
            None,
            Some(
                r#"{"deleted_contents":[{"path":"a.txt","content":"goodbye"},{"path":"b.txt","content":"farewell"}]}"#
                    .to_string(),
            ),
        );

        let content = state
            .build_content(None)
            .expect("content should be emitted");

        assert_eq!(content.len(), 2);
        match &content[0] {
            acp::ToolCallContent::Diff(diff) => {
                assert_eq!(diff.path.to_string_lossy(), "a.txt");
                assert_eq!(diff.old_text.as_deref(), Some("goodbye"));
                assert_eq!(diff.new_text, "");
            }
            other => panic!("expected diff content, got {other:?}"),
        }
        match &content[1] {
            acp::ToolCallContent::Diff(diff) => {
                assert_eq!(diff.path.to_string_lossy(), "b.txt");
                assert_eq!(diff.old_text.as_deref(), Some("farewell"));
            }
            other => panic!("expected diff content, got {other:?}"),
        }
    }

    #[test]
    fn tool_title_updates_from_template() {
        let mut state = ToolCallState::new("tool-1");

        assert_eq!(state.title, None);

        state.set_tool_name("read_files");
        assert_eq!(state.title, Some("read_files".to_string()));

        state.append_parameter(
            "paths",
            r#"["src/main.rs", "src/lib.rs"]"#,
            &code_assistant_core::tools::test_registry(),
        );

        assert!(state.title.as_ref().unwrap().contains("src/main.rs"));
        assert!(state.title.as_ref().unwrap().starts_with("Reading"));
    }

    #[test]
    fn tool_title_handles_streaming_parameters() {
        let mut state = ToolCallState::new("tool-1");
        state.set_tool_name("search_files");

        state.append_parameter("regex", "fn", &code_assistant_core::tools::test_registry());
        state.append_parameter(
            "regex",
            " main",
            &code_assistant_core::tools::test_registry(),
        );
        state.append_parameter("regex", "\\(", &code_assistant_core::tools::test_registry());

        if let Some(title) = &state.title {
            assert!(title.contains("fn main\\("));
            assert!(title.starts_with("Searching for"));
        }
    }

    #[test]
    fn tool_title_formatting_handles_json_arrays() {
        let mut state = ToolCallState::new("tool-1");
        state.set_tool_name("read_files");

        state.append_parameter(
            "paths",
            r#"["file1.txt", "file2.txt", "file3.txt"]"#,
            &code_assistant_core::tools::test_registry(),
        );

        if let Some(title) = &state.title {
            assert!(title.contains("file1.txt and 2 more") || title.contains("file1.txt"));
            assert!(title.starts_with("Reading"));
        }
    }

    #[tokio::test]
    async fn send_event_emits_plan_update() {
        let (ui, mut rx) = create_ui();

        let plan = PlanState {
            entries: vec![
                PlanItem {
                    content: "Investigate plan bridge".into(),
                    priority: PlanItemPriority::High,
                    status: PlanItemStatus::InProgress,
                    meta: Some(json!({"ticket": 42})),
                },
                PlanItem {
                    content: "Write ACP plan test".into(),
                    priority: PlanItemPriority::Low,
                    status: PlanItemStatus::Completed,
                    meta: None,
                },
            ],
            meta: Some(json!({"source": "unit-test"})),
        };
        let expected_plan = plan.clone();

        let send_future = ui.send_event(UiEvent::UpdatePlan { plan });
        let receive_future = async {
            let (notification, ack) = rx.recv().await.expect("plan update");
            ack.send(()).unwrap();
            notification
        };

        let (send_result, notification) = tokio::join!(send_future, receive_future);
        send_result.unwrap();

        let acp::SessionUpdate::Plan(acp_plan) = notification.update else {
            panic!("expected plan update, got {:?}", notification.update);
        };

        let expected_plan_meta = expected_plan.meta.and_then(|v| v.as_object().cloned());
        assert_eq!(acp_plan.meta, expected_plan_meta);
        assert_eq!(acp_plan.entries.len(), expected_plan.entries.len());

        let first = &acp_plan.entries[0];
        let expected_first_meta = expected_plan.entries[0]
            .meta
            .as_ref()
            .and_then(|v| v.as_object().cloned());
        assert_eq!(first.content, expected_plan.entries[0].content);
        assert_eq!(first.priority, acp::PlanEntryPriority::High);
        assert_eq!(first.status, acp::PlanEntryStatus::InProgress);
        assert_eq!(first.meta, expected_first_meta);

        let second = &acp_plan.entries[1];
        let expected_second_meta = expected_plan.entries[1]
            .meta
            .as_ref()
            .and_then(|v| v.as_object().cloned());
        assert_eq!(second.content, expected_plan.entries[1].content);
        assert_eq!(second.priority, acp::PlanEntryPriority::Low);
        assert_eq!(second.status, acp::PlanEntryStatus::Completed);
        assert_eq!(second.meta, expected_second_meta);
    }

    #[tokio::test]
    async fn update_session_metadata_emits_title_and_usage() {
        use code_assistant_core::persistence::ChatMetadata;

        let (tx, mut rx) = mpsc::unbounded_channel();
        let ui = ACPUserUI::new(
            acp::SessionId::new("session-1"),
            tx,
            None,
            code_assistant_core::tools::test_registry(),
            Some(10_000),
        );

        let mut usage = llm::Usage::zero();
        usage.input_tokens = 1_500;
        usage.cache_read_input_tokens = 500;

        let metadata = ChatMetadata {
            id: "session-1".to_string(),
            name: "My Session".to_string(),
            created_at: std::time::SystemTime::now(),
            updated_at: std::time::SystemTime::now(),
            message_count: 1,
            total_usage: usage.clone(),
            last_usage: usage,
            tokens_limit: None,
            tool_syntax: code_assistant_core::types::ToolSyntax::Native,
            initial_project: String::new(),
            branch: None,
            plan_collapsed: false,
            is_resumable: false,
        };

        ui.send_event(UiEvent::UpdateSessionMetadata { metadata })
            .await
            .unwrap();

        let mut saw_title = false;
        let mut saw_usage = false;
        while let Ok((notification, _ack)) = rx.try_recv() {
            match notification.update {
                acp::SessionUpdate::SessionInfoUpdate(info) => {
                    saw_title = true;
                    assert!(matches!(
                        info.title,
                        acp::MaybeUndefined::Value(ref t) if t == "My Session"
                    ));
                }
                acp::SessionUpdate::UsageUpdate(update) => {
                    saw_usage = true;
                    assert_eq!(update.used, 2_000);
                    assert_eq!(update.size, 10_000);
                }
                other => panic!("unexpected update: {other:?}"),
            }
        }
        assert!(saw_title, "expected a SessionInfoUpdate");
        assert!(saw_usage, "expected a UsageUpdate");
    }
}
