use super::*;
use std::time::Duration;
use tools_core::{Render, Tool, ToolResult, ToolSpec};

#[derive(serde::Serialize, serde::Deserialize)]
struct Output(String);

impl ToolResult for Output {
    fn is_success(&self) -> bool {
        false
    }
}

impl Render for Output {
    fn status(&self) -> String {
        "stopped".into()
    }

    fn render(&self, _: &mut ResourcesTracker) -> String {
        self.0.clone()
    }
}

/// Waits until the run is stopped, then reports that it was.
struct UntilStopped {
    entered: Arc<tokio::sync::Notify>,
}

#[async_trait::async_trait]
impl Tool for UntilStopped {
    type Input = serde_json::Value;
    type Output = Output;

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "until_stopped".into(),
            description: "test".into(),
            parameters_schema: json!({"type":"object"}),
            annotations: None,
            capabilities: vec!["test".into()],
            multiline_params: &[],
            hidden: false,
            title_template: None,
        }
    }

    async fn execute<'a>(
        &self,
        context: &mut ToolContext<'a>,
        _: &mut Self::Input,
    ) -> Result<Output> {
        self.entered.notify_one();
        tokio::select! {
            _ = context.cancelled() => Ok(Output("stopped by the user".into())),
            _ = tokio::time::sleep(Duration::from_secs(60)) => Ok(Output("waited it out".into())),
        }
    }
}

#[tokio::test]
async fn stop_ends_a_waiting_tool_records_its_result_and_sends_no_further_request() {
    let (mut runtime, saved) = runtime();
    let llm = Scripted::answering(vec![vec![ContentBlock::new_tool_use(
        "wait-1",
        "until_stopped",
        json!({}),
    )]]);
    runtime.llm_provider = Box::new(llm.clone());
    let entered = Arc::new(tokio::sync::Notify::new());
    let mut registry = ToolRegistry::new();
    registry.register(Box::new(UntilStopped {
        entered: entered.clone(),
    }));
    runtime.registry = Arc::new(registry);
    runtime.tool_capability = "test".into();
    let cancellation = tools_core::RunCancellation::default();
    runtime.set_cancellation(cancellation.clone());
    runtime
        .append_message(Message::new_user("wait for me"))
        .unwrap();

    let started = std::time::Instant::now();
    let (result, ()) = tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(runtime.run_single_iteration(), async {
            entered.notified().await;
            cancellation.cancel();
        })
    })
    .await
    .expect("Stop did not end the tool's wait");
    result.unwrap();
    assert!(started.elapsed() < Duration::from_secs(5));

    // One request: the one that asked for the tool, none after the Stop.
    assert_eq!(llm.requests().len(), 1);

    // The result is recorded, and the transcript answers the call (its
    // text is rendered from the record when the next request is built).
    let saved = saved.saved();
    let execution = saved
        .executions
        .iter()
        .find(|execution| execution.tool_request.id == "wait-1")
        .expect("the stopped call has a record");
    let rendered = execution
        .result
        .as_render()
        .render(&mut ResourcesTracker::new());
    assert_eq!(rendered, "stopped by the user");
    let last = saved.nodes[saved.active_path.last().unwrap()]
        .message
        .clone();
    assert_eq!(last.role, MessageRole::User);
    let MessageContent::Structured(blocks) = &last.content else {
        panic!("expected the tool results");
    };
    assert!(blocks.iter().any(|block| matches!(
        block,
        ContentBlock::ToolResult { tool_use_id, .. } if tool_use_id == "wait-1"
    )));
}
