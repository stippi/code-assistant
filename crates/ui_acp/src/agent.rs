use agent_client_protocol::schema as acp;
use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex as StdMutex};
use tokio::sync::Mutex;

use crate::error_handling::to_acp_error;
use crate::permissions::{AcpPermissionMediator, PermissionMediator};
use crate::types::convert_prompt_to_content_blocks;
use crate::ui::SessionUpdateMessage;
use crate::{ACPTerminalCommandExecutor, ACPUserUI, AcpProjectManager, ClientConn};
use code_assistant_core::config::{DefaultProjectManager, ProjectManager};
use code_assistant_core::injection::without_injections;
use code_assistant_core::persistence::SessionModelConfig;
use code_assistant_core::session::effort::EffortChoice;
use code_assistant_core::session::{SessionConfig, SessionManager};
use code_assistant_core::skills::{
    SkillsConfig, discover_session_catalog, render_skill_injection, resolve_skill_trigger,
};
use code_assistant_core::ui::UserInterface;
use command_executor::{CommandExecutor, DefaultCommandExecutor};
use llm::capabilities::Effort;
use llm::factory::create_llm_client_from_model;
use llm::provider_config::ConfigurationSystem;
use tokio::sync::{mpsc, oneshot};
use tools_core::permissions::PermissionTier;

/// Config option id used for the model selector exposed via session config
/// options. This is what the client echoes back in `session/set_config_option`.
const MODEL_CONFIG_ID: &str = "model";

/// Config option id of the reasoning effort selector (offered only for
/// models that reason).
const EFFORT_CONFIG_ID: &str = "effort";

/// The permission tiers exposed to ACP clients as session modes
/// (`session/set_mode`). Mode ids match the tier's serde names.
const PERMISSION_MODES: &[(PermissionTier, &str, &str, &str)] = &[
    (
        PermissionTier::BypassAll,
        "bypass-all",
        "Bypass Permissions",
        "Run every tool without asking",
    ),
    (
        PermissionTier::OutwardTools,
        "outward-tools",
        "Ask Before Outward Actions",
        "Ask before running tools whose effects leave the machine",
    ),
    (
        PermissionTier::WriteTools,
        "write-tools",
        "Ask Before Writes",
        "Ask before running tools that modify files or state",
    ),
    (
        PermissionTier::Auto,
        "auto",
        "Auto Mode",
        "A model reviews tool calls and asks only about risky ones",
    ),
    (
        PermissionTier::AllTools,
        "all-tools",
        "Ask For All Tools",
        "Ask before running any tool",
    ),
];

fn permission_mode_state(current: PermissionTier) -> acp::SessionModeState {
    let available_modes = PERMISSION_MODES
        .iter()
        .map(|(_, id, name, description)| {
            acp::SessionMode::new(*id, *name).description(Some((*description).to_string()))
        })
        .collect();
    let current_id = PERMISSION_MODES
        .iter()
        .find(|(tier, ..)| *tier == current)
        .map(|(_, id, ..)| *id)
        .unwrap_or("bypass-all");
    acp::SessionModeState::new(current_id, available_modes)
}

fn permission_tier_for_mode(mode_id: &str) -> Option<PermissionTier> {
    PERMISSION_MODES
        .iter()
        .find(|(_, id, ..)| *id == mode_id)
        .map(|(tier, ..)| *tier)
}

/// The text of a prompt's first text block, where clients put a slash
/// command (`/<name> <input>`).
fn prompt_text(prompt: &[acp::ContentBlock]) -> Option<String> {
    prompt.iter().find_map(|block| match block {
        acp::ContentBlock::Text(t) => Some(t.text.clone()),
        _ => None,
    })
}

/// Append the instructions of the skill a prompt invokes
/// (`/<skill-name> <request>`) to its content blocks, which keep the prompt as
/// typed. Returns the invoked skill's name.
fn append_invoked_skill(
    project_manager: &dyn ProjectManager,
    project_name: &str,
    prompt_text: Option<&str>,
    content_blocks: &mut Vec<llm::ContentBlock>,
) -> Option<String> {
    let config = SkillsConfig::load();
    match resolve_skill_trigger(project_manager, project_name, &config, prompt_text?)? {
        Ok(payload) => {
            content_blocks.push(llm::ContentBlock::new_text(render_skill_injection(
                &payload,
            )));
            Some(payload.name)
        }
        Err(e) => {
            tracing::warn!("ACP: failed to load the invoked skill: {e:#}");
            None
        }
    }
}

/// Extract arguments from a `/goal` prompt while rejecting lookalike commands
/// such as `/goals`. ACP clients send command arguments as ordinary prompt
/// text, so this is the same boundary used by the native UIs.
fn goal_command_args(prompt: &[acp::ContentBlock]) -> Option<String> {
    let text = prompt.iter().find_map(|block| match block {
        acp::ContentBlock::Text(text) => Some(text.text.trim()),
        _ => None,
    })?;
    let split = text
        .char_indices()
        .find(|(_, ch)| ch.is_whitespace())
        .map(|(index, _)| index)
        .unwrap_or(text.len());
    let (command, rest) = text.split_at(split);
    command
        .eq_ignore_ascii_case("/goal")
        .then(|| rest.trim_start().to_string())
}

/// The effort selector for a model that reasons; `None` for one that does not.
fn effort_config_option(choice: &EffortChoice) -> Option<acp::SessionConfigOption> {
    let selected = choice.selected?;
    let options = choice
        .levels
        .iter()
        .map(|level| acp::SessionConfigSelectOption::new(level.as_str(), level.label()))
        .collect::<Vec<_>>();
    Some(
        acp::SessionConfigOption::select(EFFORT_CONFIG_ID, "Effort", selected.as_str(), options)
            .category(acp::SessionConfigOptionCategory::ThoughtLevel),
    )
}

fn goal_command_has_only_text(prompt: &[acp::ContentBlock]) -> bool {
    matches!(prompt, [acp::ContentBlock::Text(_)])
}

/// Pending session that hasn't been persisted yet (deferred until first prompt).
#[derive(Clone)]
struct PendingSession {
    config: SessionConfig,
    model_config: SessionModelConfig,
}

/// Shared state available to all request handlers. Cloned (via `Arc`) into each
/// handler closure registered on the connection builder.
pub struct AgentState {
    session_manager: Arc<Mutex<SessionManager>>,
    tool_registry: Arc<tools_core::ToolRegistry>,
    playback_path: Option<std::path::PathBuf>,
    fast_playback: bool,
    /// Channel that `ACPUserUI` instances push session notifications into; the
    /// app-level forwarding task drains it and sends each notification to the
    /// client.
    session_update_tx: mpsc::UnboundedSender<SessionUpdateMessage>,
    /// Active UI instances for running prompts, keyed by session ID. Used to
    /// signal cancellation to the prompt wait loop.
    active_uis: Arc<Mutex<HashMap<String, Arc<ACPUserUI>>>>,
    client_capabilities: Arc<Mutex<Option<acp::ClientCapabilities>>>,
    /// Sessions created in `new_session` but not yet persisted (deferred until
    /// first prompt).
    pending_sessions: Arc<Mutex<HashMap<String, PendingSession>>>,
    /// The session ID currently connected via ACP (for cross-instance
    /// awareness). Updated on `load_session`/`new_session`.
    connected_session_id: Arc<StdMutex<Option<String>>>,
}

struct ModelConfigInfo {
    options: Vec<acp::SessionConfigOption>,
    selected_model_name: String,
    selection_changed: bool,
}

impl AgentState {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        session_manager: Arc<Mutex<SessionManager>>,
        tool_registry: Arc<tools_core::ToolRegistry>,
        playback_path: Option<std::path::PathBuf>,
        fast_playback: bool,
        session_update_tx: mpsc::UnboundedSender<SessionUpdateMessage>,
        connected_session_id: Arc<StdMutex<Option<String>>>,
    ) -> Self {
        Self {
            session_manager,
            tool_registry,
            playback_path,
            fast_playback,
            session_update_tx,
            active_uis: Arc::new(Mutex::new(HashMap::new())),
            client_capabilities: Arc::new(Mutex::new(None)),
            pending_sessions: Arc::new(Mutex::new(HashMap::new())),
            connected_session_id,
        }
    }

    fn agent_info() -> acp::Implementation {
        acp::Implementation::new("code-assistant", env!("CARGO_PKG_VERSION"))
            .title("Code Assistant")
    }

    /// Look up the context-window token limit for a model from configuration.
    fn model_context_limit(model_name: &str) -> Option<u64> {
        let limit = ConfigurationSystem::load()
            .ok()?
            .context_limit(model_name)?;
        (limit > 0).then_some(u64::from(limit))
    }

    /// Build the model selector config option (a `select` dropdown grouped by
    /// provider) for the current configuration, resolving the selected model,
    /// followed by the effort selector when that model reasons.
    fn compute_model_config(
        default_model: &str,
        preferred_model: Option<&str>,
        effort: Option<Effort>,
    ) -> Option<ModelConfigInfo> {
        let config = match ConfigurationSystem::load() {
            Ok(config) => config,
            Err(err) => {
                tracing::error!(error = ?err, "ACP: Failed to load configuration system for model selector");
                return None;
            }
        };

        // Group the offered models (by key, ordered by display name) by
        // provider label.
        let mut by_provider: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for key in config.list_models() {
            let provider = &config.models[&key].provider;
            let Some(provider_config) = config.providers.get(provider) else {
                continue;
            };
            by_provider
                .entry(provider_config.label.clone())
                .or_default()
                .push(key);
        }

        if by_provider.is_empty() {
            tracing::warn!("ACP: No available models found for model selector");
            return None;
        }

        // Sessions may still name their model; options are keyed.
        let preferred_key = preferred_model.and_then(|name| config.resolve_key(name));
        let default_key = config.resolve_key(default_model);

        // Deterministic fallback: the first model of the first provider.
        let first_model = by_provider
            .values()
            .next()
            .and_then(|keys| keys.first().cloned());

        let selected_model_name = preferred_key
            .clone()
            .or(default_key)
            .or(first_model)
            .unwrap_or_else(|| default_model.to_string());

        let selection_changed = match preferred_model {
            Some(original) => preferred_key.as_deref() != Some(original),
            None => false,
        };

        // Build grouped select options.
        let mut groups: Vec<acp::SessionConfigSelectGroup> = Vec::new();
        for (label, keys) in by_provider {
            let options = keys
                .into_iter()
                .map(|key| {
                    let name = config.display_name(&key);
                    acp::SessionConfigSelectOption::new(key, name)
                })
                .collect::<Vec<_>>();
            groups.push(acp::SessionConfigSelectGroup::new(
                label.clone(),
                label,
                options,
            ));
        }

        let option = acp::SessionConfigOption::select(
            MODEL_CONFIG_ID,
            "Model",
            selected_model_name.clone(),
            groups,
        )
        .category(acp::SessionConfigOptionCategory::Model);

        let mut options = vec![option];
        options.extend(effort_config_option(&EffortChoice::for_model(
            &selected_model_name,
            effort,
        )));

        Some(ModelConfigInfo {
            options,
            selected_model_name,
            selection_changed,
        })
    }

    // ----- request handlers ------------------------------------------------

    pub async fn handle_initialize(
        &self,
        arguments: acp::InitializeRequest,
    ) -> Result<acp::InitializeResponse, acp::Error> {
        tracing::info!("ACP: Received initialize request");

        // Early configuration validation
        if let Err(e) = ConfigurationSystem::load() {
            tracing::error!(
                "Configuration validation failed during initialization: {}",
                e
            );
            return Err(to_acp_error(&e));
        }

        {
            let mut caps = self.client_capabilities.lock().await;
            *caps = Some(arguments.client_capabilities.clone());
        }

        Ok(acp::InitializeResponse::new(acp::ProtocolVersion::V1)
            .agent_capabilities(
                acp::AgentCapabilities::new()
                    .load_session(true)
                    .session_capabilities(
                        acp::SessionCapabilities::new().list(acp::SessionListCapabilities::new()),
                    )
                    .prompt_capabilities(
                        acp::PromptCapabilities::new()
                            .image(true)
                            .embedded_context(true),
                    ),
            )
            .agent_info(Self::agent_info()))
    }

    pub async fn handle_authenticate(
        &self,
        _arguments: acp::AuthenticateRequest,
    ) -> Result<acp::AuthenticateResponse, acp::Error> {
        tracing::info!("ACP: Received authenticate request");
        Ok(acp::AuthenticateResponse::new())
    }

    /// Build the ACP `AvailableCommand`s advertising the session's skills, so
    /// clients (e.g. Zed) can expose them as slash commands. Resolved through
    /// `project_manager` so project/user/system scopes are deduped consistently.
    fn skill_commands(
        project_manager: &dyn ProjectManager,
        project_name: &str,
    ) -> Vec<acp::AvailableCommand> {
        let config = SkillsConfig::load();
        let mut commands = vec![
            acp::AvailableCommand::new(
                "goal",
                "Set or replace the session goal: /goal <completion criteria>; remove it with /goal cancel",
            )
            .input(acp::AvailableCommandInput::Unstructured(
                acp::UnstructuredCommandInput::new("completion criteria, or cancel"),
            )),
        ];
        commands.extend(
            discover_session_catalog(project_manager, project_name, &config)
                .into_iter()
                .map(|(skill, _scope_token)| {
                    acp::AvailableCommand::new(
                        skill.name.clone(),
                        format!("[{}] {}", skill.scope.label(), skill.description),
                    )
                    .input(acp::AvailableCommandInput::Unstructured(
                        acp::UnstructuredCommandInput::new("request for the skill (optional)"),
                    ))
                }),
        );
        commands
    }

    fn send_agent_message(&self, session_id: &acp::SessionId, message: String) {
        let content = acp::ContentBlock::Text(acp::TextContent::new(message));
        let update = acp::SessionUpdate::AgentMessageChunk(acp::ContentChunk::new(content));
        let notification = acp::SessionNotification::new(session_id.clone(), update);
        let (ack_tx, _ack_rx) = oneshot::channel();
        let _ = self.session_update_tx.send((notification, ack_tx));
    }

    /// Push an `available_commands_update` for `session_id` to the client.
    fn send_available_commands(
        &self,
        session_id: &acp::SessionId,
        commands: Vec<acp::AvailableCommand>,
    ) {
        let update = acp::SessionUpdate::AvailableCommandsUpdate(
            acp::AvailableCommandsUpdate::new(commands),
        );
        let notification = acp::SessionNotification::new(session_id.clone(), update);
        let (ack_tx, _ack_rx) = oneshot::channel();
        let _ = self.session_update_tx.send((notification, ack_tx));
    }

    pub async fn handle_new_session(
        &self,
        arguments: acp::NewSessionRequest,
    ) -> Result<acp::NewSessionResponse, acp::Error> {
        tracing::info!("ACP: Creating new session with cwd: {:?}", arguments.cwd);

        // The ID is handed out now but the session is only created on the
        // first prompt; allocating reserves its folder in the meantime.
        let (session_id, session_config, default_model) = {
            let manager = self.session_manager.lock().await;
            let session_id = manager
                .allocate_session_id(Some(&arguments.cwd))
                .map_err(|e| to_acp_error(&e))?;
            (
                session_id,
                manager.new_session_config(Some(arguments.cwd.clone())),
                manager.default_model_name(),
            )
        };
        let permission_tier = session_config.permission_tier;

        let model_info =
            Self::compute_model_config(&default_model, Some(default_model.as_str()), None);
        let selected_model_name = model_info
            .as_ref()
            .map(|info| info.selected_model_name.clone())
            .unwrap_or(default_model);

        let session_model_config = SessionModelConfig::new(selected_model_name);

        let initial_project = session_config.initial_project.clone();

        {
            let mut pending = self.pending_sessions.lock().await;
            pending.insert(
                session_id.clone(),
                PendingSession {
                    config: session_config,
                    model_config: session_model_config,
                },
            );
        }

        // Advertise the available skills as slash commands. Project-scoped
        // resolution is best-effort here (the session isn't materialized yet);
        // user/system skills always resolve, and run_prompt re-advertises with
        // full project resolution on the first turn.
        let commands = Self::skill_commands(&DefaultProjectManager::new(), &initial_project);
        if !commands.is_empty() {
            self.send_available_commands(&acp::SessionId::new(session_id.clone()), commands);
        }

        tracing::info!("ACP: Created pending session: {}", session_id);

        {
            let mut connected = self.connected_session_id.lock().unwrap();
            *connected = Some(session_id.clone());
        }

        let config_options = model_info.map(|info| info.options);
        Ok(acp::NewSessionResponse::new(session_id)
            .config_options(config_options)
            .modes(Some(permission_mode_state(permission_tier))))
    }

    /// `session/set_mode`: the client switches the permission tier.
    pub async fn handle_set_session_mode(
        &self,
        arguments: acp::SetSessionModeRequest,
    ) -> Result<acp::SetSessionModeResponse, acp::Error> {
        let Some(tier) = permission_tier_for_mode(arguments.mode_id.0.as_ref()) else {
            tracing::warn!("ACP: Unknown session mode: {}", arguments.mode_id.0);
            return Err(acp::Error::invalid_params());
        };
        let session_id = arguments.session_id.0.to_string();

        // Sessions created but not yet persisted keep the tier in their
        // pending config; it is stored with the session on the first prompt.
        {
            let mut pending = self.pending_sessions.lock().await;
            if let Some(pending_session) = pending.get_mut(&session_id) {
                pending_session.config.permission_tier = tier;
                tracing::info!("ACP: Set permission tier {tier:?} on pending session");
                return Ok(acp::SetSessionModeResponse::default());
            }
        }

        let mut manager = self.session_manager.lock().await;
        manager
            .set_session_permission_tier(&session_id, tier)
            .map_err(|e| {
                tracing::error!("Failed to set permission tier: {e}");
                acp::Error::internal_error()
            })?;
        tracing::info!("ACP: Set permission tier {tier:?} for session {session_id}");
        Ok(acp::SetSessionModeResponse::default())
    }

    pub async fn handle_load_session(
        &self,
        arguments: acp::LoadSessionRequest,
    ) -> Result<acp::LoadSessionResponse, acp::Error> {
        tracing::info!("ACP: Loading session: {}", arguments.session_id.0);

        {
            let mut connected = self.connected_session_id.lock().unwrap();
            *connected = Some(arguments.session_id.0.to_string());
        }

        // Load session into manager
        {
            let mut manager = self.session_manager.lock().await;
            manager.load_session(&arguments.session_id.0).map_err(|e| {
                tracing::error!("Failed to load session: {}", e);
                acp::Error::internal_error()
            })?;
        }

        // Replay message history as session/update events
        let (
            tool_syntax,
            messages,
            base_path,
            stored_model_config,
            initial_project,
            permission_tier,
        ) = {
            let manager = self.session_manager.lock().await;
            let session_instance = manager
                .get_session(&arguments.session_id.0)
                .ok_or_else(acp::Error::internal_error)?;

            (
                session_instance.session.config.tool_syntax,
                session_instance.session.get_active_messages_cloned(),
                session_instance.session.config.init_path.clone(),
                session_instance.session.model_config.clone(),
                session_instance.session.config.initial_project.clone(),
                session_instance.session.config.permission_tier,
            )
        };

        // Advertise the session's skills as slash commands.
        let commands = Self::skill_commands(&DefaultProjectManager::new(), &initial_project);
        if !commands.is_empty() {
            self.send_available_commands(&arguments.session_id, commands);
        }

        let context_limit = stored_model_config
            .as_ref()
            .and_then(|cfg| Self::model_context_limit(&cfg.model_name));

        // Create a UI for this session
        let ui = Arc::new(ACPUserUI::new(
            arguments.session_id.clone(),
            self.session_update_tx.clone(),
            base_path,
            self.tool_registry.clone(),
            context_limit,
        ));

        // Create stream processor to extract fragments
        let hidden_tools = self
            .tool_registry
            .hidden_tools(code_assistant_core::tools::core::ToolScope::Agent.tag());
        let mut processor = code_assistant_core::ui::streaming::create_stream_processor(
            tool_syntax,
            ui.clone(),
            0,
            hidden_tools,
            self.tool_registry.clone(),
        );

        for message in messages {
            // Replay what the user typed, without injected instructions.
            let message = without_injections(&message);
            if message.is_compaction_summary {
                for fragment in code_assistant_core::ui::context_divider(&message) {
                    ui.display_fragment(&fragment)
                        .map_err(|_| acp::Error::internal_error())?;
                }
                continue;
            }

            if message.role == llm::MessageRole::User {
                match &message.content {
                    llm::MessageContent::Text(text) if text.trim().is_empty() => continue,
                    llm::MessageContent::Structured(blocks) => {
                        let has_tool_results = blocks
                            .iter()
                            .any(|block| matches!(block, llm::ContentBlock::ToolResult { .. }));
                        if has_tool_results {
                            continue;
                        }
                    }
                    _ => {}
                }

                let text = match &message.content {
                    llm::MessageContent::Text(text) => text.clone(),
                    llm::MessageContent::Structured(blocks) => blocks
                        .iter()
                        .filter_map(|block| match block {
                            llm::ContentBlock::Text { text, .. } => Some(text.as_str()),
                            _ => None,
                        })
                        .collect::<Vec<_>>()
                        .join(""),
                };
                if !text.is_empty() {
                    let content = acp::ContentBlock::Text(acp::TextContent::new(text));
                    let chunk = ACPUserUI::content_chunk(content);
                    ui.queue_session_update(acp::SessionUpdate::UserMessageChunk(chunk));
                }

                if let llm::MessageContent::Structured(blocks) = &message.content {
                    for block in blocks {
                        if let llm::ContentBlock::Image {
                            media_type, data, ..
                        } = block
                        {
                            let content = acp::ContentBlock::Image(acp::ImageContent::new(
                                data.clone(),
                                media_type.clone(),
                            ));
                            let chunk = ACPUserUI::content_chunk(content);
                            ui.queue_session_update(acp::SessionUpdate::UserMessageChunk(chunk));
                        }
                    }
                }
                continue;
            }

            // Assistant messages: extract fragments and emit as AgentMessageChunk
            let fragments = processor
                .extract_fragments_from_message(&message)
                .map_err(|_| acp::Error::internal_error())?;

            for fragment in fragments {
                ui.display_fragment(&fragment)
                    .map_err(|_| acp::Error::internal_error())?;
            }
        }

        let mut config_options = None;
        let default_model = self.session_manager.lock().await.default_model_name();
        let stored_effort = stored_model_config
            .as_ref()
            .and_then(|config| config.effort);
        if let Some(model_info) = Self::compute_model_config(
            &default_model,
            stored_model_config
                .as_ref()
                .map(|config| config.model_name.as_str()),
            stored_effort,
        ) {
            if model_info.selection_changed {
                let mut manager = self.session_manager.lock().await;
                let fallback_model_config =
                    SessionModelConfig::new(model_info.selected_model_name.clone())
                        .with_effort(stored_effort);
                if let Err(err) = manager
                    .set_session_model_config(&arguments.session_id.0, Some(fallback_model_config))
                {
                    tracing::error!(
                        error = ?err,
                        "ACP: Failed to persist fallback model selection while loading session {}",
                        arguments.session_id.0
                    );
                }
            }
            config_options = Some(model_info.options);
        }

        tracing::info!("ACP: Loaded session: {}", arguments.session_id.0);

        Ok(acp::LoadSessionResponse::new()
            .config_options(config_options)
            .modes(Some(permission_mode_state(permission_tier))))
    }

    pub async fn handle_set_config_option(
        &self,
        arguments: acp::SetSessionConfigOptionRequest,
    ) -> Result<acp::SetSessionConfigOptionResponse, acp::Error> {
        let value = arguments.value.0.to_string();
        let session_id = arguments.session_id.0.to_string();
        let current = self.session_model_config(&session_id).await?;

        let new_model_config = match arguments.config_id.0.as_ref() {
            MODEL_CONFIG_ID => {
                let config = ConfigurationSystem::load().map_err(|err| {
                    tracing::error!(error = ?err, "ACP: Failed to load configuration while setting model");
                    to_acp_error(&err)
                })?;
                let Some(key) = config.resolve_key(&value) else {
                    tracing::warn!(model_id = %value, "ACP: Invalid model selection request");
                    return Err(acp::Error::invalid_params());
                };
                // The chosen effort carries over to the new model.
                SessionModelConfig::new(key).with_effort(current.effort)
            }
            EFFORT_CONFIG_ID => {
                let Some(effort) = Effort::parse(&value) else {
                    tracing::warn!(effort = %value, "ACP: Invalid effort selection request");
                    return Err(acp::Error::invalid_params());
                };
                current.with_effort(Some(effort))
            }
            other => {
                tracing::warn!(config_id = %other, "ACP: Received set_config_option for unknown config id");
                return Err(acp::Error::invalid_params());
            }
        };

        // Pending (not yet persisted) session?
        {
            let mut pending = self.pending_sessions.lock().await;
            if let Some(pending_session) = pending.get_mut(&session_id) {
                pending_session.model_config = new_model_config.clone();
                tracing::info!(
                    "ACP: Pending session {session_id} now uses {} at effort {:?}",
                    new_model_config.model_name,
                    new_model_config.effort,
                );
                return Ok(Self::config_options_response(&new_model_config));
            }
        }

        // Persisted session — update via the session manager.
        {
            let mut manager = self.session_manager.lock().await;
            if let Err(err) =
                manager.set_session_model_config(&session_id, Some(new_model_config.clone()))
            {
                tracing::error!(error = ?err, "ACP: Failed to persist session model selection");
                return Err(to_acp_error(&err));
            }
        }

        tracing::info!(
            "ACP: Session {session_id} now uses {} at effort {:?}",
            new_model_config.model_name,
            new_model_config.effort,
        );

        Ok(Self::config_options_response(&new_model_config))
    }

    /// The model config a session runs with: its pending one before the
    /// first prompt, otherwise the stored one (or the default model).
    async fn session_model_config(
        &self,
        session_id: &str,
    ) -> Result<SessionModelConfig, acp::Error> {
        if let Some(pending) = self.pending_sessions.lock().await.get(session_id) {
            return Ok(pending.model_config.clone());
        }
        let manager = self.session_manager.lock().await;
        let stored = manager
            .get_session_model_config(session_id)
            .map_err(|err| to_acp_error(&err))?;
        Ok(stored.unwrap_or_else(|| SessionModelConfig::new(manager.default_model_name())))
    }

    /// Build a `SetSessionConfigOptionResponse` carrying the updated model and
    /// effort selectors (with the session's values marked current).
    fn config_options_response(
        model_config: &SessionModelConfig,
    ) -> acp::SetSessionConfigOptionResponse {
        // The model always names a configured model, so no default is needed.
        let options = Self::compute_model_config(
            &model_config.model_name,
            Some(&model_config.model_name),
            model_config.effort,
        )
        .map(|info| info.options)
        .unwrap_or_default();
        acp::SetSessionConfigOptionResponse::new(options)
    }

    pub async fn handle_cancel(&self, args: acp::CancelNotification) -> Result<(), acp::Error> {
        tracing::info!("ACP: Received cancel for session: {}", args.session_id.0);

        {
            let uis = self.active_uis.lock().await;
            if let Some(ui) = uis.get(args.session_id.0.as_ref()) {
                ui.signal_cancel();
                tracing::info!(
                    "ACP: Signaled cancel to UI for session: {}",
                    args.session_id.0
                );
            }
        }

        {
            let mut manager = self.session_manager.lock().await;
            manager.terminate_session_agent(&args.session_id.0);
            tracing::info!("ACP: Terminated agent for session: {}", args.session_id.0);
        }

        Ok(())
    }

    pub async fn handle_list_sessions(
        &self,
        arguments: acp::ListSessionsRequest,
    ) -> Result<acp::ListSessionsResponse, acp::Error> {
        tracing::info!("ACP: Listing sessions with cwd filter: {:?}", arguments.cwd);

        let manager = self.session_manager.lock().await;
        let all_sessions = manager.list_all_sessions().map_err(|e| {
            tracing::error!("Failed to list sessions: {}", e);
            acp::Error::internal_error()
        })?;

        let projects = code_assistant_core::config::load_projects().unwrap_or_default();

        let filter_path_canonical = arguments
            .cwd
            .as_ref()
            .and_then(|p| std::path::Path::new(p).canonicalize().ok());

        let filtered_sessions: Vec<acp::SessionInfo> = all_sessions
            .into_iter()
            .filter_map(|metadata| {
                let project_path = if metadata.initial_project.is_empty() {
                    None
                } else {
                    projects
                        .get(&metadata.initial_project)
                        .map(|p| p.path.clone())
                };

                if let Some(ref filter_canonical) = filter_path_canonical {
                    match &project_path {
                        Some(path) => {
                            let path_canonical = path.canonicalize().ok();
                            if path_canonical.as_ref() != Some(filter_canonical) {
                                return None;
                            }
                        }
                        None => return None,
                    }
                }

                let cwd = project_path?;

                let updated_at =
                    chrono::DateTime::<chrono::Utc>::from(metadata.updated_at).to_rfc3339();

                let title = if metadata.name.is_empty() {
                    None
                } else {
                    Some(metadata.name.clone())
                };

                Some(
                    acp::SessionInfo::new(metadata.id.clone(), cwd)
                        .title(title)
                        .updated_at(updated_at),
                )
            })
            .collect();

        tracing::info!(
            "ACP: Found {} sessions matching filter",
            filtered_sessions.len()
        );

        Ok(acp::ListSessionsResponse::new(filtered_sessions))
    }

    /// Run a prompt turn to completion. Invoked from a spawned task (so the
    /// dispatch loop keeps processing `session/cancel`), with `cx` the
    /// connection used to issue filesystem/terminal/permission requests.
    pub async fn run_prompt(
        self: Arc<Self>,
        cx: ClientConn,
        arguments: acp::PromptRequest,
    ) -> Result<acp::PromptResponse, acp::Error> {
        tracing::info!(
            "ACP: Received prompt for session: {}",
            arguments.session_id.0
        );

        // Materialize pending session on first prompt
        if let Some(pending) = self
            .pending_sessions
            .lock()
            .await
            .remove(arguments.session_id.0.as_ref())
        {
            tracing::info!(
                "ACP: Persisting session {} on first prompt",
                arguments.session_id.0
            );
            let mut manager = self.session_manager.lock().await;
            manager
                .create_session_with_id(
                    arguments.session_id.0.to_string(),
                    None,
                    Some(pending.config),
                    Some(pending.model_config),
                )
                .map_err(|e| {
                    tracing::error!("Failed to create session: {}", e);
                    to_acp_error(&e)
                })?;
        }

        // `/goal` is UI control, never model input. It directly replaces or
        // removes the session-owned goal and completes this ACP prompt without
        // starting an agent turn.
        if let Some(args) = goal_command_args(&arguments.prompt) {
            let message = if !goal_command_has_only_text(&arguments.prompt) {
                "A goal cannot contain attachments or additional content. Use /goal \
                 <completion criteria> or /goal cancel."
                    .to_string()
            } else {
                code_assistant_core::goal_commands::GoalCommand::parse(&args)
                    .and_then(|command| {
                        code_assistant_core::goal_commands::run_goal_command_now(
                            &code_assistant_core::goals::default_goals_path(),
                            &arguments.session_id.0,
                            &command,
                        )
                    })
                    .unwrap_or_else(|error| format!("/goal: {error:#}"))
            };
            self.send_agent_message(&arguments.session_id, message);
            return Ok(acp::PromptResponse::new(acp::StopReason::EndTurn));
        }

        let terminal_supported = {
            let caps = self.client_capabilities.lock().await;
            caps.as_ref().map(|caps| caps.terminal).unwrap_or(false)
        };
        let filesystem_supported = {
            let caps = self.client_capabilities.lock().await;
            caps.as_ref()
                .map(|caps| caps.fs.read_text_file && caps.fs.write_text_file)
                .unwrap_or(false)
        };

        let base_path = {
            let manager = self.session_manager.lock().await;
            manager
                .get_session(&arguments.session_id.0)
                .and_then(|session| session.session.config.init_path.clone())
        };

        let initial_project = {
            let manager = self.session_manager.lock().await;
            manager
                .get_session(&arguments.session_id.0)
                .map(|session| session.session.config.initial_project.clone())
                .unwrap_or_default()
        };

        // Resolve model config first so we can compute the context-window limit
        // before building the UI.
        let session_model_config = {
            let manager = self.session_manager.lock().await;
            match manager.get_session_model_config(&arguments.session_id.0) {
                Ok(Some(config)) => config,
                Ok(None) => SessionModelConfig::new(manager.default_model_name()),
                Err(e) => {
                    let error_msg = format!(
                        "Failed to load session model configuration for session {}: {e}",
                        arguments.session_id.0
                    );
                    tracing::error!("{}", error_msg);
                    return Err(to_acp_error(&e.context(error_msg)));
                }
            }
        };
        let model_name_for_prompt = session_model_config.model_name.clone();
        let context_limit = Self::model_context_limit(&model_name_for_prompt);

        // Create UI for this session
        let acp_ui = Arc::new(ACPUserUI::new(
            arguments.session_id.clone(),
            self.session_update_tx.clone(),
            base_path.clone(),
            self.tool_registry.clone(),
            context_limit,
        ));

        {
            let mut uis = self.active_uis.lock().await;
            uis.insert(arguments.session_id.0.to_string(), acp_ui.clone());
        }

        // Clients send an advertised command and its input as prompt text.
        let command_text = prompt_text(&arguments.prompt);

        let mut content_blocks =
            convert_prompt_to_content_blocks(arguments.prompt, base_path.as_deref());

        // Create LLM client
        let llm_client = match create_llm_client_from_model(
            &model_name_for_prompt,
            session_model_config.effort,
            self.playback_path.clone(),
            self.fast_playback,
            None,
        )
        .await
        {
            Ok(client) => client,
            Err(e) => {
                let error_msg =
                    format!("Failed to create LLM client for model '{model_name_for_prompt}': {e}");
                tracing::error!("{}", error_msg);
                self.remove_active_ui(&arguments.session_id.0).await;
                return Err(to_acp_error(&e.context(error_msg)));
            }
        };

        let use_acp_fs = filesystem_supported;

        let acp_root = {
            let manager = self.session_manager.lock().await;
            manager
                .get_session(&arguments.session_id.0)
                .and_then(|session| session.session.config.init_path.clone())
        };

        let project_manager: Box<dyn ProjectManager> = if use_acp_fs {
            Box::new(AcpProjectManager::new(
                DefaultProjectManager::new(),
                arguments.session_id.clone(),
                cx.clone(),
                acp_root,
            ))
        } else {
            Box::new(DefaultProjectManager::new())
        };

        // Refresh the advertised skill commands using the real project manager
        // (so project-scoped skills resolve), then add the instructions of a
        // skill invoked with `/<skill-name> <request>` to the prompt.
        {
            let commands = Self::skill_commands(project_manager.as_ref(), &initial_project);
            if !commands.is_empty() {
                self.send_available_commands(&arguments.session_id, commands);
            }
        }
        if let Some(name) = append_invoked_skill(
            project_manager.as_ref(),
            &initial_project,
            command_text.as_deref(),
            &mut content_blocks,
        ) {
            // Record the activation so compaction can remind the model.
            let mut manager = self.session_manager.lock().await;
            let _ = manager.activate_session_skill(&arguments.session_id.0, &name);
        }

        let command_executor: Box<dyn CommandExecutor> = if terminal_supported {
            tracing::info!(
                "ACP: Using ACPTerminalCommandExecutor for session {}",
                arguments.session_id.0
            );
            Box::new(ACPTerminalCommandExecutor::new(
                arguments.session_id.clone(),
                cx.clone(),
            ))
        } else {
            tracing::info!(
                "ACP: Client does not advertise terminal support; using DefaultCommandExecutor"
            );
            Box::new(DefaultCommandExecutor)
        };

        let permission_handler: Option<Arc<dyn PermissionMediator>> = Some(Arc::new(
            AcpPermissionMediator::new(arguments.session_id.clone(), cx.clone(), acp_ui.clone()),
        )
            as Arc<dyn PermissionMediator>);

        // Start agent
        if let Err(e) = async {
            // Resolve local-`.mcp.json` trust before locking the manager for
            // the run (the trust prompt is awaited without the lock held).
            let (project_dir, disabled_mcp_servers) = {
                let manager = self.session_manager.lock().await;
                let config = manager
                    .get_session(&arguments.session_id.0)
                    .map(|instance| &instance.session.config);
                (
                    config.and_then(|config| config.effective_project_path().cloned()),
                    config
                        .map(
                            code_assistant_core::tools::mcp_selection::session_disabled_mcp_servers,
                        )
                        .unwrap_or_default(),
                )
            };
            let include_local_mcp = SessionManager::resolve_local_mcp_trust(
                project_dir.as_deref(),
                permission_handler.as_deref(),
            )
            .await;
            let registry_request = code_assistant_core::session::manager::RegistryRequest {
                project_dir,
                include_local_mcp,
                session_disabled_mcp_servers: Some(disabled_mcp_servers),
            };

            let mut manager = self.session_manager.lock().await;
            manager.set_session_model_config(
                &arguments.session_id.0,
                Some(session_model_config.clone()),
            )?;

            manager
                .start_agent_for_message(
                    &arguments.session_id.0,
                    content_blocks,
                    None, // ACP doesn't support branching yet
                    llm_client,
                    project_manager,
                    command_executor,
                    permission_handler,
                    registry_request,
                )
                .await
        }
        .await
        {
            let error_msg = format!("Failed to start agent: {e}");
            tracing::error!("{}", error_msg);
            self.remove_active_ui(&arguments.session_id.0).await;
            return Err(to_acp_error(&e.context(error_msg)));
        }

        // Wait for agent to complete and check for errors.
        tracing::info!("ACP: Waiting for agent to complete");
        loop {
            tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;

            let (is_idle, task_result) = {
                let mut manager = self.session_manager.lock().await;

                if let Err(e) = manager.advance_ui_sync_baseline(&arguments.session_id.0) {
                    tracing::trace!("ACP: advance_ui_sync_baseline note: {e}");
                }

                if let Some(session) = manager.get_session_mut(&arguments.session_id.0) {
                    let state = session.get_activity_state();
                    tracing::trace!("ACP: Session state: {:?}", state);

                    let task_result =
                        if state.is_terminal() {
                            if let Some(task_handle) = session.task_handle.take() {
                                if task_handle.is_finished() {
                                    Some(task_handle.await.unwrap_or_else(|e| {
                                        Err(anyhow::anyhow!("Task panicked: {e}"))
                                    }))
                                } else {
                                    None
                                }
                            } else {
                                None
                            }
                        } else {
                            None
                        };

                    (state.is_terminal(), task_result)
                } else {
                    tracing::warn!("ACP: Session not found in manager");
                    (true, None)
                }
            };

            if is_idle {
                tracing::info!("ACP: Agent is idle, exiting wait loop");

                // Give the stream router a moment to deliver the final
                // events of the turn (tool statuses, errors) before the UI
                // is deregistered from `active_uis`.
                tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;

                if let Some(Err(e)) = task_result {
                    tracing::error!("ACP: Agent task failed: {}", e);
                    self.remove_active_ui(&arguments.session_id.0).await;
                    return Err(to_acp_error(&e));
                }

                break;
            }

            if !acp_ui.should_streaming_continue() {
                tracing::info!("ACP: Streaming cancelled");
                self.remove_active_ui(&arguments.session_id.0).await;
                return Ok(acp::PromptResponse::new(acp::StopReason::Cancelled));
            }
        }

        tracing::info!(
            "ACP: Prompt completed for session: {}",
            arguments.session_id.0
        );

        self.remove_active_ui(&arguments.session_id.0).await;

        match finished_prompt(&acp_ui) {
            Ok(stop_reason) => Ok(acp::PromptResponse::new(stop_reason)),
            Err(message) => {
                tracing::error!(
                    "ACP: Prompt completed with UI error for session {}: {}",
                    arguments.session_id.0,
                    message
                );
                Err(to_acp_error(&anyhow::anyhow!(message)))
            }
        }
    }

    /// Shared handle to the set of sessions with a locally running prompt.
    ///
    /// The filesystem watcher uses this to avoid replaying content for a
    /// session we are actively streaming ourselves (which would otherwise
    /// duplicate the just-streamed assistant message).
    pub fn active_uis(&self) -> Arc<Mutex<HashMap<String, Arc<ACPUserUI>>>> {
        self.active_uis.clone()
    }

    async fn remove_active_ui(&self, session_id: &str) {
        let mut uis = self.active_uis.lock().await;
        uis.remove(session_id);
    }
}

/// How a prompt whose turn ran to its end finishes: with the error the turn
/// reported, else with `MaxTokens` when the answer was cut off at a limit
/// (the client shows why it stops where it does), else with `EndTurn`.
fn finished_prompt(acp_ui: &ACPUserUI) -> Result<acp::StopReason, String> {
    if let Some(message) = acp_ui.take_last_error() {
        return Err(message);
    }
    if acp_ui.take_answer_cut_off() {
        return Ok(acp::StopReason::MaxTokens);
    }
    Ok(acp::StopReason::EndTurn)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn prompt_ui() -> ACPUserUI {
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        ACPUserUI::new(
            acp::SessionId::new("session-1"),
            tx,
            None,
            code_assistant_core::tools::test_registry(),
            None,
        )
    }

    #[tokio::test]
    async fn a_prompt_whose_answer_was_cut_off_ends_with_max_tokens() {
        let ui = prompt_ui();
        assert_eq!(finished_prompt(&ui), Ok(acp::StopReason::EndTurn));
        use code_assistant_core::ui::{UiEvent, UserInterface};
        ui.send_event(UiEvent::AnswerCutOff {
            message: "cut off".into(),
        })
        .await
        .unwrap();
        assert_eq!(finished_prompt(&ui), Ok(acp::StopReason::MaxTokens));
        assert_eq!(finished_prompt(&ui), Ok(acp::StopReason::EndTurn));
    }

    #[test]
    fn effort_option_offers_the_model_levels_as_thought_level() {
        let choice = EffortChoice {
            levels: vec![Effort::Low, Effort::High],
            selected: Some(Effort::High),
        };
        let option = serde_json::to_value(effort_config_option(&choice).unwrap()).unwrap();
        assert_eq!(option["id"], EFFORT_CONFIG_ID);
        assert_eq!(option["category"], "thought_level");
        assert_eq!(option["currentValue"], "high");
        assert_eq!(option["options"][0]["value"], "low");
        assert_eq!(option["options"][1]["name"], "High");

        assert!(effort_config_option(&EffortChoice::default()).is_none());
    }

    /// A project manager for project `proj` at `root`, defining skill `demo`.
    fn project_with_skill(
        root: &std::path::Path,
    ) -> code_assistant_core::mocks::MockProjectManager {
        let dir = root.join(".agents/skills/demo");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("SKILL.md"),
            "---\nname: demo\ndescription: Demo.\n---\nFollow the demo steps.",
        )
        .unwrap();
        let explorer = code_assistant_core::mocks::MockExplorer::new(Default::default(), None)
            .with_root(root.to_path_buf());
        code_assistant_core::mocks::MockProjectManager::default().with_project_path(
            "proj",
            root.to_path_buf(),
            Box::new(explorer),
        )
    }

    fn texts(blocks: &[llm::ContentBlock]) -> Vec<&str> {
        blocks
            .iter()
            .filter_map(|block| match block {
                llm::ContentBlock::Text { text, .. } => Some(text.as_str()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn skill_trigger_keeps_the_request_and_appends_the_skill() {
        let dir = tempfile::tempdir().unwrap();
        let pm = project_with_skill(dir.path());
        let prompt = vec![acp::ContentBlock::Text(acp::TextContent::new(
            "/demo tidy up foo.rs",
        ))];
        let text = prompt_text(&prompt);
        let mut blocks = vec![llm::ContentBlock::new_text("/demo tidy up foo.rs")];

        let invoked = append_invoked_skill(&pm, "proj", text.as_deref(), &mut blocks);

        assert_eq!(invoked.as_deref(), Some("demo"));
        let texts = texts(&blocks);
        assert_eq!(texts.len(), 2);
        assert_eq!(texts[0], "/demo tidy up foo.rs");
        assert!(code_assistant_core::injection::is_injection(texts[1]));
        assert!(texts[1].contains("Follow the demo steps."));
    }

    #[test]
    fn other_prompts_are_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        let pm = project_with_skill(dir.path());
        for text in ["hello there", "/nope do it", "please /demo"] {
            let prompt = vec![acp::ContentBlock::Text(acp::TextContent::new(text))];
            let mut blocks = vec![llm::ContentBlock::new_text(text)];
            let text = prompt_text(&prompt);
            assert_eq!(
                append_invoked_skill(&pm, "proj", text.as_deref(), &mut blocks),
                None
            );
            assert_eq!(texts(&blocks).len(), 1);
        }
        assert_eq!(prompt_text(&[]), None);
        let mut blocks = Vec::new();
        assert_eq!(append_invoked_skill(&pm, "proj", None, &mut blocks), None);
        assert!(blocks.is_empty());
    }

    #[test]
    fn skills_are_advertised_with_free_text_input() {
        let dir = tempfile::tempdir().unwrap();
        let pm = project_with_skill(dir.path());
        let commands = AgentState::skill_commands(&pm, "proj");
        let demo = commands.iter().find(|c| c.name == "demo").expect("demo");
        assert!(demo.input.is_some(), "the request after /demo is its input");
        let goal = commands.iter().find(|c| c.name == "goal").expect("goal");
        assert!(goal.input.is_some());
    }

    #[test]
    fn goal_arguments_preserve_the_objective_and_reject_lookalikes() {
        let prompt = vec![acp::ContentBlock::Text(acp::TextContent::new(
            "/goal all tests pass",
        ))];
        assert_eq!(
            goal_command_args(&prompt).as_deref(),
            Some("all tests pass")
        );

        let bare = vec![acp::ContentBlock::Text(acp::TextContent::new("/goal"))];
        assert_eq!(goal_command_args(&bare).as_deref(), Some(""));

        let lookalike = vec![acp::ContentBlock::Text(acp::TextContent::new("/goals"))];
        assert_eq!(goal_command_args(&lookalike), None);

        let with_attachment = vec![
            acp::ContentBlock::Text(acp::TextContent::new("/goal inspect the image")),
            acp::ContentBlock::Image(acp::ImageContent::new("image-data", "image/png")),
        ];
        assert_eq!(
            goal_command_args(&with_attachment).as_deref(),
            Some("inspect the image")
        );
        assert!(!goal_command_has_only_text(&with_attachment));
        assert!(goal_command_has_only_text(&prompt));
    }
}
