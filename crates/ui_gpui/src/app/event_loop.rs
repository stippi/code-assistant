//! UI event processing loop.
//!
//! Contains `Gpui::process_ui_event_async` — the central event dispatcher
//! that translates `UiEvent`s into mutations on the message queue, sidebar,
//! and other UI state — and `process_fragments_for_container`.

use code_assistant_core::ui::ui_events::ToolResultData;
use code_assistant_core::ui::{DisplayFragment, UiEvent};
use std::collections::HashMap;

use super::super::blocks::{MessageContainer, MessageRole, WakeupLink};
use crate::main_screen::right_panel::pull_request;
use gpui_kit::Entity;
use tracing::{debug, trace, warn};

use super::super::*;

impl Gpui {
    /// Apply queued [`UiEvent`]s on the foreground thread until the queue
    /// closes.
    pub(crate) fn spawn_event_loop(&self, cx: &mut gpui_kit::App) -> gpui_kit::Task<()> {
        let rx = self.event_receiver.clone();
        let gpui = self.clone();
        debug!("Starting UI event processing task");
        cx.spawn(async move |cx: &mut gpui_kit::AsyncApp| {
            // Process bursts of events in small batches, then cooperatively
            // yield back to the GPUI executor so paint/layout work is not
            // starved by a long stream of tiny updates.
            const UI_EVENT_BATCH_SIZE: usize = 32;

            loop {
                trace!("Waiting for UI event...");
                match rx.recv().await {
                    Ok(received_event) => {
                        trace!("UI event processing: Received event: {:?}", received_event);
                        gpui.process_ui_event_async(received_event, cx);

                        let mut processed_in_batch = 1;
                        while processed_in_batch < UI_EVENT_BATCH_SIZE {
                            match rx.try_recv() {
                                Ok(received_event) => {
                                    trace!(
                                        "UI event processing: Received batched event: {:?}",
                                        received_event
                                    );
                                    gpui.process_ui_event_async(received_event, cx);
                                    processed_in_batch += 1;
                                }
                                Err(async_channel::TryRecvError::Empty) => break,
                                Err(async_channel::TryRecvError::Closed) => return,
                            }
                        }

                        cx.background_executor()
                            .timer(std::time::Duration::from_millis(1))
                            .await;
                    }
                    Err(err) => {
                        warn!("Receive error: {}", err);
                        break;
                    }
                }
            }
        })
    }

    /// Apply tool results to the tool blocks of all messages, in one pass.
    fn apply_tool_results(&self, tool_results: &[ToolResultData], cx: &mut gpui_kit::AsyncApp) {
        if tool_results.is_empty() {
            return;
        }
        let by_id: HashMap<&str, &ToolResultData> = tool_results
            .iter()
            .map(|result| (result.tool_id.as_str(), result))
            .collect();
        self.update_all_messages(cx, |message_container, cx| {
            message_container.apply_tool_results(|tool_id| by_id.get(tool_id).copied(), cx);
        });
        self.load_shown_deferred_outputs(cx);
    }

    /// Ask for the outputs that shown tool blocks lack, in one request.
    fn load_shown_deferred_outputs(&self, cx: &mut gpui_kit::AsyncApp) {
        let Some(session_id) = self.current_session_id.lock().unwrap().clone() else {
            return;
        };
        let containers = self.message_queue.lock().unwrap().clone();
        let tool_ids: Vec<String> = containers
            .iter()
            .flat_map(|container| cx.update_entity(container, |c, cx| c.claim_deferred_outputs(cx)))
            .collect();
        if !tool_ids.is_empty() {
            self.cmd_load_tool_outputs(session_id, tool_ids);
        }
    }

    pub(crate) fn process_ui_event_async(&self, event: UiEvent, cx: &mut gpui_kit::AsyncApp) {
        match event {
            UiEvent::DisplayUserInput {
                content,
                attachments,
                node_id,
            } => {
                let old_len;
                {
                    let mut queue = self.message_queue.lock().unwrap();
                    old_len = queue.len();
                    let sid = self.current_session_id.lock().unwrap().clone();
                    let new_message = cx.new(|cx| {
                        let new_message = MessageContainer::with_role(MessageRole::User, cx);
                        new_message.set_session_id(sid);

                        // Set node_id for edit button support
                        new_message.set_node_id(node_id);

                        // Add text content if not empty
                        if !content.is_empty() {
                            new_message.add_text_block(&content, cx);
                        }

                        // Add attachments
                        for attachment in attachments {
                            match attachment {
                                code_assistant_core::persistence::DraftAttachment::Image {
                                    content,
                                    mime_type,
                                    ..
                                } => {
                                    new_message.add_image_block(&mime_type, &content, cx);
                                }
                                code_assistant_core::persistence::DraftAttachment::Text {
                                    content,
                                } => {
                                    new_message.add_text_block(&content, cx);
                                }
                                code_assistant_core::persistence::DraftAttachment::File {
                                    content,
                                    filename,
                                    ..
                                } => {
                                    let file_text = format!("File: {filename}\n{content}");
                                    new_message.add_text_block(&file_text, cx);
                                }
                                code_assistant_core::persistence::DraftAttachment::LineComments {
                                    comments,
                                } => {
                                    if !comments.is_empty() {
                                        let block =
                                            code_assistant_core::line_comments::render(&comments);
                                        new_message.add_text_block(&block, cx);
                                    }
                                }
                            }
                        }

                        new_message
                    });
                    queue.push(new_message.clone());
                    drop(queue);
                    self.recognize_wakeup(&new_message, cx);
                }

                // Sync ListState and reset pending message
                self.notify_messages_appended(old_len, cx);
                self.update_messages_view(cx, |messages_view, _cx| {
                    messages_view.update_pending_message(None);
                });
            }
            UiEvent::DisplayContextDivider { boundary, summary } => {
                let old_len;
                {
                    let mut queue = self.message_queue.lock().unwrap();
                    old_len = queue.len();
                    let sid = self.current_session_id.lock().unwrap().clone();
                    let new_message = cx.new(|cx| {
                        let message = MessageContainer::with_role(MessageRole::System, cx);
                        message.set_session_id(sid);
                        message.add_context_divider(boundary, summary.clone(), cx);
                        message
                    });
                    queue.push(new_message);
                }
                self.notify_messages_appended(old_len, cx);
            }

            UiEvent::AppendToTextBlock { content } => {
                // Since StreamingStarted ensures last container is Assistant, we can safely append
                self.update_last_message(cx, |message, cx| {
                    message.add_or_append_to_text_block(&content, cx)
                });
                self.auto_scroll_if_following(cx);
            }
            UiEvent::AppendToThinkingBlock { content } => {
                // Since StreamingStarted ensures last container is Assistant, we can safely append
                self.update_last_message(cx, |message, cx| {
                    message.add_or_append_to_thinking_block(&content, cx)
                });
                self.auto_scroll_if_following(cx);
            }
            UiEvent::StartTool { name, id } => {
                // Since StreamingStarted ensures last container is Assistant, we can safely add tool
                self.update_last_message(cx, |message, cx| {
                    message.add_tool_use_block(&name, &id, cx);
                });
                self.auto_scroll_if_following(cx);
            }

            UiEvent::UpdateToolParameter {
                tool_id,
                name,
                value,
                replace,
            } => {
                if replace {
                    warn!(
                        "GPUI event: replace tool parameter for tool_id='{}', param='{}', value_len={}",
                        tool_id,
                        name,
                        value.len()
                    );
                    self.update_all_messages(cx, |message, cx| {
                        message.replace_tool_parameter(&tool_id, &name, &value, cx);
                    });
                } else {
                    self.update_last_message(cx, |message, cx| {
                        message.add_or_update_tool_parameter(&tool_id, &name, &value, cx);
                    });
                }
                self.auto_scroll_if_following(cx);
            }

            UiEvent::UpdateToolStatus {
                tool_id,
                status,
                message,
                output,
                styled_output,
                duration_seconds,
                images,
            } => {
                // If the event doesn't carry styled output, check the cache
                // (populated when a display-only terminal is evicted).
                let styled_output =
                    styled_output.or_else(|| terminal::pool::take_cached_styled_output(&tool_id));
                let result = ToolResultData {
                    tool_id,
                    status,
                    message,
                    output,
                    styled_output,
                    duration_seconds,
                    images,
                    output_deferred: false,
                };
                self.update_all_messages(cx, |message_container, cx| {
                    message_container.update_tool_status(&result, cx);
                });
                self.auto_scroll_if_following(cx);
            }

            UiEvent::ToolOutputsLoaded {
                session_id,
                results,
            } => {
                // Asked for by a session no longer shown, whose tool IDs may
                // recur in this one.
                if !self.is_current_session(&session_id) {
                    debug!("Dropping tool outputs loaded for {session_id}");
                    return;
                }
                self.apply_tool_results(&results, cx);
                self.update_messages_view(cx, |view, cx| {
                    view.keep_tail_in_view();
                    cx.notify();
                });
            }

            UiEvent::EndTool { id } => {
                self.update_all_messages(cx, |message_container, cx| {
                    message_container.end_tool_use(&id, cx);
                });
                self.auto_scroll_if_following(cx);
            }
            UiEvent::HiddenToolCompleted => {
                // Mark that a hidden tool completed - message container handles paragraph breaks
                self.update_last_message(cx, |message, cx| {
                    message.mark_hidden_tool_completed(cx);
                });
                self.auto_scroll_if_following(cx);
            }

            UiEvent::UpdatePlan { plan } => {
                if let Ok(mut plan_guard) = self.plan_state.lock() {
                    *plan_guard = Some(plan);
                }
                cx.refresh();
            }
            UiEvent::SetMessages {
                messages,
                session_id,
                tool_results,
            } => {
                // Update current session ID if provided
                if let Some(ref session_id) = session_id {
                    *self.current_session_id.lock().unwrap() = Some(session_id.clone());
                    // Reset activity state when switching sessions - it will be updated by subsequent events
                    *self.current_session_activity_state.lock().unwrap() = None;
                    // A notice belongs to the run of the session it came from.
                    *self.answer_notice.lock().unwrap() = None;

                    // Clear any stop request for the new session to start fresh
                    self.session_stop_requests
                        .lock()
                        .unwrap()
                        .remove(session_id);

                    // Find the current project for this session and update MessagesView
                    let current_project = {
                        let sessions = self.chat_sessions.lock().unwrap();
                        sessions
                            .iter()
                            .find(|s| s.id == *session_id)
                            .map(|s| s.initial_project.clone())
                            .unwrap_or_else(String::new)
                    };

                    warn!("Using initial project: '{}'", current_project);

                    // Update MessagesView with current project and session ID

                    let session_id_for_messages = session_id.clone();
                    self.update_messages_view(cx, |messages_view, _cx| {
                        messages_view.set_current_project(current_project.clone());
                        messages_view.set_current_session_id(Some(session_id_for_messages));
                    });
                }

                // Clear existing messages
                {
                    let mut queue = self.message_queue.lock().unwrap();
                    queue.clear();
                }

                // Get current project for new containers
                let current_project = if let Some(ref session_id) = session_id {
                    let sessions = self.chat_sessions.lock().unwrap();
                    sessions
                        .iter()
                        .find(|s| s.id == *session_id)
                        .map(|s| s.initial_project.clone())
                        .unwrap_or_else(String::new)
                } else {
                    String::new()
                };

                // Process message data — each MessageData gets its own container.
                // This ensures the virtual list has fine-grained items (one per
                // LLM request/node) so that GPUI's list virtualization can skip
                // off-screen items efficiently.
                let mut added = Vec::new();
                for message_data in messages {
                    let current_container = {
                        let mut queue = self.message_queue.lock().unwrap();

                        // Always create a new container per message (each MessageData
                        // corresponds to one persisted node / LLM request).
                        let container =
                            cx.new(|cx| MessageContainer::with_role(message_data.role.clone(), cx));

                        let node_id = message_data.node_id;
                        let branch_info = message_data.branch_info.clone();
                        let sid = session_id.clone();
                        self.update_container(&container, cx, |container, _cx| {
                            container.set_current_project(current_project.clone());
                            container.set_node_id(node_id);
                            container.set_branch_info(branch_info);
                            container.set_session_id(sid);
                        });

                        queue.push(container.clone());
                        container
                    }; // Lock is released here

                    // Process fragments into the current container
                    self.process_fragments_for_container(
                        &current_container,
                        message_data.fragments,
                        cx,
                    );
                    added.push(current_container);
                }

                // Apply tool results to update tool blocks with their execution results
                self.apply_tool_results(&tool_results, cx);
                for container in &added {
                    self.recognize_wakeup(container, cx);
                }

                // Ensure we always end with an Assistant container
                // This is crucial for sessions that are waiting for responses or actively running agents
                {
                    let mut queue = self.message_queue.lock().unwrap();
                    let needs_assistant_container = if let Some(last) = queue.last() {
                        cx.update_entity(last, |message, _cx| message.is_user_message())
                    } else {
                        true // Empty queue needs an assistant container
                    };

                    if needs_assistant_container {
                        let assistant_container =
                            cx.new(|cx| MessageContainer::with_role(MessageRole::Assistant, cx));
                        let sid = session_id.clone();
                        self.update_container(&assistant_container, cx, |c, _cx| {
                            c.set_session_id(sid);
                        });
                        queue.push(assistant_container);
                    }
                }

                self.notify_messages_reset(cx);
            }

            UiEvent::AppendMessages {
                messages,
                tool_results,
            } => {
                // Incremental update: append new messages without clearing existing ones.
                // Deduplicate by node_id to avoid double-appending messages that the UI
                // already has (e.g. due to race between agent Idle transition and
                // file-watcher debounce — the streaming container already has the
                // pre-allocated node_id).
                let existing_node_ids: std::collections::HashSet<
                    code_assistant_core::persistence::NodeId,
                > = {
                    let queue = self.message_queue.lock().unwrap();
                    queue
                        .iter()
                        .filter_map(|container| cx.update_entity(container, |c, _cx| c.node_id()))
                        .collect()
                };

                let messages: Vec<_> = messages
                    .into_iter()
                    .filter(|msg| match msg.node_id {
                        Some(id) if existing_node_ids.contains(&id) => {
                            debug!("AppendMessages: skipping duplicate node_id {}", id);
                            false
                        }
                        _ => true,
                    })
                    .collect();
                if messages.is_empty() && tool_results.is_empty() {
                    return;
                }

                let old_len = self.message_queue.lock().unwrap().len();

                let current_project = {
                    let sid = self.current_session_id.lock().unwrap().clone();
                    if let Some(ref session_id) = sid {
                        let sessions = self.chat_sessions.lock().unwrap();
                        sessions
                            .iter()
                            .find(|s| s.id == *session_id)
                            .map(|s| s.initial_project.clone())
                            .unwrap_or_default()
                    } else {
                        String::new()
                    }
                };

                let session_id = self.current_session_id.lock().unwrap().clone();

                let mut added = Vec::new();
                for message_data in messages {
                    let current_container = {
                        let mut queue = self.message_queue.lock().unwrap();

                        // Always create a new container per message (each MessageData
                        // corresponds to one persisted node / LLM request).
                        let container =
                            cx.new(|cx| MessageContainer::with_role(message_data.role.clone(), cx));

                        let node_id = message_data.node_id;
                        let branch_info = message_data.branch_info.clone();
                        let sid = session_id.clone();
                        self.update_container(&container, cx, |container, _cx| {
                            container.set_current_project(current_project.clone());
                            container.set_node_id(node_id);
                            container.set_branch_info(branch_info);
                            container.set_session_id(sid);
                        });

                        queue.push(container.clone());
                        container
                    };

                    self.process_fragments_for_container(
                        &current_container,
                        message_data.fragments,
                        cx,
                    );
                    added.push(current_container);
                }

                // Apply tool results
                self.apply_tool_results(&tool_results, cx);
                for container in &added {
                    self.recognize_wakeup(container, cx);
                }

                self.notify_messages_appended(old_len, cx);
            }

            UiEvent::StreamingStarted {
                request_id,
                node_id,
            } => {
                // Finish any open thinking blocks in the previous container.
                // After the restructuring (one container per LLM request), a
                // thinking block in container A would never be completed if the
                // next text/tool fragment arrives in a new container B, because
                // finish_any_thinking_blocks only operates within the same
                // container.
                self.update_last_message(cx, |message, cx| {
                    message.finish_any_thinking_blocks(cx);
                });

                let old_len;
                {
                    let mut queue = self.message_queue.lock().unwrap();
                    old_len = queue.len();

                    // Check if the last container is an empty assistant container
                    // that we can reuse (e.g. pre-allocated by SetMessages).
                    let reuse_last = queue.last().is_some_and(|last| {
                        cx.update_entity(last, |c, _cx| !c.is_user_message() && c.is_empty())
                    });

                    if reuse_last {
                        // Reuse the existing empty assistant container
                        let last = queue.last().unwrap().clone();
                        drop(queue);
                        self.update_container(&last, cx, |container, cx| {
                            container.set_current_request_id(request_id);
                            container.set_node_id(Some(node_id));
                            cx.notify();
                        });
                        return;
                    }

                    // Create a new assistant container for this streaming request.
                    // Each LLM request maps to one list item, enabling effective
                    // virtualized scrolling.
                    let sid = self.current_session_id.lock().unwrap().clone();
                    let assistant_container = cx.new(|cx| {
                        let container = MessageContainer::with_role(MessageRole::Assistant, cx);
                        container.set_current_request_id(request_id);
                        container.set_node_id(Some(node_id));
                        container.set_session_id(sid);
                        container
                    });
                    queue.push(assistant_container);
                }

                // Sync ListState if we pushed a new container
                self.notify_messages_appended(old_len, cx);
            }
            UiEvent::StreamingStopped {
                id,
                cancelled,
                error: _,
            } => {
                if cancelled {
                    self.update_all_messages(cx, |message_container, cx| {
                        message_container.remove_blocks_with_request_id(id, cx);
                    });
                    self.remove_empty_containers(cx);
                } else {
                    // Finish any open thinking blocks when streaming ends normally.
                    // This handles the edge case where the LLM response ends after
                    // thinking without producing text or tool calls.
                    self.update_last_message(cx, |message, cx| {
                        message.finish_any_thinking_blocks(cx);
                    });
                }
            }
            UiEvent::RollbackStreaming { id } => {
                // Discard all blocks produced by the failed request so the retry
                // starts with a clean slate (same mechanism as cancellation).
                self.update_all_messages(cx, |message_container, cx| {
                    message_container.remove_blocks_with_request_id(id, cx);
                });
                self.remove_empty_containers(cx);
            }
            UiEvent::RefreshChatList => {
                debug!("UI: RefreshChatList event received");
                self.cmd_refresh_chat_list();
            }
            UiEvent::UpdateChatList { sessions } => {
                debug!(
                    "UI: UpdateChatList event received with {} sessions",
                    sessions.len()
                );
                // Update local cache
                self.set_chat_sessions(sessions.clone());
                let _current_session_id = self.current_session_id.lock().unwrap().clone();

                // Refresh all windows to trigger re-render with new chat data
                debug!("UI: Refreshing windows for chat list update");
                cx.refresh();
            }

            UiEvent::ClearMessages => {
                debug!("UI: ClearMessages event");
                {
                    let mut queue = self.message_queue.lock().unwrap();
                    queue.clear();
                }
                self.notify_messages_reset(cx);
            }

            UiEvent::UpdateSessionMetadata { metadata } => {
                debug!(
                    "UI: UpdateSessionMetadata event for session {}",
                    metadata.id
                );
                // Update the specific session in our local cache
                {
                    let mut sessions = self.chat_sessions.lock().unwrap();
                    if let Some(existing_session) =
                        sessions.iter_mut().find(|s| s.id == metadata.id)
                    {
                        *existing_session = metadata.clone();
                        debug!("Updated existing session metadata for {}", metadata.id);
                    } else {
                        // Session not found in cache, add it (shouldn't normally happen)
                        sessions.push(metadata.clone());
                        debug!("Added new session metadata for {}", metadata.id);
                    }
                }

                // If this is the current session, update the current project for parameter filtering

                // Checked up front: the lock must not be held while views
                // update (and, in tests, render synchronously).
                if self.is_current_session(&metadata.id) {
                    // Store last_usage for the current session in a stable location
                    // (not in chat_sessions, which can be overwritten by stale disk data)
                    *self.current_session_last_usage.lock().unwrap() =
                        Some(metadata.last_usage.clone());
                    *self.current_session_total_usage.lock().unwrap() =
                        Some(metadata.total_usage.clone());

                    // Update MessagesView with current project
                    self.update_messages_view(cx, |messages_view, _cx| {
                        messages_view.set_current_project(metadata.initial_project.clone());
                    });

                    // Update all MessageContainers with current project
                    self.update_all_messages(cx, |container, _cx| {
                        container.set_current_project(metadata.initial_project.clone());
                    });
                }

                // Update the project sidebar entity specifically
                let persisted = self.persisted_projects.lock().unwrap().clone();
                self.update_project_sidebar(cx, |sidebar, cx| {
                    sidebar.set_persisted_projects(persisted, cx);
                    // Get updated sessions list. Before the first listing it
                    // holds only the sessions loaded so far; the flag is read
                    // first, as it is set after the listing is stored.
                    let listed = self.chat_sessions_loaded();
                    let updated_sessions = self.chat_sessions.lock().unwrap().clone();
                    let lifecycles = self.session_lifecycles.lock().unwrap().clone();
                    sidebar.update_sessions(updated_sessions, lifecycles, listed, cx);
                    cx.notify();
                });
                debug!("UI: Updated project sidebar for session metadata change");
            }
            UiEvent::UpdateSessionLifecycle {
                session_id,
                lifecycle,
            } => {
                self.session_lifecycles
                    .lock()
                    .unwrap()
                    .insert(session_id.clone(), lifecycle.clone());
                self.update_project_sidebar(cx, |sidebar, cx| {
                    sidebar.update_session_lifecycle(session_id, lifecycle, cx);
                });
            }
            UiEvent::UpdateArmedWakeups {
                session_id,
                wakeups,
            } => {
                let next = wakeups.first().map(|wakeup| wakeup.fires_at);
                self.update_project_sidebar(cx, |sidebar, cx| {
                    sidebar.update_session_wakeup(session_id.clone(), next, cx);
                });
                if self.is_current_session(&session_id) {
                    self.update_messages_view(cx, |view, cx| {
                        view.set_armed_wakeups(wakeups, cx);
                    });
                }
            }
            UiEvent::UpdateActiveMonitors {
                session_id,
                monitors,
            } => {
                self.update_project_sidebar(cx, |sidebar, cx| {
                    sidebar.update_session_monitors(session_id.clone(), monitors.len(), cx);
                });
                if self.is_current_session(&session_id) {
                    self.update_messages_view(cx, |view, cx| {
                        view.set_active_monitors(monitors, cx);
                    });
                }
            }
            UiEvent::SuggestedCommandFinished { tool_id, exit_code } => {
                crate::tool_cards::suggest_command_card::record_result(&tool_id, exit_code);
                self.update_all_messages(cx, |message_container, cx| {
                    message_container.refresh_tool_block(&tool_id, cx);
                });
            }
            UiEvent::UpdateRunningSubAgents { session_id, agents } => {
                if self.is_current_session(&session_id) {
                    self.update_messages_view(cx, |view, cx| {
                        view.set_running_sub_agents(agents, cx);
                    });
                }
            }
            UiEvent::UpdateSessionActivityState {
                session_id,
                activity_state,
            } => {
                debug!(
                    "UI: UpdateSessionActivityState for session {} → {:?}",
                    session_id, activity_state
                );

                // Update the project sidebar
                let awaiting = self.sessions_awaiting_user();
                self.update_project_sidebar(cx, |sidebar, cx| {
                    sidebar.update_single_session_activity_state(
                        session_id.clone(),
                        activity_state.clone(),
                        cx,
                    );
                    sidebar.set_awaiting_user(awaiting, cx);
                });
                // The viewed session's agent stopped under the user's eyes:
                // that counts as having seen the result.
                if activity_state
                    == code_assistant_core::session::instance::SessionActivityState::Idle
                    && self.get_current_session_id().as_deref() == Some(session_id.as_str())
                {
                    self.cmd_mark_session_visited(session_id.clone());
                }

                // Update current session activity state for messages view
                if self.is_current_session(&session_id) {
                    *self.current_session_activity_state.lock().unwrap() =
                        Some(activity_state.clone());

                    // Show/clear error banner based on session error state.
                    // This ensures the banner appears immediately when the
                    // currently viewed session enters the Errored state, and
                    // clears when it transitions away (e.g. new agent starts).
                    if let code_assistant_core::session::instance::SessionActivityState::Errored {
                        message,
                    } = &activity_state
                    {
                        *self.current_error.lock().unwrap() = Some(message.clone());
                    } else if activity_state
                        == code_assistant_core::session::instance::SessionActivityState::Idle
                    {
                        // A run that ended with a cut-off answer says so;
                        // otherwise the banner clears as for any other state.
                        *self.current_error.lock().unwrap() =
                            self.answer_notice.lock().unwrap().take();
                    } else {
                        // Clear any session error when state moves away from Errored
                        // (but only if the current error came from this session —
                        // we check by seeing if there's an error at all; backend
                        // errors are also stored here but those are transient and
                        // would have been cleared by now).
                        *self.current_error.lock().unwrap() = None;
                    }

                    cx.refresh();
                }
            }
            UiEvent::UpdatePendingMessage { message } => {
                debug!("UI: UpdatePendingMessage event with message: {:?}", message);
                // Update MessagesView's pending message
                self.update_messages_view(cx, |messages_view, cx| {
                    messages_view.update_pending_message(message.clone());
                    cx.notify();
                });
                // Refresh UI to trigger re-render
                cx.refresh();
            }
            UiEvent::AddImage { media_type, data } => {
                // Add image to the last message container
                self.update_last_message(cx, |message, cx| {
                    message.add_image_block(media_type, data, cx);
                });
            }

            UiEvent::AppendToolOutput { tool_id, chunk } => {
                // Append tool output to the last message container
                self.update_last_message(cx, |message, cx| {
                    message.append_tool_output(tool_id, chunk, cx);
                });
                // Terminal card height grows as new output lines arrive;
                // keep the chat scrolled to the bottom when following.
                self.auto_scroll_if_following(cx);
            }

            UiEvent::AttachToolTerminal { tool_id } => {
                // A backend terminal exists for this tool — create the
                // card's display terminal even before any output arrives,
                // so silent commands (e.g. `sleep`) get a running card
                // with a working stop button instead of a skeleton.
                let session_id = self
                    .current_session_id
                    .lock()
                    .unwrap()
                    .clone()
                    .unwrap_or_default();
                crate::terminal::pool::ensure_display_terminal(&session_id, &tool_id, cx);
                self.auto_scroll_if_following(cx);
            }

            UiEvent::AppendToolTerminalOutput { tool_id, bytes } => {
                // Raw ANSI bytes stream into a display-only terminal that
                // the tool card picks up from the pool — live colored
                // output without a GPUI-side PTY.
                let session_id = self
                    .current_session_id
                    .lock()
                    .unwrap()
                    .clone()
                    .unwrap_or_default();
                crate::terminal::pool::feed_display_terminal(&session_id, &tool_id, &bytes, cx);
                self.auto_scroll_if_following(cx);
            }

            UiEvent::SetToolTerminalExited { tool_id, exit_code } => {
                // Mark the display-only terminal finished so the card stops
                // showing the running spinner and stop button.
                crate::terminal::pool::mark_display_terminal_exited(&tool_id, exit_code, cx);
            }

            UiEvent::AnswerCutOff { message } => {
                // Shown in the error banner when the run ends (the session's
                // activity state clears the banner); not an error state, so
                // closing the banner only hides it.
                *self.answer_notice.lock().unwrap() = Some(message);
            }
            UiEvent::DisplayError { message } => {
                debug!("UI: DisplayError event with message: {}", message);
                // Store the error message in state
                *self.current_error.lock().unwrap() = Some(message);
                // Refresh UI to show the error popover
                cx.refresh();
            }
            UiEvent::ClearError => {
                debug!("UI: ClearError event");
                // Clear the error message from state
                *self.current_error.lock().unwrap() = None;

                // If the current session is in Errored state, tell the backend
                // to reset it to Idle so the sidebar icon disappears and the
                // error doesn't reappear on next session switch.
                let is_session_errored = self
                    .current_session_activity_state
                    .lock()
                    .unwrap()
                    .as_ref()
                    .is_some_and(|s| {
                        matches!(
                            s,
                            code_assistant_core::session::instance::SessionActivityState::Errored { .. }
                        )
                    });
                if is_session_errored
                    && let Some(session_id) = self.current_session_id.lock().unwrap().clone()
                {
                    self.cmd_clear_session_error(session_id);
                }

                // Refresh UI to hide the error popover
                cx.refresh();
            }
            UiEvent::ShowTransientStatus { message } => {
                debug!("UI: ShowTransientStatus: {}", message);
                *self.transient_status.lock().unwrap() = Some(message);
                cx.refresh();

                // Schedule auto-dismiss after 3 seconds via a background thread
                // that sends ClearTransientStatus back through the event channel.
                let sender = self.event_sender.clone();
                std::thread::spawn(move || {
                    std::thread::sleep(std::time::Duration::from_secs(3));
                    let _ = sender.try_send(UiEvent::ClearTransientStatus);
                });
            }
            UiEvent::ClearTransientStatus => {
                *self.transient_status.lock().unwrap() = None;
                cx.refresh();
            }
            UiEvent::StartReasoningSummaryItem => {
                self.update_last_message(cx, |message, cx| {
                    message.start_reasoning_summary_item(cx);
                });
            }
            UiEvent::AppendReasoningSummaryDelta { delta } => {
                self.update_last_message(cx, |message, cx| {
                    message.append_reasoning_summary_delta(delta, cx);
                });
            }
            UiEvent::CompleteReasoning => {
                self.update_last_message(cx, |message, cx| {
                    message.complete_reasoning(None, cx);
                });
            }

            UiEvent::UpdateCurrentModel { model_name } => {
                debug!("UI: UpdateCurrentModel event with model: {}", model_name);
                // Store the current model
                *self.current_model.lock().unwrap() = Some(model_name);
                // Refresh UI to update the model selector
                cx.refresh();
            }
            UiEvent::UpdateEffort { choice } => {
                debug!(
                    "UI: UpdateEffort event with selection {:?}",
                    choice.selected
                );
                *self.current_effort.lock().unwrap() = choice;
                cx.refresh();
            }
            UiEvent::UpdateAllowedModels { models } => {
                debug!("UI: UpdateAllowedModels event with {} models", models.len());
                *self.allowed_models.lock().unwrap() = Some(models);
                self.config_generation
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                cx.refresh();
            }
            UiEvent::UpdateSandboxPolicy { policy } => {
                debug!("UI: UpdateSandboxPolicy event with policy: {:?}", policy);
                *self.current_sandbox_policy.lock().unwrap() = Some(policy.clone());
                cx.refresh();
            }
            UiEvent::UpdatePermissionTier { tier } => {
                debug!("UI: UpdatePermissionTier event with tier: {:?}", tier);
                *self.current_permission_tier.lock().unwrap() = Some(tier);
                cx.refresh();
            }
            UiEvent::UpdateMcpServers { servers } => {
                debug!(
                    "UI: UpdateMcpServers event with {} server(s)",
                    servers.len()
                );
                *self.current_mcp_servers.lock().unwrap() = servers;
                cx.refresh();
            }
            UiEvent::McpServerStatusChanged { statuses } => {
                *self.mcp_server_statuses.lock().unwrap() = statuses;
                cx.refresh();
            }
            UiEvent::McpLoginsRequested { servers } => {
                *self.mcp_login_requests.lock().unwrap() = servers;
                cx.refresh();
            }
            UiEvent::UpdateBuiltinTools { groups } => {
                debug!(
                    "UI: UpdateBuiltinTools event with {} group(s)",
                    groups.len()
                );
                *self.current_builtin_tools.lock().unwrap() = groups;
                cx.refresh();
            }
            // The browser panel subscribes to these itself.
            UiEvent::BrowsersChanged { .. } => {}
            // State tracked by the event bridge; the main screen renders the
            // prompt and the sidebar flags the asking session.
            UiEvent::RequestToolPermission { .. }
            | UiEvent::ToolPermissionRequestResolved { .. }
            | UiEvent::RequestUserQuestions { .. }
            | UiEvent::UserQuestionsResolved { .. } => {
                let awaiting = self.sessions_awaiting_user();
                self.update_project_sidebar(cx, |sidebar, cx| {
                    sidebar.set_awaiting_user(awaiting, cx);
                });
                cx.refresh();
            }
            UiEvent::RequestNewContextTarget { .. }
            | UiEvent::NewContextTargetResolved { .. }
            | UiEvent::HandoffPrepared { .. }
            | UiEvent::DraftReturned { .. } => cx.refresh(),
            UiEvent::SessionHandedOff { .. } => {}
            UiEvent::UpdateWorktreeData {
                worktrees,
                current_worktree_path,
                is_git_repo,
            } => {
                debug!(
                    "UI: UpdateWorktreeData event — {} worktrees, current_path={:?}, is_git_repo={}",
                    worktrees.len(),
                    current_worktree_path,
                    is_git_repo
                );
                *self.current_worktree_data.lock().unwrap() = Some(WorktreeData {
                    worktrees,
                    current_worktree_path,
                    is_git_repo,
                });
                cx.refresh();
            }

            // A pure notification — the command layer already mirrored the
            // review listing into the Gpui global.
            UiEvent::UpdateReviewFiles => {
                cx.refresh();
            }

            // The pull request views read again what changed.
            UiEvent::PullRequestChanged { pr, part } => cx.update(|cx| {
                pull_request::bus::report(
                    pull_request::bus::PullRequestEvent::Changed { pr, part },
                    cx,
                )
            }),
            UiEvent::PullRequestListChanged { repo } => cx.update(|cx| {
                pull_request::bus::report(
                    pull_request::bus::PullRequestEvent::ListChanged { repo },
                    cx,
                )
            }),

            UiEvent::RefreshCurrentSession { session_id } => {
                // Another process modified the session file on disk.
                // Use incremental refresh which diffs the active path and only
                // appends new messages (no-op if we wrote the change ourselves).
                debug!("UI: RefreshCurrentSession for {session_id}");
                let current = self.current_session_id.lock().unwrap().clone();
                if current.as_deref() == Some(session_id.as_str()) {
                    self.cmd_refresh_session(session_id);
                }
            }

            // Resource events - logged for now, can be extended for features like "follow mode"
            UiEvent::ResourceLoaded { project, path } => {
                trace!(
                    "UI: ResourceLoaded event - project: {}, path: {}",
                    project,
                    path.display()
                );
            }
            UiEvent::ResourceWritten { project, path } => {
                trace!(
                    "UI: ResourceWritten event - project: {}, path: {}",
                    project,
                    path.display()
                );
            }
            UiEvent::DirectoryListed { project, path } => {
                trace!(
                    "UI: DirectoryListed event - project: {}, path: {}",
                    project,
                    path.display()
                );
            }
            UiEvent::ResourceDeleted { project, path } => {
                trace!(
                    "UI: ResourceDeleted event - project: {}, path: {}",
                    project,
                    path.display()
                );
            }

            // === Session Branching Events ===
            UiEvent::MessageEditReady {
                content,
                attachments,
                edit,
                messages,
                tool_results,
            } => {
                debug!(
                    "UI: MessageEditReady event - content len: {}, attachments: {}, edit: {:?}, {} messages",
                    content.len(),
                    attachments.len(),
                    edit,
                    messages.len()
                );

                // Get current session_id without holding lock during SetMessages processing
                let session_id = self.current_session_id.lock().unwrap().clone();

                // Get current project for new containers
                let current_project = if let Some(ref session_id) = session_id {
                    let sessions = self.chat_sessions.lock().unwrap();
                    sessions
                        .iter()
                        .find(|s| s.id == *session_id)
                        .map(|s| s.initial_project.clone())
                        .unwrap_or_default()
                } else {
                    String::new()
                };

                // Clear existing messages and rebuild with truncated set
                // (Inline version of SetMessages logic to avoid recursive call)
                {
                    let mut queue = self.message_queue.lock().unwrap();
                    queue.clear();
                }

                // Update MessagesView with current project and session ID
                if let Some(ref session_id) = session_id {
                    let session_id_for_messages = session_id.clone();
                    self.update_messages_view(cx, |messages_view, _cx| {
                        messages_view.set_current_project(current_project.clone());
                        messages_view.set_current_session_id(Some(session_id_for_messages));
                    });
                }

                // Process message data
                let mut added = Vec::new();
                for message_data in messages {
                    let current_container = {
                        let mut queue = self.message_queue.lock().unwrap();

                        // Always create a new container per message (each MessageData
                        // corresponds to one persisted node / LLM request).
                        let container =
                            cx.new(|cx| MessageContainer::with_role(message_data.role.clone(), cx));

                        let node_id = message_data.node_id;
                        let branch_info = message_data.branch_info.clone();
                        let sid = session_id.clone();
                        self.update_container(&container, cx, |container, _cx| {
                            container.set_current_project(current_project.clone());
                            container.set_node_id(node_id);
                            container.set_branch_info(branch_info);
                            container.set_session_id(sid);
                        });

                        queue.push(container.clone());
                        container
                    };

                    self.process_fragments_for_container(
                        &current_container,
                        message_data.fragments,
                        cx,
                    );
                    added.push(current_container);
                }

                // Apply tool results
                self.apply_tool_results(&tool_results, cx);
                for container in &added {
                    self.recognize_wakeup(container, cx);
                }

                // Ensure we end with an Assistant container for the edit response
                {
                    let mut queue = self.message_queue.lock().unwrap();
                    let needs_assistant_container = if let Some(last) = queue.last() {
                        cx.update_entity(last, |message, _cx| message.is_user_message())
                    } else {
                        true
                    };

                    if needs_assistant_container {
                        let assistant_container =
                            cx.new(|cx| MessageContainer::with_role(MessageRole::Assistant, cx));
                        let sid = session_id.clone();
                        self.update_container(&assistant_container, cx, |c, _cx| {
                            c.set_session_id(sid);
                        });
                        queue.push(assistant_container);
                    }
                }

                // Sync ListState with fully rebuilt queue
                self.notify_messages_reset(cx);

                // Store pending edit state for RootView to pick up on refresh
                self.set_pending_edit(PendingEdit {
                    content,
                    attachments,
                    edit,
                });

                // Refresh UI to trigger RootView to process the pending edit
                cx.refresh();
            }
            UiEvent::UpdateBranchInfo {
                node_id,
                branch_info,
            } => {
                debug!(
                    "UI: UpdateBranchInfo for node {} with {} siblings",
                    node_id,
                    branch_info.sibling_ids.len()
                );

                // Find the message container with this node_id and update its branch_info
                let queue = self.message_queue.lock().unwrap();
                for container in queue.iter() {
                    let container_node_id = cx.update_entity(container, |c, _cx| c.node_id());

                    if container_node_id == Some(node_id) {
                        let branch_info_clone = branch_info.clone();
                        self.update_container(container, cx, |c, _cx| {
                            c.set_branch_info(Some(branch_info_clone));
                        });
                        break;
                    }
                }

                cx.refresh();
            }

            UiEvent::VoiceStatusChanged { status } => {
                // A failure shows in the title bar's voice controls, not in
                // the error popover: that belongs to the viewed session.
                self.apply_voice_status(status);
                cx.refresh();
            }
            UiEvent::VoiceTranscript { entry } => {
                self.append_voice_transcript(entry);
                cx.refresh();
            }
            UiEvent::UpdateStateChanged { state } => {
                self.apply_update_state(state);
                cx.refresh();
            }
            UiEvent::ConfigChanged => {
                debug!("UI: ConfigChanged event — config files modified on disk");
                self.refresh_voice_configured();
                self.config_generation
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);

                // If no model is selected yet, try to resolve one from the
                // updated config (e.g. after onboarding sets a default).
                let current = self.current_model.lock().unwrap().clone();
                // New sessions pick the default up by themselves.
                if (current.is_none() || current.as_deref() == Some(""))
                    && let Some(default_model) =
                        code_assistant_core::session::default_model::configured_default_model()
                {
                    *self.current_model.lock().unwrap() = Some(default_model.clone());
                    if let Some(session_id) = self.current_session_id.lock().unwrap().clone() {
                        self.cmd_switch_model(session_id, default_model);
                    }
                }

                cx.refresh();
            }

            UiEvent::PersistUiState => {
                // Cancel any pending save task and start a new one with a debounce
                // delay.  When the timer fires, dirty entries are taken from the
                // store and written on a background thread.
                let ui_state = self.ui_state.clone();
                let task = cx.spawn(async move |cx: &mut gpui_kit::AsyncApp| {
                    cx.background_executor()
                        .timer(shared::ui_state::debounce_duration())
                        .await;
                    let writes = ui_state.lock().unwrap().take_dirty();
                    if !writes.is_empty() {
                        cx.background_spawn(async move { writes.write() }).await;
                    }
                });
                *self.ui_state_save_task.lock().unwrap() = Some(task);
            }
        }
    }

    /// Process display fragments and add them to a message container
    fn process_fragments_for_container(
        &self,
        container: &Entity<MessageContainer>,
        fragments: Vec<DisplayFragment>,
        cx: &mut gpui_kit::AsyncApp,
    ) {
        for fragment in fragments {
            match fragment {
                DisplayFragment::PlainText(text) => {
                    self.update_container(container, cx, |container, cx| {
                        container.add_or_append_to_text_block(text, cx);
                    });
                }

                DisplayFragment::ThinkingText {
                    text,
                    duration_seconds,
                } => {
                    self.update_container(container, cx, |container, cx| {
                        container.add_or_append_to_thinking_block_with_duration(
                            text,
                            duration_seconds,
                            cx,
                        );
                    });
                }

                DisplayFragment::ToolName {
                    name,
                    id,
                    duration_seconds,
                } => {
                    self.update_container(container, cx, |container, cx| {
                        container.add_tool_use_block_with_duration(name, id, duration_seconds, cx);
                    });
                }
                DisplayFragment::ToolParameter {
                    name,
                    value,
                    tool_id,
                } => {
                    self.update_container(container, cx, |container, cx| {
                        container.add_or_update_tool_parameter(tool_id, name, value, cx);
                    });
                }
                DisplayFragment::ToolEnd { id } => {
                    self.update_container(container, cx, |container, cx| {
                        container.end_tool_use(id, cx);
                    });
                }
                DisplayFragment::Image { media_type, data } => {
                    self.update_container(container, cx, |container, cx| {
                        container.add_image_block(media_type, data, cx);
                    });
                }
                DisplayFragment::ContextDivider { boundary, summary } => {
                    self.update_container(container, cx, |container, cx| {
                        container.add_context_divider(boundary, summary.clone(), cx);
                    });
                }
                // Shown through the session's activity state
                DisplayFragment::ReasoningStarted => {}
                DisplayFragment::ReasoningSummaryStart => {
                    self.update_container(container, cx, |container, cx| {
                        container.start_reasoning_summary_item(cx);
                    });
                }
                DisplayFragment::ReasoningSummaryDelta(delta) => {
                    self.update_container(container, cx, |container, cx| {
                        container.append_reasoning_summary_delta(delta, cx);
                    });
                }
                DisplayFragment::ToolOutput { tool_id, chunk } => {
                    self.update_container(container, cx, |container, cx| {
                        container.append_tool_output(tool_id, chunk, cx);
                    });
                }

                DisplayFragment::ToolTerminalOutput { tool_id, bytes } => {
                    // Replay raw terminal output into the card's
                    // display-only terminal (e.g. reconnecting to a session
                    // with an in-flight command).
                    let session_id = self
                        .current_session_id
                        .lock()
                        .unwrap()
                        .clone()
                        .unwrap_or_default();

                    crate::terminal::pool::feed_display_terminal(&session_id, &tool_id, &bytes, cx);
                }

                DisplayFragment::ToolTerminalExited { tool_id, exit_code } => {
                    crate::terminal::pool::mark_display_terminal_exited(&tool_id, exit_code, cx);
                }

                DisplayFragment::ToolTerminal { tool_id, .. } => {
                    // Replay of the terminal-attached signal (e.g.
                    // reconnecting while a command is still running):
                    // make sure the card has its display terminal even if
                    // the command hasn't produced output.
                    let session_id = self
                        .current_session_id
                        .lock()
                        .unwrap()
                        .clone()
                        .unwrap_or_default();
                    crate::terminal::pool::ensure_display_terminal(&session_id, &tool_id, cx);
                }

                DisplayFragment::ReasoningComplete { duration_seconds } => {
                    self.update_container(container, cx, |container, cx| {
                        container.complete_reasoning(duration_seconds, cx);
                    });
                }
                DisplayFragment::HiddenToolCompleted => {
                    self.update_container(container, cx, |container, cx| {
                        container.mark_hidden_tool_completed(cx);
                    });
                }
            }
        }
    }

    /// If `message` is a wakeup message, mark it as one, and mark the
    /// `schedule_wakeup` block it answers as fired when that is in the turn
    /// the message follows. Expects the tool results before `message` to be
    /// applied: the block is found by the wakeup id in its result.
    fn recognize_wakeup(&self, message: &Entity<MessageContainer>, cx: &mut gpui_kit::AsyncApp) {
        let Some(mut wakeup) = cx.update_entity(message, |message, cx| message.parse_wakeup(cx))
        else {
            return;
        };
        let queue = self.message_queue.lock().unwrap().clone();
        let Some(position) = queue.iter().position(|c| c == message) else {
            return;
        };
        for container in queue[..position].iter().rev() {
            match cx.update_entity(container, |c, cx| c.link_wakeup(&wakeup, cx)) {
                WakeupLink::Linked => {
                    wakeup.linked = true;
                    break;
                }
                WakeupLink::TurnBoundary => break,
                WakeupLink::NotHere => {}
            }
        }
        cx.update_entity(message, |message, _| message.set_wakeup(wakeup));
    }
}
