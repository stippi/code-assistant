//! One authorization/invocation/commit pipeline. Scheduling only decides
//! which adjacent invocations may overlap; it does not change their hooks,
//! permission checks, input correction or persistence semantics.
use super::*;
use crate::execution::RuntimeToolOutput;
use futures::{FutureExt, StreamExt, stream::FuturesUnordered};
use std::time::{Duration, Instant};
use tools_core::AnyOutput;

/// How long a running tool may still take after the run was stopped. Tools
/// that stop on their own (a sub-agent, an interrupted command) finish within
/// it; a tool that hangs is abandoned afterwards, so a stop never waits on it.
pub(crate) const STOP_GRACE: Duration = Duration::from_secs(3);

struct Invocation {
    request: ToolRequest,
    registry: Arc<ToolRegistry>,
    command_executor: Arc<dyn CommandExecutor>,
    permission_handler: Option<Arc<dyn PermissionMediator>>,
    permissions: ToolPermissions,
    cancellation: tools_core::RunCancellation,
    session_id: Option<String>,
    services: Box<dyn Any + Send>,
    detached: bool,
}

struct Completion {
    original: ToolRequest,
    execution: ToolExecution,
    services: Option<Box<dyn Any + Send>>,
    started_at: Option<SystemTime>,
    duration: Option<f64>,
    intercepted: bool,
}

impl Completion {
    fn runtime(request: &ToolRequest, output: RuntimeToolOutput) -> Self {
        Self {
            original: request.clone(),
            execution: ToolExecution {
                tool_request: request.clone(),
                result: Box::new(output),
                spilled: None,
            },
            services: None,
            started_at: None,
            duration: None,
            intercepted: false,
        }
    }
}

impl Invocation {
    async fn run(mut self) -> Completion {
        let original = self.request.clone();
        let started_at = SystemTime::now();
        let start = Instant::now();
        let result = if self.cancellation.is_cancelled() {
            Ok(
                Box::new(RuntimeToolOutput::not_started("The run was cancelled."))
                    as Box<dyn AnyOutput>,
            )
        } else {
            let mut context = ToolContext {
                command_executor: self.command_executor.as_ref(),
                tool_id: Some(self.request.id.clone()),
                session_id: self.session_id,
                permission_handler: self.permission_handler.as_deref(),
                permissions: Some(&self.permissions),
                extensions: Some(self.services.as_mut()),
            };
            // The registry is immutable for this run and was checked in prepare.
            let tool = self
                .registry
                .get(&self.request.name)
                .expect("authorized tool");
            let invoke =
                std::panic::AssertUnwindSafe(tool.invoke(&mut context, &mut self.request.input))
                    .catch_unwind();
            let cancellation = self.cancellation.clone();
            let abandon = async move {
                cancellation.cancelled().await;
                tokio::time::sleep(STOP_GRACE).await;
            };
            // Dropping the tool's future ends its work at its next await;
            // the services it borrowed stay with this invocation.
            tokio::select! {
                result = invoke => match result {
                    Ok(result) => result,
                    Err(_) => Err(anyhow::anyhow!(
                        "Tool panicked; partial side effects may have occurred. Verify the state before retrying."
                    )),
                },
                () = abandon => Ok(Box::new(RuntimeToolOutput::abandoned()) as Box<dyn AnyOutput>),
            }
        };
        Completion {
            original,
            execution: ToolExecution {
                tool_request: self.request,
                result: result.unwrap_or_else(|error| {
                    Box::new(RuntimeToolOutput::failed(
                        AgentRuntime::format_error_for_user(&error),
                    ))
                }),
                spilled: None,
            },
            services: if self.detached {
                None
            } else {
                Some(self.services)
            },
            started_at: Some(started_at),
            duration: Some(start.elapsed().as_secs_f64()),
            intercepted: false,
        }
    }
}

impl AgentRuntime {
    /// Run `requests` and record their results as the next message.
    /// `cut_off` names a call the provider cut off at a token limit, and
    /// that limit: it is recorded as not run (see [`super::output_limit`]).
    pub(super) async fn manage_tool_execution(
        &mut self,
        requests: &[ToolRequest],
        cut_off: Option<(&str, &str)>,
    ) -> Result<LoopFlow> {
        let mut seen = std::collections::HashSet::new();
        for request in requests {
            anyhow::ensure!(
                seen.insert(&request.id),
                "Duplicate tool call id: {}",
                request.id
            );
            anyhow::ensure!(
                !self.journal.contains(&request.id),
                "Tool call id has already been recorded: {}",
                request.id
            );
        }
        let mut parallel = vec![false; requests.len()];
        for index in self.hooks.dispatch.parallel_indices(requests) {
            anyhow::ensure!(
                index < requests.len(),
                "Dispatch policy returned invalid index {index}"
            );
            parallel[index] = true;
        }
        let mut blocks: Vec<Option<ContentBlock>> = vec![None; requests.len()];
        let mut index = 0;
        while index < requests.len() && !self.cancellation.is_cancelled() {
            let mut end = index + 1;
            if parallel[index] {
                while end < requests.len() && parallel[end] {
                    end += 1;
                }
            }
            let detached = end - index > 1;
            let mut pending = FuturesUnordered::new();
            for i in index..end {
                if self.cancellation.is_cancelled() {
                    break;
                }
                if let Some((id, limit)) = cut_off
                    && requests[i].id == id
                {
                    let output = RuntimeToolOutput::not_started(
                        super::output_limit::cut_off_tool_call_notice(limit),
                    );
                    blocks[i] = Some(
                        self.commit_completion(Completion::runtime(&requests[i], output))
                            .await?,
                    );
                    continue;
                }
                match self.prepare_invocation(&requests[i], detached).await? {
                    Ok(invocation) => pending.push(async move { (i, invocation.run().await) }),
                    Err(completed) => blocks[i] = Some(self.commit_completion(completed).await?),
                }
            }
            // Consume completion order, not request order. A slow sibling must
            // never keep a completed side effect out of the durable checkpoint.
            // A stop gives active tools `STOP_GRACE` to finish or to stop on
            // their own; a tool still running after that is abandoned.
            while let Some((i, completed)) = pending.next().await {
                blocks[i] = Some(self.commit_completion(completed).await?);
            }
            index = end;
        }

        for (index, request) in requests.iter().enumerate() {
            if blocks[index].is_none() {
                // This request never got past preparation. Settle the UI too;
                // the model may already have streamed a pending tool card.
                blocks[index] = Some(
                    self.commit_completion(Completion::runtime(
                        request,
                        RuntimeToolOutput::not_started("The run was cancelled before invocation."),
                    ))
                    .await?,
                );
            }
        }
        if !blocks.is_empty() {
            self.append_message(Message::new_user_content(
                blocks.into_iter().flatten().collect(),
            ))?;
        }
        Ok(LoopFlow::Continue)
    }

    async fn authorize_invocation(&self, request: &ToolRequest) -> Result<tools_core::Clearance> {
        self.cancellation.check()?;
        let tool = self
            .registry
            .get(&request.name)
            .ok_or_else(|| ToolError::UnknownTool(request.name.clone()))?;
        anyhow::ensure!(
            self.registry
                .tool_has_capability(&request.name, &self.tool_capability)
                && !self
                    .excluded_tool_capabilities
                    .iter()
                    .any(|cap| self.registry.tool_has_capability(&request.name, cap)),
            "Tool '{}' is not available in the current scope",
            request.name
        );
        if self.is_tool_withdrawn(&request.name) {
            return Err(crate::tool_offer::ToolDisabled(request.name.clone()).into());
        }
        // A stop must not wait for the user to answer a permission prompt;
        // dropping the mediator's future settles the prompt as denied.
        let spec = tool.spec();
        let check = self.permissions.check(
            self.permission_handler.as_deref(),
            &spec,
            Some(&request.id),
            &request.input,
            || self.user_messages_for_review(),
        );
        tokio::select! {
            biased;
            _ = self.cancellation.cancelled() => Err(tools_core::Cancelled.into()),
            result = check => result,
        }
    }

    /// What the user said on the active path, for an auto-mode review: the
    /// text of user messages without tool results. A compaction summary is
    /// kept (marked as such) since it carries the earlier requests.
    fn user_messages_for_review(&self) -> Vec<String> {
        self.conversation
            .active_messages()
            .filter(|message| message.role == MessageRole::User)
            .filter_map(|message| {
                let text = match &message.content {
                    MessageContent::Text(text) => text.clone(),
                    MessageContent::Structured(blocks) => {
                        crate::types::text_summary_from_blocks(blocks)
                    }
                };
                let text = text.trim();
                if text.is_empty() {
                    None
                } else if message.is_compaction_summary && !message.is_new_context {
                    Some(format!("[Summary of the earlier conversation]\n{text}"))
                } else {
                    Some(text.to_string())
                }
            })
            .collect()
    }

    /// The mediator a tool gets for escalations of its own. Under auto mode
    /// the reviewer answers a request to write outside the project (see
    /// [`tools_core::AutoModeMediator`]). The transcript for that review is
    /// only collected for calls that may change state and were not reviewed
    /// before they ran; a reviewed call's review already covers its paths.
    fn escalation_mediator(
        &self,
        request: &ToolRequest,
        clearance: tools_core::Clearance,
    ) -> Option<Arc<dyn PermissionMediator>> {
        let inner = self.permission_handler.clone()?;
        if self.permissions.tier != tools_core::PermissionTier::Auto {
            return Some(inner);
        }
        let Some(tool) = self.registry.get(&request.name) else {
            return Some(inner);
        };
        let spec = tool.spec();
        let reviewed = clearance == tools_core::Clearance::Reviewed;
        let user_messages =
            if reviewed || spec.has_capability(tools_core::spec::capabilities::READ_ONLY) {
                Vec::new()
            } else {
                self.user_messages_for_review()
            };
        Some(Arc::new(tools_core::AutoModeMediator::new(
            inner,
            self.permissions.reviewer.clone(),
            spec,
            request.input.clone(),
            user_messages,
            reviewed,
        )))
    }

    /// Outer errors are infrastructure failures and abort dispatch. A rejected
    /// or intercepted tool is a normal completion, handled by the same commit path.
    async fn prepare_invocation(
        &mut self,
        request: &ToolRequest,
        detached: bool,
    ) -> Result<std::result::Result<Invocation, Completion>> {
        // A call through `call_tool` is, from here on, a call of the tool it
        // names: permissions, journal, execution and UI updates see that one.
        let unwrapped;
        let request = if request.name == crate::tool_loading::CALL_TOOL {
            match crate::tool_loading::unwrap_call(request, self.registry.as_ref()) {
                Ok(target) => {
                    unwrapped = target;
                    &unwrapped
                }
                Err(message) => {
                    return Ok(Err(Completion::runtime(
                        request,
                        RuntimeToolOutput::failed(message),
                    )));
                }
            }
        } else {
            request
        };
        let clearance = match self.authorize_invocation(request).await {
            Ok(clearance) => clearance,
            Err(error) => {
                return Ok(Err(Completion::runtime(
                    request,
                    RuntimeToolOutput::not_started(Self::format_error_for_user(&error)),
                )));
            }
        };
        // A tool with effects is journaled as started before it runs, so a
        // crash mid-call leaves an "outcome unknown" record instead of
        // nothing. Read-only tools skip this: a missing record means the
        // call did not happen, and repeating it is harmless either way.
        if !self
            .registry
            .tool_has_capability(&request.name, tools_core::spec::capabilities::READ_ONLY)
        {
            self.journal.record(ToolExecution {
                tool_request: request.clone(),
                result: Box::new(RuntimeToolOutput::started()),
                spilled: None,
            });
            self.checkpoint()?;
        }

        // The loop answers searches for deferred tools itself.
        if request.name == crate::tool_loading::SEARCH_TOOLS {
            return Ok(Err(Completion {
                original: request.clone(),
                execution: ToolExecution {
                    tool_request: request.clone(),
                    result: self.search_tools(request),
                    spilled: None,
                },
                services: None,
                started_at: Some(SystemTime::now()),
                duration: None,
                intercepted: false,
            }));
        }

        // Interceptors execute on the state owner, even for a parallel group,
        // and only after scope/permission checks and the start checkpoint.
        if let Some(result) = self.intercept_tool(request) {
            let output = result.unwrap_or_else(|error| {
                Box::new(RuntimeToolOutput::failed(Self::format_error_for_user(
                    &error,
                )))
            });
            return Ok(Err(Completion {
                original: request.clone(),
                execution: ToolExecution {
                    tool_request: request.clone(),
                    result: output,
                    spilled: None,
                },
                services: None,
                started_at: Some(SystemTime::now()),
                duration: None,
                intercepted: true,
            }));
        }
        if !self
            .registry
            .is_tool_hidden(&request.name, &self.tool_capability)
        {
            // UI is a projection, not the owner of execution or evidence.
            let _ = self
                .send_ui(AgentUiEvent::UpdateToolStatus {
                    tool_id: request.id.clone(),
                    status: crate::ui::ToolStatus::Running,
                    message: None,
                    output: None,
                    duration_seconds: None,
                    images: vec![],
                })
                .await;
        }
        let services = if detached {
            self.services_provider.detached(&request.id)
        } else {
            self.services_provider
                .begin(self.extensions.as_mut(), &request.id)
        };
        Ok(Ok(Invocation {
            request: request.clone(),
            registry: self.registry.clone(),
            command_executor: self.command_executor.clone(),
            permission_handler: self.escalation_mediator(request, clearance),
            permissions: self.permissions.clone(),
            cancellation: self.cancellation.clone(),
            session_id: self.session_id.clone(),
            services,
            detached,
        }))
    }

    /// Offer the result's text to the spill hook, which writes a result
    /// too large for the conversation to a file and returns the stub the
    /// model sees from now on. Done once, when the tool finishes, so every
    /// later request carries the same stub.
    fn spill_large_output(&self, execution: &mut ToolExecution) {
        let Some(spill) = &self.output_spill else {
            return;
        };
        if execution.spilled.is_some()
            || self.registry.tool_has_capability(
                &execution.tool_request.name,
                tools_core::spec::capabilities::FULL_OUTPUT,
            )
        {
            return;
        }
        let text = execution
            .result
            .as_render()
            .render(&mut ResourcesTracker::new());
        execution.spilled = spill.spill(self.session_id.as_deref(), &execution.tool_request, &text);
    }

    async fn commit_completion(&mut self, mut completed: Completion) -> Result<ContentBlock> {
        if let Some(services) = completed.services.take() {
            self.services_provider
                .end(self.extensions.as_mut(), services);
        }
        let request = completed.execution.tool_request.clone();
        let success = completed.execution.result.is_success();
        let changed = request.input != completed.original.input;
        let hidden = completed.intercepted
            || self
                .registry
                .is_tool_hidden(&request.name, &self.tool_capability);
        self.spill_large_output(&mut completed.execution);
        self.journal.record(completed.execution);
        if changed {
            self.update_message_history_with_formatted_tool(&request);
        }
        if success {
            self.after_tool_success(&request);
        }
        // One checkpoint commits the outcome together with everything the
        // hooks derived from it; the UI is only told afterwards.
        self.checkpoint()?;
        let execution = self.journal.find(&request.id).expect("committed outcome");
        let content = execution
            .result
            .as_any()
            .and_then(|out| out.downcast_ref::<RuntimeToolOutput>())
            .map(|out| out.message.clone())
            .unwrap_or_default();
        if !hidden {
            let _ = self
                .send_ui(AgentUiEvent::UpdateToolStatus {
                    tool_id: request.id.clone(),
                    status: if success {
                        crate::ui::ToolStatus::Success
                    } else {
                        crate::ui::ToolStatus::Error
                    },
                    message: Some(execution.result.as_render().status()),
                    output: Some(
                        execution
                            .result
                            .as_render()
                            .render_for_ui(&mut ResourcesTracker::new()),
                    ),
                    duration_seconds: completed.duration,
                    images: execution.result.render_images(),
                })
                .await;
            if changed {
                let _ = self
                    .notify_tool_parameter_updates(
                        &completed.original.input,
                        &request.input,
                        &request.id,
                    )
                    .await;
            }
        }
        Ok(ContentBlock::ToolResult {
            tool_use_id: request.id,
            content: ToolResultContent::text(content),
            is_error: if success { None } else { Some(true) },
            start_time: completed.started_at,
            end_time: Some(SystemTime::now()),
        })
    }
}
