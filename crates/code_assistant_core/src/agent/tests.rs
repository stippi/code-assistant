#[path = "checkpoint_tests.rs"]
mod checkpoint_tests;
#[path = "tool_loading_tests.rs"]
mod tool_loading_tests;

use super::*;
use crate::agent::persistence::NoOpStatePersistence;
use crate::mocks::MockLLMProvider;
use crate::mocks::{
    MockCommandExecutor, MockProjectManager, MockUI, create_command_executor_mock,
    create_test_response, create_test_response_text,
};
use crate::persistence::SessionModelConfig;
use crate::session::instance::SessionActivityState;
use crate::session::{SessionConfig, SessionState};
use crate::types::*;
use crate::ui::ui_events::UiEvent;
use anyhow::Result;
use command_executor::CommandOutput;
use fs_explorer::Explorer;
use llm::types::*;
use sandbox::SandboxPolicy;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use tempfile::tempdir;

#[tokio::test]
async fn test_unknown_tool_error_handling() -> Result<()> {
    let mock_llm = MockLLMProvider::new(vec![
        Ok(create_test_response_text("Task completed.")),
        Ok(create_test_response(
            "read-files-id",
            "read_files",
            serde_json::json!({
                "project": "test",
                "paths": ["test.txt:1-2"]
            }),
            "Reading file after getting unknown tool error",
        )),
        // Simulate LLM attempting to use unknown tool
        Ok(create_test_response(
            "test-id",
            "unknown_tool",
            serde_json::json!({
                "some_param": "value"
            }),
            "Calling unknown tool",
        )),
    ]);
    let mock_llm_ref = mock_llm.clone();

    let components = AgentComponents::new(
        Box::new(mock_llm),
        Arc::new(MockProjectManager::new()),
        Arc::new(create_command_executor_mock()),
        Arc::new(MockUI::default()),
        Box::new(NoOpStatePersistence),
        crate::tools::test_registry(),
    );

    let session_config = SessionConfig {
        init_path: Some(PathBuf::from("./test_path")),
        initial_project: String::new(),
        tool_syntax: ToolSyntax::Native,
        use_diff_blocks: false,
        sandbox_policy: SandboxPolicy::DangerFullAccess,
        ..SessionConfig::default()
    };

    let mut agent = Agent::new(components, session_config);
    agent.disable_naming_reminders();

    agent.start_with_task("Test task".to_string()).await?;

    let requests = mock_llm_ref.get_requests();

    // Should see three requests:
    // 1. Failed unknown tool
    // 2. Corrected ReadFiles
    // 3. Final text response
    assert_eq!(requests.len(), 3);

    // Check error was communicated to LLM
    let error_request = &requests[1];
    // Check that we have the expected number of messages in the error request
    assert_eq!(error_request.messages.len(), 3);

    // Check first message (task)
    assert_eq!(error_request.messages[0].role, MessageRole::User);
    if let MessageContent::Text(content) = &error_request.messages[0].content {
        assert_eq!(content, "Test task");
    } else {
        panic!("Expected Text content in first message");
    }

    // Check second message (assistant message with unknown tool)
    assert_eq!(error_request.messages[1].role, MessageRole::Assistant);
    if let MessageContent::Structured(blocks) = &error_request.messages[1].content {
        assert_eq!(blocks.len(), 2);

        // Check first block - text reasoning
        if let ContentBlock::Text { text, .. } = &blocks[0] {
            assert!(text.contains("Calling unknown tool"));
        } else {
            panic!("Expected Text block as first block in assistant message");
        }

        // Check second block - tool use
        if let ContentBlock::ToolUse {
            id, name, input, ..
        } = &blocks[1]
        {
            assert_eq!(id, "test-id");
            assert_eq!(name, "unknown_tool");
            assert_eq!(input["some_param"], "value");
        } else {
            panic!("Expected ToolUse block as second block in assistant message");
        }
    } else {
        panic!("Expected Structured content in second message");
    }

    // Check third message (error response)
    assert_eq!(error_request.messages[2].role, MessageRole::User);
    if let MessageContent::Structured(blocks) = &error_request.messages[2].content {
        assert_eq!(blocks.len(), 1);

        // Check error block
        if let ContentBlock::ToolResult {
            tool_use_id,
            content,
            is_error,
            ..
        } = &blocks[0]
        {
            assert_eq!(tool_use_id, "test-id");
            assert!(is_error.unwrap_or(false));
            assert!(content.contains("unknown_tool"));
            assert!(content.contains("available tools"));
        } else {
            panic!("Expected ToolResult block in error message");
        }
    } else {
        panic!("Expected Structured content in third message");
    }

    Ok(())
}

#[tokio::test]
async fn test_invalid_xml_tool_error_handling() -> Result<()> {
    let mock_llm = MockLLMProvider::new(vec![
        Ok(create_test_response_text("Task completed successfully.")), // Final response after successful tool
        Ok(create_test_response_text(concat!(
            "Correct second attempt:\n",
            "\n",
            "<tool:read_files>\n",
            "<param:project>test</param:project>\n",
            "<param:path>test.txt</param:path>\n",
            "</tool:read_files>"
        ))),
        // Simulate LLM using an invalid tool call with mixed start/end tags
        Ok(create_test_response_text(concat!(
            "Attempting to read a file with invalid tool call:\n",
            "\n",
            "<tool:read_files>\n",
            "<param:project>test</param:project>\n",
            "<param:path>test.txt</param:path>\n",
            "</tool:read>"
        ))),
    ]);
    let mock_llm_ref = mock_llm.clone();

    let components = AgentComponents::new(
        Box::new(mock_llm),
        Arc::new(MockProjectManager::new()),
        Arc::new(create_command_executor_mock()),
        Arc::new(MockUI::default()),
        Box::new(NoOpStatePersistence),
        crate::tools::test_registry(),
    );

    let session_config = SessionConfig {
        init_path: Some(PathBuf::from("./test_path")),
        initial_project: String::new(),
        tool_syntax: ToolSyntax::Xml,
        use_diff_blocks: false,
        sandbox_policy: SandboxPolicy::DangerFullAccess,
        ..SessionConfig::default()
    };

    let mut agent = Agent::new(components, session_config);
    agent.disable_naming_reminders();

    // Add an initial user message like the working test does
    agent.append_message(Message::new_user("Test task"))?;

    agent.run_single_iteration().await?;

    let requests = mock_llm_ref.get_requests();

    // Should see three requests:
    // 1. Initial request with invalid tool
    // 2. Request with corrected tool after error feedback
    // 3. Final request after successful tool execution
    assert_eq!(requests.len(), 3);

    // Verify that we get requests with increasing message counts as expected
    assert_eq!(requests[0].messages.len(), 1); // Initial user message
    assert_eq!(requests[1].messages.len(), 3); // User + Assistant(invalid) + User(error)
    assert_eq!(requests[2].messages.len(), 5); // Previous + Assistant(valid) + User(tool result)

    // Validate Request 1: Invalid XML parse error handling
    let request1 = &requests[1];

    // Check assistant message with invalid XML
    assert_eq!(request1.messages[1].role, MessageRole::Assistant);
    if let MessageContent::Structured(blocks) = &request1.messages[1].content {
        assert_eq!(blocks.len(), 1);
        if let ContentBlock::Text { text, .. } = &blocks[0] {
            assert!(text.contains("invalid tool call"));
            assert!(text.contains("</tool:read>")); // The invalid closing tag
        } else {
            panic!("Expected Text block in assistant message");
        }
    } else {
        panic!("Expected Structured content in assistant message");
    }

    // Check error message from system - in XML mode gets converted to text but should contain our error content
    assert_eq!(request1.messages[2].role, MessageRole::User);
    if let MessageContent::Text(error_text) = &request1.messages[2].content {
        assert!(error_text.contains("Tool error"));
        assert!(error_text.contains("mismatching tool names"));
        assert!(error_text.contains("Expected '</tool:read_files>'"));
        assert!(error_text.contains("found '</tool:read>'"));
        assert!(error_text.contains("Please try again"));
    } else {
        panic!("Expected Text content in error message for XML mode (after conversion)");
    }

    // Validate Request 2: Corrected tool call and successful execution
    let request2 = &requests[2];

    // Check corrected assistant message
    assert_eq!(request2.messages[3].role, MessageRole::Assistant);
    if let MessageContent::Structured(blocks) = &request2.messages[3].content {
        assert_eq!(blocks.len(), 1);
        if let ContentBlock::Text { text, .. } = &blocks[0] {
            assert!(text.contains("Correct second attempt"));
            assert!(text.contains("</tool:read_files>")); // The correct closing tag
        } else {
            panic!("Expected Text block in corrected assistant message");
        }
    } else {
        panic!("Expected Structured content in corrected assistant message");
    }

    // Check successful tool execution result
    assert_eq!(request2.messages[4].role, MessageRole::User);
    if let MessageContent::Text(result_text) = &request2.messages[4].content {
        assert!(result_text.contains("Successfully loaded"));
        assert!(result_text.contains("FILE: test.txt"));
        assert!(result_text.contains("line 1"));
        assert!(result_text.contains("line 2"));
        assert!(result_text.contains("line 3"));
    } else {
        panic!("Expected Text content in tool result message");
    }

    Ok(())
}

#[tokio::test]
async fn test_parse_error_handling() -> Result<()> {
    let mock_llm = MockLLMProvider::new(vec![
        Ok(create_test_response_text("Task completed.")),
        Ok(create_test_response(
            "read-files-2",
            "read_files",
            serde_json::json!({
                "project": "test",
                "paths": ["test.txt"]
            }),
            "Reading with correct parameters",
        )),
        // Simulate LLM sending invalid params
        Ok(create_test_response(
            "read-files-1",
            "read_files",
            serde_json::json!({
                // Missing required 'paths' parameter
                "wrong_param": "value"
            }),
            "Reading with incorrect parameters",
        )),
    ]);
    let mock_llm_ref = mock_llm.clone();

    let components = AgentComponents::new(
        Box::new(mock_llm),
        Arc::new(MockProjectManager::new()),
        Arc::new(create_command_executor_mock()),
        Arc::new(MockUI::default()),
        Box::new(NoOpStatePersistence),
        crate::tools::test_registry(),
    );

    let session_config = SessionConfig {
        init_path: Some(PathBuf::from("./test_path")),
        initial_project: String::new(),
        tool_syntax: ToolSyntax::Native,
        use_diff_blocks: false,
        sandbox_policy: SandboxPolicy::DangerFullAccess,
        ..SessionConfig::default()
    };

    let mut agent = Agent::new(components, session_config);
    agent.disable_naming_reminders();

    agent.start_with_task("Test task".to_string()).await?;

    mock_llm_ref.print_requests();
    let requests = mock_llm_ref.get_requests();

    // Should see three requests:
    // 1. Failed parse
    // 2. Corrected ReadFiles
    // 3. Final text response
    assert_eq!(requests.len(), 3);

    // Check error was communicated to LLM
    let error_request = &requests[1];
    assert!(error_request.messages.len() >= 2); // May have changed with the new implementation

    // Check that we have the expected number of messages in the error request
    assert_eq!(error_request.messages.len(), 3);

    // Check first message (task)
    assert_eq!(error_request.messages[0].role, MessageRole::User);
    if let MessageContent::Text(content) = &error_request.messages[0].content {
        assert_eq!(content, "Test task");
    } else {
        panic!("Expected Text content in first message");
    }

    // Check second message (assistant message with incorrect parameters)
    assert_eq!(error_request.messages[1].role, MessageRole::Assistant);
    if let MessageContent::Structured(blocks) = &error_request.messages[1].content {
        assert_eq!(blocks.len(), 2);

        // Check first block - text reasoning
        if let ContentBlock::Text { text, .. } = &blocks[0] {
            assert!(text.contains("Reading with incorrect parameters"));
        } else {
            panic!("Expected Text block as first block in assistant message");
        }

        // Check second block - tool use with wrong parameters
        if let ContentBlock::ToolUse {
            id, name, input, ..
        } = &blocks[1]
        {
            assert_eq!(id, "read-files-1");
            assert_eq!(name, "read_files");
            assert!(
                input.get("paths").is_none(),
                "Should not have 'paths' parameter"
            );
            assert_eq!(input["wrong_param"], "value");
        } else {
            panic!("Expected ToolUse block as second block in assistant message");
        }
    } else {
        panic!("Expected Structured content in second message");
    }

    // Check third message (error response)
    assert_eq!(error_request.messages[2].role, MessageRole::User);
    if let MessageContent::Structured(blocks) = &error_request.messages[2].content {
        assert_eq!(blocks.len(), 1);

        // Check error block
        if let ContentBlock::ToolResult {
            tool_use_id,
            content,
            is_error,
            ..
        } = &blocks[0]
        {
            assert_eq!(tool_use_id, "read-files-1");
            assert!(is_error.unwrap_or(false));

            // Check for error content about missing parameters
            let error_content = content.text_content().to_lowercase();
            assert!(
                error_content.contains("parameter"),
                "Error should mention parameters: {content}"
            );
        } else {
            panic!("Expected ToolResult block in error message");
        }
    } else {
        panic!("Expected Structured content in third message");
    }

    Ok(())
}

#[tokio::test]
async fn test_write_file_outside_root_error_masks_paths() -> Result<()> {
    let temp_project = tempdir()?;
    let project_root = temp_project.path().to_path_buf();
    let project_name = "secure_project";

    let write_file_response = create_test_response(
        "write-file-escape",
        "write_file",
        serde_json::json!({
            "project": project_name,
            "path": "../outside.txt",
            "content": "should not be written"
        }),
        "Attempting to escape project root",
    );

    let completion_response =
        create_test_response_text("Noted the error. Ending the task after the failure.");

    let mock_llm = MockLLMProvider::new(vec![Ok(completion_response), Ok(write_file_response)]);
    let mock_llm_ref = mock_llm.clone();

    let project_manager = MockProjectManager::default().with_project_path(
        project_name,
        project_root.clone(),
        Box::new(Explorer::new(project_root.clone())),
    );

    let components = AgentComponents::new(
        Box::new(mock_llm),
        Arc::new(project_manager),
        Arc::new(create_command_executor_mock()),
        Arc::new(MockUI::default()),
        Box::new(NoOpStatePersistence),
        crate::tools::test_registry(),
    );

    // With a sandbox the write needs approval, and without a mediator it is
    // refused (under Full Access it would just happen).
    let session_config = SessionConfig {
        init_path: Some(project_root.clone()),
        initial_project: project_name.to_string(),
        tool_syntax: ToolSyntax::Native,
        use_diff_blocks: false,
        sandbox_policy: SandboxPolicy::new_workspace_write(),
        ..SessionConfig::default()
    };

    let mut agent = Agent::new(components, session_config);
    agent.disable_naming_reminders();
    agent
        .start_with_task("Attempt a write outside the root".to_string())
        .await?;

    let requests = mock_llm_ref.get_requests();
    assert!(
        requests.len() >= 2,
        "Expected at least two LLM requests to capture the error"
    );

    let error_request = &requests[1];
    assert!(
        error_request.messages.len() >= 3,
        "Conversation should include tool failure response"
    );

    let error_message = &error_request.messages[2];
    assert_eq!(error_message.role, MessageRole::User);

    let root_display = project_root.display().to_string();
    let mut found_tool_result = false;
    if let MessageContent::Structured(blocks) = &error_message.content {
        for block in blocks {
            if let ContentBlock::ToolResult {
                tool_use_id,
                content,
                is_error,
                ..
            } = block
                && tool_use_id == "write-file-escape"
            {
                found_tool_result = true;
                assert!(is_error.unwrap_or(false));
                assert!(
                    content.contains("Access outside project root is not allowed"),
                    "Tool result should mention access restriction: {content}"
                );
                assert!(
                    !content.contains(&root_display),
                    "Tool result should not leak the project root path: {content}"
                );
            }
        }
    } else {
        panic!("Expected structured user message containing tool results");
    }

    assert!(
        found_tool_result,
        "Did not find tool result block for the write_file escape attempt"
    );

    Ok(())
}

#[tokio::test]
async fn test_context_compaction_inserts_summary() -> Result<()> {
    let summary_text = "Summary of recent work";
    let summary_response = LLMResponse {
        content: vec![ContentBlock::new_text(summary_text)],
        usage: Usage {
            input_tokens: 20,
            output_tokens: 8,
            cache_creation_input_tokens: 0,
            cache_read_input_tokens: 0,
        },
        rate_limit_info: None,
        stop_reason: None,
    };

    let idle_response = LLMResponse {
        content: vec![ContentBlock::new_text("Done")],
        usage: Usage::zero(),
        rate_limit_info: None,
        stop_reason: None,
    };

    let mock_llm = MockLLMProvider::new(vec![Ok(idle_response), Ok(summary_response)]);
    let mock_llm_ref = mock_llm.clone();

    let ui = Arc::new(MockUI::default());

    let components = AgentComponents::new(
        Box::new(mock_llm),
        Arc::new(MockProjectManager::new()),
        Arc::new(create_command_executor_mock()),
        ui.clone(),
        Box::new(NoOpStatePersistence),
        crate::tools::test_registry(),
    );

    let session_config = SessionConfig {
        init_path: Some(PathBuf::from("./test_path")),
        initial_project: String::new(),
        tool_syntax: ToolSyntax::Native,
        use_diff_blocks: false,
        sandbox_policy: SandboxPolicy::DangerFullAccess,
        ..SessionConfig::default()
    };

    let mut agent = Agent::new(components, session_config);
    agent.disable_naming_reminders();
    agent.set_test_session_metadata(
        "session-1".to_string(),
        SessionModelConfig::new_for_tests("test-model".to_string()),
    );
    agent.set_test_context_limit(100);

    agent.append_message(Message::new_user("User request"))?;

    agent.append_message(
        Message::new_assistant_content(vec![ContentBlock::new_text("Assistant reply")])
            .with_request_id(1)
            .with_usage(Usage {
                input_tokens: 85,
                output_tokens: 12,
                cache_creation_input_tokens: 0,
                cache_read_input_tokens: 0,
            }),
    )?;

    agent.run_single_iteration().await?;

    // Ensure a compaction summary message was added
    let summary_message = agent
        .message_history_for_tests()
        .iter()
        .find(|message| message.is_compaction_summary)
        .cloned()
        .expect("Expected compaction summary in history");
    assert_eq!(summary_message.role, MessageRole::User);
    let stored_summary = match summary_message.content {
        MessageContent::Text(ref text) => text,
        MessageContent::Structured(_) => panic!("Summary should be stored as text"),
    };
    assert_eq!(stored_summary, summary_text);

    // The compaction prompt should have been sent to the provider
    let requests = mock_llm_ref.get_requests();
    assert_eq!(requests.len(), 2);
    let compaction_request = &requests[0];
    let compaction_prompt_found = compaction_request.messages.iter().any(|message| {
        matches!(&message.content, MessageContent::Text(text) if text.contains("system-compaction"))
    });
    assert!(
        compaction_prompt_found,
        "Expected compaction prompt in LLM request"
    );

    // Ensure the UI received a SetMessages event with the compaction divider
    let streaming_output = ui.get_streaming_output();
    let has_compaction_fragment = streaming_output.iter().any(|chunk| {
        chunk.starts_with("[Conversation compacted] ") && chunk.contains(summary_text)
    });
    assert!(
        has_compaction_fragment,
        "Expected compaction divider fragment with summary text"
    );

    // Subsequent prompt should include the summary content
    let summary_in_followup =
        requests[1].messages.iter().any(|message| {
            match &message.content {
        MessageContent::Structured(blocks) => blocks.iter().any(|block| {
            matches!(block, ContentBlock::Text { text, .. } if text.contains(summary_text))
        }),
        MessageContent::Text(text) => text.contains(summary_text),
    }
        });
    assert!(
        summary_in_followup,
        "Expected summary text in follow-up request"
    );

    Ok(())
}

#[tokio::test]
async fn test_compaction_reminds_about_active_skills() -> Result<()> {
    // A skill on disk so the real `read_skill` tool can load it.
    let dir = tempdir()?;
    let skill_dir = dir.path().join(".agents").join("skills").join("demo-skill");
    std::fs::create_dir_all(&skill_dir)?;
    std::fs::write(
        skill_dir.join("SKILL.md"),
        "---\nname: demo-skill\ndescription: Demo skill.\n---\nStep 1.",
    )?;

    // Responses are served as a stack (popped from the end):
    //   1. assistant calls read_skill (high usage → triggers compaction next)
    //   2. the compaction summary
    //   3. an idle turn with no tool calls → ends the iteration
    let read_skill_response = LLMResponse {
        content: vec![
            ContentBlock::new_text("Loading the skill"),
            ContentBlock::new_tool_use(
                "tool-1",
                "read_skill",
                serde_json::json!({ "project": "demo", "name": "demo-skill" }),
            ),
        ],
        usage: Usage {
            input_tokens: 85,
            output_tokens: 12,
            cache_creation_input_tokens: 0,
            cache_read_input_tokens: 0,
        },
        rate_limit_info: None,
        stop_reason: None,
    };
    let summary_response = LLMResponse {
        content: vec![ContentBlock::new_text("Summary of recent work")],
        usage: Usage::zero(),
        rate_limit_info: None,
        stop_reason: None,
    };
    let idle_response = LLMResponse {
        content: vec![ContentBlock::new_text("Done")],
        usage: Usage::zero(),
        rate_limit_info: None,
        stop_reason: None,
    };

    let mock_llm = MockLLMProvider::new(vec![
        Ok(idle_response),
        Ok(summary_response),
        Ok(read_skill_response),
    ]);

    let explorer =
        crate::mocks::MockExplorer::new(HashMap::new(), None).with_root(dir.path().to_path_buf());
    let project_manager = MockProjectManager::default().with_project_path(
        "demo",
        dir.path().to_path_buf(),
        Box::new(explorer),
    );

    let ui = Arc::new(MockUI::default());
    let components = AgentComponents::new(
        Box::new(mock_llm),
        Arc::new(project_manager),
        Arc::new(create_command_executor_mock()),
        ui.clone(),
        Box::new(NoOpStatePersistence),
        crate::tools::test_registry(),
    );

    let session_config = SessionConfig {
        init_path: Some(dir.path().to_path_buf()),
        initial_project: String::new(),
        tool_syntax: ToolSyntax::Native,
        use_diff_blocks: false,
        sandbox_policy: SandboxPolicy::DangerFullAccess,
        ..SessionConfig::default()
    };

    let mut agent = Agent::new(components, session_config);
    agent.disable_naming_reminders();
    agent.set_test_session_metadata(
        "session-1".to_string(),
        SessionModelConfig::new_for_tests("test-model".to_string()),
    );
    agent.set_test_context_limit(100);

    agent.append_message(Message::new_user("Please use the demo skill"))?;

    agent.run_single_iteration().await?;

    // The compaction summary must carry a <system_reminder> naming the skill
    // that was loaded before compaction dropped its tool result.
    let summary_message = agent
        .message_history_for_tests()
        .iter()
        .find(|message| message.is_compaction_summary)
        .cloned()
        .expect("Expected compaction summary in history");
    let summary_text = match &summary_message.content {
        MessageContent::Text(text) => text.clone(),
        MessageContent::Structured(_) => panic!("Summary should be stored as text"),
    };
    assert!(
        summary_text.contains("Summary of recent work"),
        "summary should retain the generated summary text"
    );
    assert!(
        summary_text.contains("<system_reminder>"),
        "summary should carry a system reminder, got: {summary_text}"
    );
    assert!(
        summary_text.contains("demo-skill"),
        "reminder should name the loaded skill, got: {summary_text}"
    );
    assert!(
        summary_text.contains("read_skill"),
        "reminder should tell the model to reload via read_skill, got: {summary_text}"
    );

    Ok(())
}

#[tokio::test]
async fn test_compaction_prompt_not_persisted_in_history() -> Result<()> {
    let summary_text = "Summary to store after compaction";
    let summary_response = LLMResponse {
        content: vec![ContentBlock::new_text(summary_text)],
        usage: Usage {
            input_tokens: 20,
            output_tokens: 8,
            cache_creation_input_tokens: 0,
            cache_read_input_tokens: 0,
        },
        rate_limit_info: None,
        stop_reason: None,
    };

    let idle_response = LLMResponse {
        content: vec![ContentBlock::new_text("Done")],
        usage: Usage::zero(),
        rate_limit_info: None,
        stop_reason: None,
    };

    let mock_llm = MockLLMProvider::new(vec![Ok(idle_response), Ok(summary_response)]);
    let ui = Arc::new(MockUI::default());

    let components = AgentComponents::new(
        Box::new(mock_llm),
        Arc::new(MockProjectManager::new()),
        Arc::new(create_command_executor_mock()),
        ui.clone(),
        Box::new(NoOpStatePersistence),
        crate::tools::test_registry(),
    );

    let session_config = SessionConfig {
        init_path: Some(PathBuf::from("./test_path")),
        initial_project: String::new(),
        tool_syntax: ToolSyntax::Native,
        use_diff_blocks: false,
        sandbox_policy: SandboxPolicy::DangerFullAccess,
        ..SessionConfig::default()
    };

    let mut agent = Agent::new(components, session_config);
    agent.disable_naming_reminders();
    agent.set_test_session_metadata(
        "session-1".to_string(),
        SessionModelConfig::new_for_tests("test-model".to_string()),
    );
    agent.set_test_context_limit(100);

    agent.append_message(Message::new_user("User request"))?;
    agent.append_message(
        Message::new_assistant_content(vec![ContentBlock::new_text(
            "Assistant reply pushing over limit",
        )])
        .with_request_id(1)
        .with_usage(Usage {
            input_tokens: 85,
            output_tokens: 12,
            cache_creation_input_tokens: 0,
            cache_read_input_tokens: 0,
        }),
    )?;

    agent.run_single_iteration().await?;

    let compaction_prompt = include_str!("../../resources/compaction_prompt.md");
    let history_contains_prompt =
        agent
            .message_history_for_tests()
            .iter()
            .any(|message| match &message.content {
                MessageContent::Text(text) => text.contains(compaction_prompt),
                MessageContent::Structured(blocks) => blocks.iter().any(|block| match block {
                    ContentBlock::Text { text, .. } => text.contains(compaction_prompt),
                    ContentBlock::Thinking { thinking, .. } => thinking.contains(compaction_prompt),
                    ContentBlock::ToolResult { content, .. } => content.contains(compaction_prompt),
                    _ => false,
                }),
            });

    assert!(
        !history_contains_prompt,
        "Compaction prompt should not be persisted in the session history",
    );

    // Still ensure the summary made it into history for future iterations
    let has_summary = agent.message_history_for_tests().iter().any(|message| {
        message.is_compaction_summary
            && matches!(&message.content, MessageContent::Text(text) if text == summary_text)
    });
    assert!(
        has_summary,
        "Compaction summary should be stored in history"
    );

    let events = ui.events();
    let observed_states: Vec<_> = events
        .iter()
        .filter_map(|event| {
            if let UiEvent::UpdateSessionActivityState { activity_state, .. } = event {
                Some(activity_state.clone())
            } else {
                None
            }
        })
        .collect();
    assert!(
        observed_states.contains(&SessionActivityState::WaitingForResponse),
        "Compaction should set activity state to WaitingForResponse"
    );
    assert!(
        observed_states.contains(&SessionActivityState::AgentRunning),
        "Compaction should restore activity state to AgentRunning"
    );

    Ok(())
}

#[tokio::test]
async fn test_context_compaction_uses_only_messages_after_previous_summary() -> Result<()> {
    let new_summary_text = "Second compaction summary";
    let previous_summary_text = "Earlier summary text";
    let old_user_text = "Old user request before compaction";
    let old_assistant_text = "Old assistant response before compaction";
    let post_summary_user_text = "User request after previous compaction";
    let post_summary_assistant_text =
        "Assistant response after compaction that pushed us over the limit";

    let summary_response = LLMResponse {
        content: vec![ContentBlock::new_text(new_summary_text)],
        usage: Usage {
            input_tokens: 15,
            output_tokens: 6,
            cache_creation_input_tokens: 0,
            cache_read_input_tokens: 0,
        },
        rate_limit_info: None,
        stop_reason: None,
    };

    let idle_response = LLMResponse {
        content: vec![ContentBlock::new_text("Done")],
        usage: Usage::zero(),
        rate_limit_info: None,
        stop_reason: None,
    };

    let mock_llm = MockLLMProvider::new(vec![Ok(idle_response), Ok(summary_response)]);
    let mock_llm_ref = mock_llm.clone();

    let ui = Arc::new(MockUI::default());

    let components = AgentComponents::new(
        Box::new(mock_llm),
        Arc::new(MockProjectManager::new()),
        Arc::new(create_command_executor_mock()),
        ui.clone(),
        Box::new(NoOpStatePersistence),
        crate::tools::test_registry(),
    );

    let session_config = SessionConfig {
        init_path: Some(PathBuf::from("./test_path")),
        initial_project: String::new(),
        tool_syntax: ToolSyntax::Native,
        use_diff_blocks: false,
        sandbox_policy: SandboxPolicy::DangerFullAccess,
        ..SessionConfig::default()
    };

    let mut agent = Agent::new(components, session_config);
    agent.disable_naming_reminders();
    agent.set_test_session_metadata(
        "session-1".to_string(),
        SessionModelConfig::new_for_tests("test-model".to_string()),
    );
    agent.set_test_context_limit(100);

    // Seed history before the first compaction
    agent.append_message(Message::new_user(old_user_text))?;
    agent.append_message(
        Message::new_assistant(old_assistant_text)
            .with_request_id(1)
            .with_usage(Usage {
                input_tokens: 20,
                output_tokens: 10,
                cache_creation_input_tokens: 0,
                cache_read_input_tokens: 0,
            }),
    )?;

    // Simulate an earlier compaction summary
    agent.append_message(Message {
        role: MessageRole::User,
        content: MessageContent::Text(previous_summary_text.to_string()),
        is_compaction_summary: true,
        ..Default::default()
    })?;

    // Add conversation after the previous compaction that should stay active
    agent.append_message(Message::new_user(post_summary_user_text))?;
    agent.append_message(
        Message::new_assistant_content(vec![ContentBlock::new_text(post_summary_assistant_text)])
            .with_request_id(2)
            .with_usage(Usage {
                input_tokens: 85,
                output_tokens: 12,
                cache_creation_input_tokens: 0,
                cache_read_input_tokens: 0,
            }),
    )?;

    agent.run_single_iteration().await?;

    let requests = mock_llm_ref.get_requests();
    assert_eq!(requests.len(), 2);
    let compaction_request = &requests[0];

    let message_contains = |message: &Message, needle: &str| -> bool {
        match &message.content {
            MessageContent::Text(text) => text.contains(needle),
            MessageContent::Structured(blocks) => blocks.iter().any(|block| match block {
                ContentBlock::Text { text, .. } => text.contains(needle),
                ContentBlock::Thinking { thinking, .. } => thinking.contains(needle),
                ContentBlock::ToolResult { content, .. } => content.contains(needle),
                _ => false,
            }),
        }
    };

    let request_contains = |needle: &str| -> bool {
        compaction_request
            .messages
            .iter()
            .any(|message| message_contains(message, needle))
    };

    assert!(
        request_contains(old_user_text),
        "The handoff carries user messages from before the previous summary verbatim",
    );
    assert!(
        !request_contains(old_assistant_text),
        "Compaction request should skip assistant replies before the previous summary",
    );
    assert!(
        request_contains(previous_summary_text),
        "Compaction request should include the most recent summary to preserve context",
    );
    assert!(
        request_contains(post_summary_user_text),
        "Compaction request should include user messages after the previous summary",
    );
    assert!(
        request_contains(post_summary_assistant_text),
        "Compaction request should include assistant replies after the previous summary",
    );

    Ok(())
}

#[test]
fn test_ui_filtering_with_failed_tool_messages() -> Result<()> {
    use crate::persistence::ChatSession;
    use crate::session::instance::SessionInstance;

    // Create a session with mixed messages including failed tool error messages
    let mut session = ChatSession::new_empty(
        "test-session".to_string(),
        "Test Session".to_string(),
        SessionConfig {
            init_path: None,
            initial_project: String::new(),
            tool_syntax: ToolSyntax::Xml,
            use_diff_blocks: false,
            sandbox_policy: SandboxPolicy::DangerFullAccess,
            ..SessionConfig::default()
        },
        None,
    );
    session.messages = vec![
        // Regular user message - should be included
        Message::new_user("Hello, please help me"),
        // Assistant response
        Message::new_assistant("I'll help you").with_request_id(1),
        // Parse error message in XML mode - should be filtered out
        Message::new_user_content(vec![ContentBlock::new_error_tool_result(
            "tool-1-0",
            "Tool error: Unknown tool 'invalid_tool'. Please use only available tools.",
        )]),
        // Regular tool result - should be filtered out
        Message::new_user_content(vec![ContentBlock::new_tool_result(
            "regular-tool-123",
            "File contents here",
        )]),
        // Empty user message (legacy) - should be filtered out
        Message::new_user(""),
        // Another regular user message - should be included
        Message::new_user("Thank you for the help!"),
    ];
    session.tool_executions = Vec::new();
    session.next_request_id = 1;

    let session_instance = SessionInstance::new(session, crate::tools::test_registry());

    // Test the UI message conversion - should filter out tool-result and empty messages
    let ui_messages = session_instance.convert_messages_to_ui_data(ToolSyntax::Xml)?;

    // Should only have 3 messages:
    // 1. "Hello, please help me" (user)
    // 2. "I'll help you" (assistant)
    // 3. "Thank you for the help!" (user)
    assert_eq!(ui_messages.len(), 3);

    // Verify the first message
    assert_eq!(ui_messages[0].role, crate::ui::ui_events::MessageRole::User);
    assert!(ui_messages[0].fragments.iter().any(|f| match f {
        crate::ui::streaming::DisplayFragment::PlainText(text) =>
            text.contains("Hello, please help me"),
        _ => false,
    }));

    // Verify the second message
    assert_eq!(
        ui_messages[1].role,
        crate::ui::ui_events::MessageRole::Assistant
    );
    assert!(ui_messages[1].fragments.iter().any(|f| match f {
        crate::ui::streaming::DisplayFragment::PlainText(text) => text.contains("I'll help you"),
        _ => false,
    }));

    // Verify the third message
    assert_eq!(ui_messages[2].role, crate::ui::ui_events::MessageRole::User);
    assert!(ui_messages[2].fragments.iter().any(|f| match f {
        crate::ui::streaming::DisplayFragment::PlainText(text) =>
            text.contains("Thank you for the help!"),
        _ => false,
    }));

    Ok(())
}

#[test]
fn test_inject_naming_reminder_skips_tool_result_messages() -> Result<()> {
    // This test verifies that:
    // 1. Naming reminders are only added to actual user messages, not tool result messages
    // 2. Text messages are converted to Structured with separate ContentBlocks for original text and reminder
    // 3. Structured messages get the reminder added as an additional ContentBlock
    // Create a mock agent for testing
    let llm_provider = Box::new(MockLLMProvider::new(vec![]));
    let project_manager = Arc::new(MockProjectManager::default());
    let command_executor = Arc::new(create_command_executor_mock());
    let ui = Arc::new(MockUI::default());
    let state_persistence = Box::new(NoOpStatePersistence);

    let components = AgentComponents::new(
        llm_provider,
        project_manager,
        command_executor,
        ui,
        state_persistence,
        crate::tools::test_registry(),
    );

    let session_config = SessionConfig {
        init_path: None,
        initial_project: String::new(),
        tool_syntax: ToolSyntax::Xml,
        use_diff_blocks: false,
        sandbox_policy: SandboxPolicy::DangerFullAccess,
        ..SessionConfig::default()
    };

    let mut agent = Agent::new(components, session_config);

    // Test case 1: User message with text content should get reminder
    let messages = vec![Message::new_user("Hello, help me with a task")];

    let result_messages = agent.shape_request_messages(messages.clone());
    assert_eq!(result_messages.len(), 1);
    assert!(result_messages[0].volatile);

    // The message should now be structured with two ContentBlocks
    if let MessageContent::Structured(blocks) = &result_messages[0].content {
        assert_eq!(blocks.len(), 2);

        // First block should contain the original user text
        if let ContentBlock::Text { text, .. } = &blocks[0] {
            assert_eq!(text, "Hello, help me with a task");
        } else {
            panic!("Expected first block to be text with original user message");
        }

        // Second block should contain the reminder
        if let ContentBlock::Text { text, .. } = &blocks[1] {
            assert!(text.contains("<system-reminder>"));
            assert!(text.contains("name_session"));
        } else {
            panic!("Expected second block to be text with reminder");
        }
    } else {
        panic!("Expected structured content after reminder injection");
    }

    // Test case 2: User message with only tool results should be skipped
    let messages_with_tool_results = vec![
        Message::new_user("Hello, help me with a task"),
        Message::new_assistant_content(vec![ContentBlock::new_text(
            "I'll help you with that task.",
        )])
        .with_request_id(1)
        .with_usage(Usage::zero()),
        Message::new_user_content(vec![ContentBlock::new_tool_result(
            "tool-1-1",
            "Tool execution result",
        )]),
    ];

    let result_messages = agent.shape_request_messages(messages_with_tool_results.clone());
    assert_eq!(result_messages.len(), 3);
    assert!(result_messages[0].volatile);
    assert!(!result_messages[2].volatile);

    // The reminder should be added to the first user message (with text content), not the tool result message
    // The first message should now be structured with two ContentBlocks
    if let MessageContent::Structured(blocks) = &result_messages[0].content {
        assert_eq!(blocks.len(), 2);

        // First block should contain the original user text
        if let ContentBlock::Text { text, .. } = &blocks[0] {
            assert_eq!(text, "Hello, help me with a task");
        } else {
            panic!("Expected first block to be text with original user message");
        }

        // Second block should contain the reminder
        if let ContentBlock::Text { text, .. } = &blocks[1] {
            assert!(text.contains("<system-reminder>"));
            assert!(text.contains("name_session"));
        } else {
            panic!("Expected second block to be text with reminder");
        }
    } else {
        panic!("Expected structured content in first message after reminder injection");
    }

    // The tool result message should remain unchanged
    if let MessageContent::Structured(blocks) = &result_messages[2].content {
        assert_eq!(blocks.len(), 1);
        assert!(matches!(blocks[0], ContentBlock::ToolResult { .. }));
        // No reminder should be added to this message
        for block in blocks {
            if let ContentBlock::Text { text, .. } = block {
                assert!(!text.contains("<system-reminder>"));
            }
        }
    } else {
        panic!("Expected structured content in tool result message");
    }

    // Test case 3: User message with mixed content (text + tool results) should get reminder
    let mixed_message = vec![Message::new_user_content(vec![
        ContentBlock::new_text("Please analyze this file"),
        ContentBlock::new_tool_result("tool-1-1", "Previous tool result"),
    ])];

    let result_messages = agent.shape_request_messages(mixed_message.clone());
    assert_eq!(result_messages.len(), 1);
    assert!(result_messages[0].volatile);

    if let MessageContent::Structured(blocks) = &result_messages[0].content {
        assert_eq!(blocks.len(), 3); // Original text + tool result + reminder text

        // First block should be the original text
        if let ContentBlock::Text { text, .. } = &blocks[0] {
            assert_eq!(text, "Please analyze this file");
        } else {
            panic!("Expected first block to be original text");
        }

        // Second block should be the tool result (unchanged)
        assert!(matches!(blocks[1], ContentBlock::ToolResult { .. }));

        // Third block should be the reminder
        if let ContentBlock::Text { text, .. } = &blocks[2] {
            assert!(text.contains("<system-reminder>"));
            assert!(text.contains("name_session"));
        } else {
            panic!("Expected third block to be reminder text");
        }
    } else {
        panic!("Expected structured content");
    }

    // Test case 4: No reminder should be added if session is already named
    agent.set_session_name("Test Session".to_string());
    let result_messages = agent.shape_request_messages(messages);
    assert_eq!(result_messages.len(), 1);
    assert!(!result_messages[0].volatile);

    // When session is already named, the message should remain unchanged (Text content)
    if let MessageContent::Text(text) = &result_messages[0].content {
        assert_eq!(text, "Hello, help me with a task");
        assert!(!text.contains("<system-reminder>"));
    } else {
        panic!("Expected text content to remain unchanged when session is already named");
    }

    Ok(())
}

#[test]
fn test_update_tool_call_in_text_with_offsets() -> Result<()> {
    use crate::agent::ToolSyntax;
    use crate::agent::runner::Agent;
    use crate::tools::ToolRequest;
    use serde_json::json;

    // Test XML syntax with offset replacement
    let original_text = concat!(
        "I'll write the file for you.\n",
        "\n",
        "<tool:write_file>\n",
        "<param:project>test-project</param:project>\n",
        "<param:path>some_file.ts</param:path>\n",
        "<param:content>\n",
        "console.log('result:',1+1);\n",
        "</param:content>\n",
        "</tool:write_file>\n",
        "\n",
        "Let me know if you need anything else."
    );

    // Parse the original text using the XML parser to extract the actual tool block with offsets
    use llm::{ContentBlock, LLMResponse, Usage};

    let parser = crate::tool_dialects::dialect_for(ToolSyntax::Xml);
    let llm_response = LLMResponse {
        content: vec![ContentBlock::new_text(original_text)],
        usage: Usage::zero(),
        rate_limit_info: None,
        stop_reason: None,
    };

    let (parsed_tools, _) =
        parser.extract_requests(&llm_response, 123, 0, &crate::tools::test_registry())?;
    assert_eq!(parsed_tools.len(), 1);

    let parsed_tool = &parsed_tools[0];
    assert_eq!(parsed_tool.name, "write_file");
    assert!(parsed_tool.start_offset.is_some());
    assert!(parsed_tool.end_offset.is_some());

    // Create an updated request using the parsed tool's ID and offsets, but with new input
    let updated_request = ToolRequest {
        id: parsed_tool.id.clone(),
        name: parsed_tool.name.clone(),
        input: json!({
            "project": "test-project",
            "path": "some_file.ts",
            // Simulate content has been formatted on save
            "content": "console.log(\"result:\", 1 + 1)",
        }),
        start_offset: parsed_tool.start_offset,
        end_offset: parsed_tool.end_offset,
    };

    // Build expected text by simulating what the formatter would produce
    // The XML formatter adds a trailing newline after </tool:name>, which creates an extra newline
    let expected_text = concat!(
        "I'll write the file for you.\n",
        "\n",
        "<tool:write_file>\n",
        "<param:project>test-project</param:project>\n",
        "<param:path>some_file.ts</param:path>\n",
        "<param:content>\n",
        "console.log(\"result:\", 1 + 1)\n",
        "</param:content>\n",
        "</tool:write_file>\n", // Formatter adds this newline
        "\n",                   // Original newline from text
        "\n",                   // This creates an extra newline due to formatter
        "Let me know if you need anything else."
    );

    let result = Agent::update_tool_call_in_text_static(
        original_text,
        &updated_request,
        &*crate::tool_dialects::dialect_for(ToolSyntax::Xml),
        &crate::tools::test_registry(),
    )?;

    // Should have replaced the tool block exactly
    assert_eq!(expected_text, result);

    Ok(())
}

#[test]
fn test_update_tool_call_in_text_caret_syntax() -> Result<()> {
    use crate::agent::ToolSyntax;
    use crate::agent::runner::Agent;
    use crate::tools::ToolRequest;
    use serde_json::json;

    // Test Caret syntax with offset replacement
    let original_text = concat!(
        "Let me write a file for you.\n",
        "\n",
        "^^^write_file\n",
        "project: old-project\n",
        "path: old-file.txt\n",
        "content: old content\n",
        "^^^\n",
        "\n",
        "Done!"
    );

    // Parse the original text using the Caret parser to extract the actual tool block with offsets
    use llm::{ContentBlock, LLMResponse, Usage};

    let parser = crate::tool_dialects::dialect_for(ToolSyntax::Caret);
    let llm_response = LLMResponse {
        content: vec![ContentBlock::new_text(original_text)],
        usage: Usage::zero(),
        rate_limit_info: None,
        stop_reason: None,
    };

    let (parsed_tools, _) =
        parser.extract_requests(&llm_response, 456, 0, &crate::tools::test_registry())?;
    assert_eq!(parsed_tools.len(), 1);

    let parsed_tool = &parsed_tools[0];
    assert_eq!(parsed_tool.name, "write_file");
    assert!(parsed_tool.start_offset.is_some());
    assert!(parsed_tool.end_offset.is_some());

    // Create an updated request using the parsed tool's ID and offsets, but with new input
    let updated_request = ToolRequest {
        id: parsed_tool.id.clone(),
        name: parsed_tool.name.clone(),
        input: json!({
            "project": "new-project",
            "path": "new-file.txt",
            "content": "new content here"
        }),
        start_offset: parsed_tool.start_offset,
        end_offset: parsed_tool.end_offset,
    };

    // Build expected text by simulating what the formatter would produce
    // The Caret formatter adds a trailing newline after ^^^, which creates an extra newline
    let expected_text = concat!(
        "Let me write a file for you.\n",
        "\n",
        "^^^write_file\n",
        "project: new-project\n",
        "path: new-file.txt\n",
        "content ---\n",
        "new content here\n",
        "--- content\n",
        "^^^\n", // Formatter adds this newline
        "\n",    // Original newline from text
        "\n",    // This creates an extra newline due to formatter
        "Done!"
    );

    let result = Agent::update_tool_call_in_text_static(
        original_text,
        &updated_request,
        &*crate::tool_dialects::dialect_for(ToolSyntax::Caret),
        &crate::tools::test_registry(),
    )?;

    // Should have replaced the tool block exactly
    assert_eq!(expected_text, result);

    Ok(())
}

#[test]
fn test_update_tool_call_in_text_fallback_mode() -> Result<()> {
    use crate::agent::ToolSyntax;
    use crate::agent::runner::Agent;
    use crate::tools::ToolRequest;
    use serde_json::json;

    // Test fallback mode when offsets are missing
    let original_text = "Here's some original text with a tool call.";

    let updated_request = ToolRequest {
        id: "tool-789-1".to_string(),
        name: "read_files".to_string(),
        input: json!({
            "project": "test-project",
            "paths": ["test-file.txt"]
        }),
        start_offset: None, // No offset information
        end_offset: None,
    };

    let result = Agent::update_tool_call_in_text_static(
        original_text,
        &updated_request,
        &*crate::tool_dialects::dialect_for(ToolSyntax::Xml),
        &crate::tools::test_registry(),
    )?;

    // Should have appended the updated tool call
    assert!(result.contains(original_text));
    assert!(result.contains("<!-- Tool call tool-789-1 was updated after auto-formatting -->"));
    assert!(result.contains("<tool:read_files>"));
    assert!(result.contains("<param:project>test-project</param:project>"));
    assert!(result.contains("<param:path>test-file.txt</param:path>"));
    assert!(result.contains("</tool:read_files>"));

    Ok(())
}

#[tokio::test]
async fn test_load_keeps_native_dangling_tool_request_and_repairs_the_prompt() -> Result<()> {
    let mock_llm = MockLLMProvider::new(vec![]);
    let components = AgentComponents::new(
        Box::new(mock_llm),
        Arc::new(MockProjectManager::new()),
        Arc::new(create_command_executor_mock()),
        Arc::new(MockUI::default()),
        Box::new(NoOpStatePersistence),
        crate::tools::test_registry(),
    );

    let session_config = SessionConfig {
        tool_syntax: ToolSyntax::Native,
        ..SessionConfig::default()
    };

    let mut agent = Agent::new(components, session_config.clone());
    agent.disable_naming_reminders();

    let user_message = Message::new_user("Please inspect the project.");
    let assistant_message = Message::new_assistant_content(vec![
        ContentBlock::new_text("I'll read the file now."),
        ContentBlock::new_tool_use(
            "tool-1-1",
            "read_files",
            serde_json::json!({
                "project": "test",
                "paths": ["README.md"]
            }),
        ),
    ])
    .with_request_id(1);

    let session_state = SessionState::from_messages(
        "native-session",
        "Native Session",
        vec![user_message, assistant_message],
        session_config.clone(),
    );

    agent.load_from_session_state(session_state).await?;

    let history = agent.message_history_for_tests();
    assert_eq!(history.len(), 2);
    assert!(matches!(history[1].role, MessageRole::Assistant));
    let prompt = agent.render_tool_results_in_messages();
    assert_eq!(prompt.len(), 3);
    assert!(serde_json::to_string(&prompt[2])?.contains("did not run"));
    assert!(matches!(history[0].role, MessageRole::User));

    Ok(())
}

#[tokio::test]
async fn test_load_keeps_native_dangling_tool_request_before_a_followup_user_message() -> Result<()>
{
    let mock_llm = MockLLMProvider::new(vec![]);
    let components = AgentComponents::new(
        Box::new(mock_llm),
        Arc::new(MockProjectManager::new()),
        Arc::new(create_command_executor_mock()),
        Arc::new(MockUI::default()),
        Box::new(NoOpStatePersistence),
        crate::tools::test_registry(),
    );

    let session_config = SessionConfig {
        tool_syntax: ToolSyntax::Native,
        ..SessionConfig::default()
    };

    let mut agent = Agent::new(components, session_config.clone());
    agent.disable_naming_reminders();

    let user_message = Message::new_user("Please inspect the project.");
    let assistant_message = Message::new_assistant_content(vec![
        ContentBlock::new_text("I'll read the file now."),
        ContentBlock::new_tool_use(
            "tool-1-1",
            "read_files",
            serde_json::json!({
                "project": "test",
                "paths": ["README.md"]
            }),
        ),
    ])
    .with_request_id(1);
    let followup_user_message = Message::new_user("Also check the contributing guide.");

    let session_state = SessionState::from_messages(
        "native-session",
        "Native Session",
        vec![
            user_message.clone(),
            assistant_message,
            followup_user_message.clone(),
        ],
        session_config.clone(),
    );

    agent.load_from_session_state(session_state).await?;

    let history = agent.message_history_for_tests();
    assert_eq!(history.len(), 3);
    assert!(matches!(history[0].role, MessageRole::User));
    assert!(matches!(history[1].role, MessageRole::Assistant));
    assert!(matches!(history[2].role, MessageRole::User));
    assert_eq!(agent.render_tool_results_in_messages().len(), 4);
    match &history[0].content {
        MessageContent::Text(content) => assert_eq!(content, "Please inspect the project."),
        _ => panic!("Expected initial user message to be preserved"),
    }
    match &history[2].content {
        MessageContent::Text(content) => assert_eq!(content, "Also check the contributing guide."),
        _ => panic!("Expected follow-up user message to be preserved"),
    }

    Ok(())
}

#[tokio::test]
async fn test_load_keeps_xml_dangling_tool_request_and_repairs_the_prompt() -> Result<()> {
    let mock_llm = MockLLMProvider::new(vec![]);
    let components = AgentComponents::new(
        Box::new(mock_llm),
        Arc::new(MockProjectManager::new()),
        Arc::new(create_command_executor_mock()),
        Arc::new(MockUI::default()),
        Box::new(NoOpStatePersistence),
        crate::tools::test_registry(),
    );

    let session_config = SessionConfig {
        tool_syntax: ToolSyntax::Xml,
        ..SessionConfig::default()
    };

    let mut agent = Agent::new(components, session_config.clone());
    agent.disable_naming_reminders();

    let user_message = Message::new_user("Find the TODOs.");
    let assistant_text = concat!(
        "Searching for TODOs now.\n\n",
        "<tool:search_files>\n",
        "<param:project>test</param:project>\n",
        "<param:regex>TODO</param:regex>\n",
        "</tool:search_files>\n"
    );
    let assistant_message =
        Message::new_assistant_content(vec![ContentBlock::new_text(assistant_text)])
            .with_request_id(1);

    let session_state = SessionState::from_messages(
        "xml-session",
        "XML Session",
        vec![user_message, assistant_message],
        session_config.clone(),
    );

    agent.load_from_session_state(session_state).await?;

    let history = agent.message_history_for_tests();
    assert_eq!(history.len(), 2);
    assert!(matches!(history[1].role, MessageRole::Assistant));
    let prompt = agent.render_tool_results_in_messages();
    assert_eq!(prompt.len(), 3);
    assert!(serde_json::to_string(&prompt[2])?.contains("did not run"));
    assert!(matches!(history[0].role, MessageRole::User));

    Ok(())
}

#[tokio::test]
async fn test_load_keeps_assistant_messages_without_tool_requests() -> Result<()> {
    let mock_llm = MockLLMProvider::new(vec![]);
    let components = AgentComponents::new(
        Box::new(mock_llm),
        Arc::new(MockProjectManager::new()),
        Arc::new(create_command_executor_mock()),
        Arc::new(MockUI::default()),
        Box::new(NoOpStatePersistence),
        crate::tools::test_registry(),
    );

    let session_config = SessionConfig {
        tool_syntax: ToolSyntax::Native,
        ..SessionConfig::default()
    };

    let mut agent = Agent::new(components, session_config.clone());
    agent.disable_naming_reminders();

    let user_message = Message::new_user("Summarize the repo.");
    let assistant_message = Message::new_assistant("Here is a summary of the repository.");

    let session_state = SessionState::from_messages(
        "text-session",
        "Regular Session",
        vec![user_message.clone(), assistant_message.clone()],
        session_config.clone(),
    );

    agent.load_from_session_state(session_state).await?;

    let history = agent.message_history_for_tests();
    assert_eq!(history.len(), 2);
    assert!(matches!(history[0].role, MessageRole::User));
    assert!(matches!(history[1].role, MessageRole::Assistant));
    match (&history[1].content, &assistant_message.content) {
        (MessageContent::Text(actual), MessageContent::Text(expected)) => {
            assert_eq!(actual, expected);
        }
        _ => panic!("Expected assistant text content to be preserved"),
    }

    Ok(())
}

#[tokio::test]
async fn test_render_tool_results_generates_not_run_results_for_missing_executions() -> Result<()> {
    // This test verifies that when an assistant message contains ToolUse blocks
    // but no corresponding ToolResult, the prompt supplies an unknown outcome
    // rather than claiming cancellation or silently repeating side effects.

    let mock_llm = MockLLMProvider::new(vec![]);
    let components = AgentComponents::new(
        Box::new(mock_llm),
        Arc::new(MockProjectManager::new()),
        Arc::new(create_command_executor_mock()),
        Arc::new(MockUI::default()),
        Box::new(NoOpStatePersistence),
        crate::tools::test_registry(),
    );

    let session_config = SessionConfig {
        tool_syntax: ToolSyntax::Native,
        ..SessionConfig::default()
    };

    let mut agent = Agent::new(components, session_config);
    agent.disable_naming_reminders();

    // Simulate a scenario where:
    // 1. User asks a question
    // 2. Assistant responds with a tool call
    // 3. User interrupts the tool execution (no ToolResult message added)
    // 4. User asks a follow-up question

    // Add user message
    agent.append_message(Message::new_user("Please run the tests."))?;

    // Add assistant message with a tool call (simulating what LLM returned)
    agent.append_message(
        Message::new_assistant_content(vec![
            ContentBlock::new_text("I'll run the tests for you."),
            ContentBlock::new_tool_use(
                "tool-1-1",
                "execute_command",
                serde_json::json!({
                    "project": "test",
                    "command_line": "cargo test"
                }),
            ),
        ])
        .with_request_id(1),
    )?;

    // Note: We do NOT add a ToolResult message - simulating user interruption

    // Add another user message (user continues the conversation)
    agent.append_message(Message::new_user("Never mind, let's do something else."))?;

    // Now call render_tool_results_in_messages - this is what gets sent to the LLM
    let rendered_messages = agent.render_tool_results_in_messages();

    // We should have:
    // 1. Original user message
    // 2. Assistant message with tool call
    // 3. Synthetic user message with unknown tool result
    // 4. Follow-up user message
    assert_eq!(
        rendered_messages.len(),
        4,
        "Expected 4 messages: user, assistant, unknown tool result, follow-up user"
    );

    // Verify the synthetic unknown tool result was inserted
    let unknown_message = &rendered_messages[2];
    assert_eq!(unknown_message.role, MessageRole::User);

    if let MessageContent::Structured(blocks) = &unknown_message.content {
        assert_eq!(blocks.len(), 1);
        if let ContentBlock::ToolResult {
            tool_use_id,
            content,
            is_error,
            ..
        } = &blocks[0]
        {
            assert_eq!(tool_use_id, "tool-1-1");
            assert!(content.contains("did not run"));
            assert!(is_error.unwrap_or(false));
        } else {
            panic!("Expected ToolResult block");
        }
    } else {
        panic!("Expected Structured content for unknown tool result");
    }

    // Verify the follow-up user message is still present
    let followup_message = &rendered_messages[3];
    assert_eq!(followup_message.role, MessageRole::User);
    if let MessageContent::Text(text) = &followup_message.content {
        assert_eq!(text, "Never mind, let's do something else.");
    } else {
        panic!("Expected Text content for follow-up message");
    }

    Ok(())
}

#[tokio::test]
async fn test_render_tool_results_preserves_existing_tool_results() -> Result<()> {
    // This test verifies that when tool results already exist, we don't add
    // synthetic unknown results for them.

    let mock_llm = MockLLMProvider::new(vec![]);
    let components = AgentComponents::new(
        Box::new(mock_llm),
        Arc::new(MockProjectManager::new()),
        Arc::new(create_command_executor_mock()),
        Arc::new(MockUI::default()),
        Box::new(NoOpStatePersistence),
        crate::tools::test_registry(),
    );

    let session_config = SessionConfig {
        tool_syntax: ToolSyntax::Native,
        ..SessionConfig::default()
    };

    let mut agent = Agent::new(components, session_config);
    agent.disable_naming_reminders();

    // Simulate a normal scenario where tool execution completed successfully

    // Add user message
    agent.append_message(Message::new_user("Read the README."))?;

    // Add assistant message with a tool call
    agent.append_message(
        Message::new_assistant_content(vec![
            ContentBlock::new_text("I'll read the README file."),
            ContentBlock::new_tool_use(
                "tool-1-1",
                "read_files",
                serde_json::json!({
                    "project": "test",
                    "paths": ["README.md"]
                }),
            ),
        ])
        .with_request_id(1),
    )?;

    // Add the tool result (normal execution completed)
    agent.append_message(Message::new_user_content(vec![ContentBlock::ToolResult {
        tool_use_id: "tool-1-1".to_string(),
        content: llm::ToolResultContent::text("File contents here"),
        is_error: None,
        start_time: None,
        end_time: None,
    }]))?;

    // Now call render_tool_results_in_messages
    let rendered_messages = agent.render_tool_results_in_messages();

    // We should have exactly 3 messages - no synthetic unknown results added
    assert_eq!(
        rendered_messages.len(),
        3,
        "Expected 3 messages: user, assistant, tool result"
    );

    // Verify the tool result is the original one (not a unknown one)
    let result_message = &rendered_messages[2];
    if let MessageContent::Structured(blocks) = &result_message.content
        && let ContentBlock::ToolResult {
            tool_use_id,
            content,
            is_error,
            ..
        } = &blocks[0]
    {
        assert_eq!(tool_use_id, "tool-1-1");
        // Content should be the original, not "unknown"
        assert!(content.contains("File contents") || content.is_empty());
        // Should not be marked as error
        assert!(!is_error.unwrap_or(false));
    }

    Ok(())
}

#[tokio::test]
async fn test_render_tool_results_handles_multiple_missing_tools() -> Result<()> {
    // This test verifies that multiple unknown tool calls are all handled correctly.

    let mock_llm = MockLLMProvider::new(vec![]);
    let components = AgentComponents::new(
        Box::new(mock_llm),
        Arc::new(MockProjectManager::new()),
        Arc::new(create_command_executor_mock()),
        Arc::new(MockUI::default()),
        Box::new(NoOpStatePersistence),
        crate::tools::test_registry(),
    );

    let session_config = SessionConfig {
        tool_syntax: ToolSyntax::Native,
        ..SessionConfig::default()
    };

    let mut agent = Agent::new(components, session_config);
    agent.disable_naming_reminders();

    // Add user message
    agent.append_message(Message::new_user("Check the project."))?;

    // Add assistant message with multiple tool calls (all unknown)
    agent.append_message(
        Message::new_assistant_content(vec![
            ContentBlock::new_text("I'll check multiple things."),
            ContentBlock::new_tool_use(
                "tool-1-1",
                "read_files",
                serde_json::json!({
                    "project": "test",
                    "paths": ["file1.txt"]
                }),
            ),
            ContentBlock::new_tool_use(
                "tool-1-2",
                "execute_command",
                serde_json::json!({
                    "project": "test",
                    "command_line": "ls -la"
                }),
            ),
        ])
        .with_request_id(1),
    )?;

    // No tool results added - both unknown

    // Now call render_tool_results_in_messages
    let rendered_messages = agent.render_tool_results_in_messages();

    // We should have:
    // 1. Original user message
    // 2. Assistant message with tool calls
    // 3. Synthetic user message with both unknown tool results
    assert_eq!(
        rendered_messages.len(),
        3,
        "Expected 3 messages: user, assistant, unknown tool results"
    );

    // Verify the synthetic unknown results
    let unknown_message = &rendered_messages[2];
    assert_eq!(unknown_message.role, MessageRole::User);

    if let MessageContent::Structured(blocks) = &unknown_message.content {
        assert_eq!(blocks.len(), 2, "Should have 2 unknown tool results");

        // Check first unknown result
        if let ContentBlock::ToolResult {
            tool_use_id,
            content,
            is_error,
            ..
        } = &blocks[0]
        {
            assert_eq!(tool_use_id, "tool-1-1");
            assert!(content.contains("did not run"));
            assert!(is_error.unwrap_or(false));
        } else {
            panic!("Expected ToolResult block for first unknown tool");
        }

        // Check second unknown result
        if let ContentBlock::ToolResult {
            tool_use_id,
            content,
            is_error,
            ..
        } = &blocks[1]
        {
            assert_eq!(tool_use_id, "tool-1-2");
            assert!(content.contains("did not run"));
            assert!(is_error.unwrap_or(false));
        } else {
            panic!("Expected ToolResult block for second unknown tool");
        }
    } else {
        panic!("Expected Structured content for unknown tool results");
    }

    Ok(())
}

#[tokio::test]
async fn large_tool_results_reach_the_model_as_a_stub_with_the_spill_file() -> Result<()> {
    // A command's result above the threshold goes to a spill file; the next
    // request carries only a stub with the file's path and a preview.
    // read_files limits its output itself, so a large file the model asked
    // for in full still arrives in full.
    let large_content: String = (1..=5000).map(|n| format!("line {n}\n")).collect();
    let mut files = HashMap::new();
    files.insert(PathBuf::from("./root/big.txt"), large_content.clone());
    let explorer = crate::mocks::MockExplorer::new(files, None);
    let project_manager = MockProjectManager::new().with_project_path(
        "test",
        PathBuf::from("./root"),
        Box::new(explorer),
    );
    let mock_llm = MockLLMProvider::new(vec![
        Ok(create_test_response_text("Done.")),
        Ok(create_test_response(
            "read-big-file",
            "read_files",
            serde_json::json!({
                "project": "test",
                "paths": ["big.txt"],
                "ignore_size_limit": true
            }),
            "Let me read this large file",
        )),
        Ok(create_test_response(
            "cat-big-file",
            "execute_command",
            serde_json::json!({
                "project": "test",
                "command_line": "cat big.txt"
            }),
            "Let me print this large file",
        )),
    ]);
    let mock_llm_ref = mock_llm.clone();
    let command_executor =
        MockCommandExecutor::new(vec![Ok(CommandOutput::success(large_content.clone()))]);
    let spill_dir = tempdir()?;
    let mut components = AgentComponents::new(
        Box::new(mock_llm),
        Arc::new(project_manager),
        Arc::new(command_executor),
        Arc::new(MockUI::default()),
        Box::new(NoOpStatePersistence),
        crate::tools::test_registry(),
    );
    components.output_spill = Some(Arc::new(crate::tools::output_spill::OutputSpill::new(
        spill_dir.path().to_path_buf(),
    )));
    let session_config = SessionConfig {
        init_path: Some(PathBuf::from("./test_path")),
        initial_project: String::new(),
        tool_syntax: ToolSyntax::Native,
        use_diff_blocks: false,
        sandbox_policy: SandboxPolicy::DangerFullAccess,
        ..SessionConfig::default()
    };
    let mut agent = Agent::new(components, session_config);
    agent.disable_naming_reminders();

    agent
        .start_with_task("Look at the big file".to_string())
        .await?;

    let requests = mock_llm_ref.get_requests();
    assert_eq!(requests.len(), 3);
    let result_of = |id: &str| {
        requests[2]
            .messages
            .iter()
            .find_map(|msg| match &msg.content {
                MessageContent::Structured(blocks) => blocks.iter().find_map(|block| match block {
                    ContentBlock::ToolResult {
                        tool_use_id,
                        content,
                        ..
                    } if tool_use_id == id => Some(content.text_content().to_string()),
                    _ => None,
                }),
                MessageContent::Text(_) => None,
            })
            .unwrap_or_else(|| panic!("result of {id} in the last request"))
    };

    let result = result_of("cat-big-file");
    assert!(result.len() < 4 * 1024, "{} bytes", result.len());
    assert!(result.contains("too large to show in full"), "{result}");
    assert!(
        result.contains("line 1\n") && result.contains("line 5000"),
        "{result}"
    );
    assert!(!result.contains("line 2500\n"), "{result}");
    let path = result
        .split("saved in the file ")
        .nth(1)
        .and_then(|rest| rest.lines().next())
        .expect("spill path in the stub");
    assert!(PathBuf::from(path).starts_with(spill_dir.path().canonicalize()?));
    let saved = std::fs::read_to_string(path)?;
    assert!(
        saved.contains(&large_content),
        "the file holds the full result"
    );

    let read = result_of("read-big-file");
    assert!(read.contains("line 2500\n"), "read_files is not spilled");
    Ok(())
}

#[tokio::test]
async fn test_prompt_too_long_replaces_large_tool_results() -> Result<()> {
    // Scenario: LLM calls read_files on a large file, the result is big (>50KB),
    // then the *next* LLM call fails with "prompt is too long".
    // Expected: the large tool result is replaced with a PromptTooLongError,
    // the UI is notified, and the LLM is retried successfully.

    // Create an explorer with a large file (100KB, well above the 50KB threshold)
    let large_content = "x".repeat(100 * 1024);
    let mut files = HashMap::new();
    files.insert(PathBuf::from("./root/big.txt"), large_content);
    files.insert(
        PathBuf::from("./root/test.txt"),
        "line 1\nline 2\n".to_string(),
    );
    let explorer = crate::mocks::MockExplorer::new(files, None);

    let project_manager = MockProjectManager::new().with_project_path(
        "test",
        PathBuf::from("./root"),
        Box::new(explorer),
    );

    // Response sequence (remember: Vec is a stack, last = popped first):
    //  1. LLM requests read_files on big.txt (tool call)
    //  2. "prompt is too long" error (after tool execution, on next LLM call)
    //  3. LLM responds normally after replacement (text only, triggers GetUserInput)
    let mock_llm = MockLLMProvider::new(vec![
        // Third response (popped last): success after replacement
        Ok(create_test_response_text(
            "I see the file was too large. Let me try a different approach.",
        )),
        // Second response (popped second): prompt too long error
        Err(anyhow::anyhow!(
            "Invalid request: prompt is too long: 500000 tokens > 200000 maximum"
        )),
        // First response (popped first): LLM asks to read the large file
        Ok(create_test_response(
            "read-big-file",
            "read_files",
            serde_json::json!({
                "project": "test",
                "paths": ["big.txt"],
                "ignore_size_limit": true
            }),
            "Let me read this large file",
        )),
    ]);
    let mock_llm_ref = mock_llm.clone();
    let ui = Arc::new(MockUI::default());

    let components = AgentComponents::new(
        Box::new(mock_llm),
        Arc::new(project_manager),
        Arc::new(create_command_executor_mock()),
        ui.clone(),
        Box::new(NoOpStatePersistence),
        crate::tools::test_registry(),
    );

    let session_config = SessionConfig {
        init_path: Some(PathBuf::from("./test_path")),
        initial_project: String::new(),
        tool_syntax: ToolSyntax::Native,
        use_diff_blocks: false,
        sandbox_policy: SandboxPolicy::DangerFullAccess,
        ..SessionConfig::default()
    };

    let mut agent = Agent::new(components, session_config);
    agent.disable_naming_reminders();

    agent
        .start_with_task("Read the big file".to_string())
        .await?;

    // Verify: 3 LLM requests were made:
    //  1. Initial task → LLM returns read_files tool call
    //  2. After tool execution → "prompt too long" error
    //  3. After replacement → LLM responds with text (triggers GetUserInput)
    let requests = mock_llm_ref.get_requests();
    assert_eq!(
        requests.len(),
        3,
        "Expected 3 requests (tool call, prompt-too-long, retry after replacement)"
    );

    // The retry request (3rd, index 2) should contain a ToolResult with is_error=true
    let retry_request = &requests[2];
    let has_error_tool_result = retry_request.messages.iter().any(|msg| {
        if let MessageContent::Structured(blocks) = &msg.content {
            blocks.iter().any(|block| {
                matches!(
                    block,
                    ContentBlock::ToolResult {
                        is_error: Some(true),
                        ..
                    }
                )
            })
        } else {
            false
        }
    });
    assert!(
        has_error_tool_result,
        "Expected retry request to contain an error ToolResult after replacement"
    );

    // Verify the UI received an UpdateToolStatus event with Error status
    let events = ui.events();
    let has_tool_error_update = events.iter().any(|event| {
        matches!(
            event,
            UiEvent::UpdateToolStatus {
                tool_id,
                status: crate::ui::ToolStatus::Error,
                message: Some(msg),
                ..
            } if tool_id == "read-big-file" && msg.contains("Prompt Too Long")
        )
    });
    assert!(
        has_tool_error_update,
        "Expected UI to receive UpdateToolStatus with Error for the replaced tool"
    );

    Ok(())
}

#[tokio::test]
async fn test_prompt_too_long_fallback_drops_exchange_and_compacts() -> Result<()> {
    // Scenario: LLM calls read_files with a small result (<50KB), then the next
    // LLM call fails with "prompt is too long".  Since the tool result is below
    // the 50KB replacement threshold, the agent should drop the last exchange
    // and force compaction.

    let mock_project_manager = MockProjectManager::new();

    // Response sequence (stack order, last = popped first):
    //  1. LLM requests read_files on small file → tool call with small result
    //  2. "prompt is too long" error
    //  3. Compaction summary response (non-streaming, from perform_compaction)
    //  4. LLM responds normally after compaction
    let mock_llm = MockLLMProvider::new(vec![
        // Fourth (popped last): normal response after compaction
        Ok(create_test_response_text(
            "I'll try a different approach after compaction.",
        )),
        // Third (popped third): compaction summary response (consumed by perform_compaction)
        Ok(LLMResponse {
            content: vec![ContentBlock::new_text("Summary: user asked to read a file")],
            usage: Usage {
                input_tokens: 20,
                output_tokens: 10,
                cache_creation_input_tokens: 0,
                cache_read_input_tokens: 0,
            },
            rate_limit_info: None,
            stop_reason: None,
        }),
        // Second (popped second): prompt too long error
        Err(anyhow::anyhow!(
            "Invalid request: prompt is too long: 300000 tokens > 200000 maximum"
        )),
        // First (popped first): LLM asks to read a small file
        Ok(create_test_response(
            "read-small-file",
            "read_files",
            serde_json::json!({
                "project": "test",
                "paths": ["test.txt"]
            }),
            "Let me read this file",
        )),
    ]);
    let mock_llm_ref = mock_llm.clone();
    let ui = Arc::new(MockUI::default());

    let components = AgentComponents::new(
        Box::new(mock_llm),
        Arc::new(mock_project_manager),
        Arc::new(create_command_executor_mock()),
        ui.clone(),
        Box::new(NoOpStatePersistence),
        crate::tools::test_registry(),
    );

    let session_config = SessionConfig {
        init_path: Some(PathBuf::from("./test_path")),
        initial_project: String::new(),
        tool_syntax: ToolSyntax::Native,
        use_diff_blocks: false,
        sandbox_policy: SandboxPolicy::DangerFullAccess,
        ..SessionConfig::default()
    };

    let mut agent = Agent::new(components, session_config);
    agent.disable_naming_reminders();

    agent.start_with_task("Read the file".to_string()).await?;

    // Verify: 4 LLM requests were made:
    //  1. Initial task → LLM returns read_files tool call
    //  2. After tool execution → "prompt too long" error
    //  3. Compaction summary (non-streaming)
    //  4. After compaction → LLM responds with text (triggers GetUserInput)
    let requests = mock_llm_ref.get_requests();
    assert_eq!(
        requests.len(),
        4,
        "Expected 4 requests (tool call, prompt-too-long, compaction, post-compaction)"
    );

    // The compaction request (3rd, index 2) should contain the compaction prompt marker
    let compaction_request = &requests[2];
    let has_compaction_prompt = compaction_request.messages.iter().any(|msg| {
        matches!(&msg.content, MessageContent::Text(text) if text.contains("system-compaction"))
    });
    assert!(
        has_compaction_prompt,
        "Expected compaction prompt in the third request"
    );

    // After compaction, the message history should contain a compaction summary
    let has_compaction_summary = agent
        .message_history_for_tests()
        .iter()
        .any(|m| m.is_compaction_summary);
    assert!(
        has_compaction_summary,
        "Expected compaction summary in message history"
    );

    // Compaction omits the exchange from the prompt, not from canonical history.
    let has_tool_result = agent.message_history_for_tests().iter().any(|msg| {
        if let MessageContent::Structured(blocks) = &msg.content {
            blocks.iter().any(|b| {
                matches!(
                    b,
                    ContentBlock::ToolResult {
                        tool_use_id,
                        ..
                    } if tool_use_id == "read-small-file"
                )
            })
        } else {
            false
        }
    });
    assert!(
        has_tool_result,
        "The prompt projection must retain canonical tool evidence"
    );

    // Verify UI received compaction divider
    let streaming_output = ui.get_streaming_output();
    let has_compaction = streaming_output
        .iter()
        .any(|s| s.starts_with("[Conversation compacted]"));
    assert!(
        has_compaction,
        "Expected compaction divider in UI streaming output"
    );

    Ok(())
}

// ============================================================================
// Permission tier gating
// ============================================================================

/// Mediator returning a fixed decision and counting how often it is asked.
struct ScriptedPermissionMediator {
    decision: tools_core::PermissionDecision,
    calls: std::sync::atomic::AtomicUsize,
}

impl ScriptedPermissionMediator {
    fn new(decision: tools_core::PermissionDecision) -> Self {
        Self {
            decision,
            calls: std::sync::atomic::AtomicUsize::new(0),
        }
    }

    fn call_count(&self) -> usize {
        self.calls.load(std::sync::atomic::Ordering::Relaxed)
    }
}

#[async_trait::async_trait]
impl tools_core::PermissionMediator for ScriptedPermissionMediator {
    async fn request_permission(
        &self,
        _request: tools_core::PermissionRequest<'_>,
    ) -> Result<tools_core::PermissionDecision> {
        self.calls
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Ok(self.decision)
    }
}

fn permission_test_session_config() -> SessionConfig {
    SessionConfig {
        init_path: Some(PathBuf::from("./test_path")),
        initial_project: String::new(),
        tool_syntax: ToolSyntax::Native,
        use_diff_blocks: false,
        sandbox_policy: SandboxPolicy::DangerFullAccess,
        ..SessionConfig::default()
    }
}

#[tokio::test]
async fn test_write_tier_denied_tool_reports_error_to_llm() -> Result<()> {
    let mock_llm = MockLLMProvider::new(vec![
        Ok(create_test_response_text("Understood, stopping.")),
        Ok(create_test_response(
            "del-1",
            "delete_files",
            serde_json::json!({
                "project": "test",
                "paths": ["a.txt"]
            }),
            "Deleting a file",
        )),
    ]);
    let mock_llm_ref = mock_llm.clone();
    let mediator = Arc::new(ScriptedPermissionMediator::new(
        tools_core::PermissionDecision::Denied,
    ));

    let components = AgentComponents {
        permission_handler: Some(mediator.clone()),
        permissions: tools_core::ToolPermissions::new(tools_core::PermissionTier::WriteTools),
        ..AgentComponents::new(
            Box::new(mock_llm),
            Arc::new(MockProjectManager::new()),
            Arc::new(create_command_executor_mock()),
            Arc::new(MockUI::default()),
            Box::new(NoOpStatePersistence),
            crate::tools::test_registry(),
        )
    };

    let mut agent = Agent::new(components, permission_test_session_config());
    agent.disable_naming_reminders();
    agent.start_with_task("Test task".to_string()).await?;

    assert_eq!(mediator.call_count(), 1);

    // The denial must be reported to the LLM as an error tool result.
    let requests = mock_llm_ref.get_requests();
    assert_eq!(requests.len(), 2);
    let followup = &requests[1];
    let last_message = followup.messages.last().unwrap();
    let MessageContent::Structured(blocks) = &last_message.content else {
        panic!("Expected structured content in follow-up message");
    };
    let ContentBlock::ToolResult {
        tool_use_id,
        content,
        is_error,
        ..
    } = &blocks[0]
    else {
        panic!("Expected ToolResult block");
    };
    assert_eq!(tool_use_id, "del-1");
    assert!(is_error.unwrap_or(false));
    assert!(content.contains("denied permission"));

    Ok(())
}

#[tokio::test]
async fn test_write_tier_does_not_ask_for_read_only_tools() -> Result<()> {
    let mock_llm = MockLLMProvider::new(vec![
        Ok(create_test_response_text("Done.")),
        Ok(create_test_response(
            "read-1",
            "read_files",
            serde_json::json!({
                "project": "test",
                "paths": ["test.txt"]
            }),
            "Reading a file",
        )),
    ]);
    let mediator = Arc::new(ScriptedPermissionMediator::new(
        tools_core::PermissionDecision::Denied,
    ));

    let components = AgentComponents {
        permission_handler: Some(mediator.clone()),
        permissions: tools_core::ToolPermissions::new(tools_core::PermissionTier::WriteTools),
        ..AgentComponents::new(
            Box::new(mock_llm),
            Arc::new(MockProjectManager::new()),
            Arc::new(create_command_executor_mock()),
            Arc::new(MockUI::default()),
            Box::new(NoOpStatePersistence),
            crate::tools::test_registry(),
        )
    };

    let mut agent = Agent::new(components, permission_test_session_config());
    agent.disable_naming_reminders();
    agent.start_with_task("Test task".to_string()).await?;

    // read_files is tagged read_only; the mediator must not be consulted.
    assert_eq!(mediator.call_count(), 0);

    Ok(())
}

#[tokio::test]
async fn test_granted_session_asks_only_once_per_tool() -> Result<()> {
    let mock_llm = MockLLMProvider::new(vec![
        Ok(create_test_response_text("Done.")),
        Ok(create_test_response(
            "del-2",
            "delete_files",
            serde_json::json!({
                "project": "test",
                "paths": ["b.txt"]
            }),
            "Deleting another file",
        )),
        Ok(create_test_response(
            "del-1",
            "delete_files",
            serde_json::json!({
                "project": "test",
                "paths": ["a.txt"]
            }),
            "Deleting a file",
        )),
    ]);
    let mediator = Arc::new(ScriptedPermissionMediator::new(
        tools_core::PermissionDecision::GrantedSession,
    ));

    let components = AgentComponents {
        permission_handler: Some(mediator.clone()),
        permissions: tools_core::ToolPermissions::new(tools_core::PermissionTier::AllTools),
        ..AgentComponents::new(
            Box::new(mock_llm),
            Arc::new(MockProjectManager::new()),
            Arc::new(create_command_executor_mock()),
            Arc::new(MockUI::default()),
            Box::new(NoOpStatePersistence),
            crate::tools::test_registry(),
        )
    };

    let mut agent = Agent::new(components, permission_test_session_config());
    agent.disable_naming_reminders();
    agent.start_with_task("Test task".to_string()).await?;

    // The session grant from the first call covers the second call.
    assert_eq!(mediator.call_count(), 1);

    Ok(())
}

/// Runs an agent with `sandbox_policy` and the `Bypass` tier whose one tool
/// call is `execute_command` asking to leave the sandbox. Returns how often
/// the user was asked.
async fn run_escalating_command(sandbox_policy: SandboxPolicy) -> Result<usize> {
    let mock_llm = MockLLMProvider::new(vec![
        Ok(create_test_response_text("Done.")),
        Ok(create_test_response(
            "cmd-1",
            "execute_command",
            serde_json::json!({
                "project": "test",
                "command_line": "cargo test",
                "ask_user_approval": true
            }),
            "Running the tests",
        )),
    ]);
    let mediator = Arc::new(ScriptedPermissionMediator::new(
        tools_core::PermissionDecision::GrantedOnce,
    ));
    let components = AgentComponents {
        permission_handler: Some(mediator.clone()),
        permissions: tools_core::ToolPermissions::new(tools_core::PermissionTier::BypassAll),
        ..AgentComponents::new(
            Box::new(mock_llm),
            Arc::new(MockProjectManager::new()),
            Arc::new(create_command_executor_mock()),
            Arc::new(MockUI::default()),
            Box::new(NoOpStatePersistence),
            crate::tools::test_registry(),
        )
    };
    let session_config = SessionConfig {
        sandbox_policy,
        ..permission_test_session_config()
    };

    let mut agent = Agent::new(components, session_config);
    agent.disable_naming_reminders();
    agent
        .start_with_task("Please run the test suite".to_string())
        .await?;
    Ok(mediator.call_count())
}

#[tokio::test]
async fn test_full_access_never_asks_to_leave_the_sandbox() -> Result<()> {
    assert_eq!(
        run_escalating_command(SandboxPolicy::DangerFullAccess).await?,
        0
    );
    Ok(())
}

#[tokio::test]
async fn test_a_sandbox_asks_to_leave_it_in_every_tier() -> Result<()> {
    assert_eq!(
        run_escalating_command(SandboxPolicy::new_workspace_write()).await?,
        1
    );
    Ok(())
}

/// Runs an agent under auto mode whose one tool call is `execute_command`,
/// asking to leave the sandbox if `escalate`; `verdict` is the reviewer's
/// answer. Returns the reviewer's requests and how often the user was asked.
/// The session is sandboxed, so an escalation has something to leave.
async fn run_auto_mode_command(verdict: &str, escalate: bool) -> Result<(Vec<LLMRequest>, usize)> {
    let mock_llm = MockLLMProvider::new(vec![
        Ok(create_test_response_text("Done.")),
        Ok(create_test_response(
            "cmd-1",
            "execute_command",
            serde_json::json!({
                "project": "test",
                "command_line": "cargo test",
                "ask_user_approval": escalate
            }),
            "Running the tests",
        )),
    ]);
    let reviewer_llm = MockLLMProvider::new(vec![Ok(create_test_response_text(verdict))]);
    let mediator = Arc::new(ScriptedPermissionMediator::new(
        tools_core::PermissionDecision::GrantedOnce,
    ));
    let mut permissions = tools_core::ToolPermissions::new(tools_core::PermissionTier::Auto);
    permissions.reviewer = Some(Arc::new(
        crate::session::auto_mode::LlmToolCallReviewer::new(
            Default::default(),
            "test-model",
            None,
            Some(reviewer_llm.clone().into_factory()),
        ),
    ));

    let components = AgentComponents {
        permission_handler: Some(mediator.clone()),
        permissions,
        ..AgentComponents::new(
            Box::new(mock_llm),
            Arc::new(MockProjectManager::new()),
            Arc::new(create_command_executor_mock()),
            Arc::new(MockUI::default()),
            Box::new(NoOpStatePersistence),
            crate::tools::test_registry(),
        )
    };

    let session_config = SessionConfig {
        sandbox_policy: SandboxPolicy::new_workspace_write(),
        ..permission_test_session_config()
    };
    let mut agent = Agent::new(components, session_config);
    agent.disable_naming_reminders();
    agent
        .start_with_task("Please run the test suite".to_string())
        .await?;
    Ok((reviewer_llm.get_requests(), mediator.call_count()))
}

#[tokio::test]
async fn test_auto_mode_runs_calls_the_reviewer_allows() -> Result<()> {
    let (reviews, asked) = run_auto_mode_command(
        r#"{"decision": "allow", "reason": "Tests were requested."}"#,
        false,
    )
    .await?;
    assert_eq!(asked, 0);
    assert_eq!(reviews.len(), 1);
    let MessageContent::Text(prompt) = &reviews[0].messages[0].content else {
        panic!("review prompt is plain text");
    };
    assert!(prompt.contains("Please run the test suite"));
    assert!(prompt.contains("cargo test"));
    Ok(())
}

#[tokio::test]
async fn test_auto_mode_allow_covers_the_sandbox_escalation() -> Result<()> {
    let (reviews, asked) =
        run_auto_mode_command(r#"{"decision": "allow", "reason": "Requested."}"#, true).await?;
    assert_eq!(reviews.len(), 1);
    assert_eq!(asked, 0);
    Ok(())
}

#[tokio::test]
async fn test_auto_mode_asks_the_user_about_blocked_calls() -> Result<()> {
    let (reviews, asked) = run_auto_mode_command(
        r#"{"decision": "block", "reason": "Not requested."}"#,
        false,
    )
    .await?;
    assert_eq!(reviews.len(), 1);
    assert_eq!(asked, 1);
    Ok(())
}

fn compaction_test_agent(
    responses: Vec<Result<LLMResponse, anyhow::Error>>,
) -> (Agent, MockLLMProvider) {
    let mock_llm = MockLLMProvider::new(responses);
    let mock_llm_ref = mock_llm.clone();
    let components = AgentComponents::new(
        Box::new(mock_llm),
        Arc::new(MockProjectManager::new()),
        Arc::new(create_command_executor_mock()),
        Arc::new(MockUI::default()),
        Box::new(NoOpStatePersistence),
        crate::tools::test_registry(),
    );
    let session_config = SessionConfig {
        init_path: Some(PathBuf::from("./test_path")),
        initial_project: String::new(),
        tool_syntax: ToolSyntax::Native,
        use_diff_blocks: false,
        sandbox_policy: SandboxPolicy::DangerFullAccess,
        ..SessionConfig::default()
    };
    let mut agent = Agent::new(components, session_config);
    agent.disable_naming_reminders();
    agent.set_test_session_metadata(
        "session-1".to_string(),
        SessionModelConfig::new_for_tests("test-model".to_string()),
    );
    agent.set_test_context_limit(100);
    agent.set_test_image_limit(0);
    (agent, mock_llm_ref)
}

fn text_response(text: &str) -> LLMResponse {
    LLMResponse {
        content: vec![ContentBlock::new_text(text)],
        usage: Usage::zero(),
        rate_limit_info: None,
        stop_reason: None,
    }
}

fn idle_response() -> LLMResponse {
    LLMResponse {
        content: vec![ContentBlock::new_text("Done")],
        usage: Usage::zero(),
        rate_limit_info: None,
        stop_reason: None,
    }
}

fn over_threshold_assistant(text: &str) -> Message {
    Message::new_assistant(text)
        .with_request_id(1)
        .with_usage(Usage {
            input_tokens: 85,
            output_tokens: 12,
            cache_creation_input_tokens: 0,
            cache_read_input_tokens: 0,
        })
}

fn message_text(message: &Message) -> String {
    match &message.content {
        MessageContent::Text(text) => text.clone(),
        MessageContent::Structured(blocks) => blocks
            .iter()
            .filter_map(|block| match block {
                ContentBlock::Text { text, .. } => Some(text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n"),
    }
}

#[tokio::test]
async fn test_pending_user_message_lands_after_the_compaction_handoff() -> Result<()> {
    let (mut agent, mock_llm) =
        compaction_test_agent(vec![Ok(idle_response()), Ok(text_response("handoff text"))]);
    agent.append_message(Message::new_user("Original request"))?;
    agent.append_message(over_threshold_assistant("Working on it"))?;
    let pending = Arc::new(std::sync::Mutex::new(Some(vec![ContentBlock::new_text(
        "Follow-up question",
    )])));
    agent.set_pending_message_ref(pending);

    agent.run_single_iteration().await?;

    let history = agent.message_history_for_tests();
    let summary_at = history
        .iter()
        .position(|message| message.is_compaction_summary)
        .expect("compaction summary in history");
    assert_eq!(
        message_text(&history[summary_at + 1]),
        "Follow-up question",
        "the pending message follows the summary instead of being folded into it"
    );

    let requests = mock_llm.get_requests();
    assert_eq!(requests.len(), 2);
    assert!(
        !requests[0]
            .messages
            .iter()
            .any(|message| message_text(message).contains("Follow-up question")),
        "the compaction request covers only the history before the pending message"
    );
    // One opening user message: the handoff with the follow-up after it.
    let follow_up = &requests[1].messages;
    assert_eq!(follow_up.len(), 1);
    let opening = message_text(&follow_up[0]);
    assert!(opening.starts_with("<handoff>"), "{opening}");
    assert!(opening.contains("Follow-up question"), "{opening}");
    Ok(())
}

fn image_block() -> ContentBlock {
    ContentBlock::Image {
        media_type: "image/png".to_string(),
        data: "AAAA".to_string(),
        start_time: None,
        end_time: None,
    }
}

fn user_message_with_images(text: &str, images: usize) -> Message {
    Message::new_user_content(
        std::iter::once(ContentBlock::new_text(text))
            .chain((0..images).map(|_| image_block()))
            .collect(),
    )
}

fn request_images(request: &LLMRequest) -> usize {
    request
        .messages
        .iter()
        .map(|message| match &message.content {
            MessageContent::Structured(blocks) => blocks
                .iter()
                .filter(|block| matches!(block, ContentBlock::Image { .. }))
                .count(),
            MessageContent::Text(_) => 0,
        })
        .sum()
}

#[tokio::test]
async fn test_image_limit_rejection_compacts_within_the_named_limit() -> Result<()> {
    let (mut agent, mock_llm) = compaction_test_agent(vec![
        Ok(idle_response()),
        Ok(text_response("handoff text")),
        Err(anyhow::anyhow!(
            "Invalid request: Exceeded maximum number of images (2) allowed in the request."
        )),
    ]);
    agent.append_message(user_message_with_images("Compare these", 3))?;

    agent.run_single_iteration().await?;

    let requests = mock_llm.get_requests();
    assert_eq!(requests.len(), 3, "rejected request, handoff, retry");
    assert_eq!(request_images(&requests[0]), 3);
    assert_eq!(
        request_images(&requests[1]),
        2,
        "the handoff request stays within the limit the error named"
    );
    assert_eq!(request_images(&requests[2]), 0);
    assert!(message_text(&requests[2].messages[0]).starts_with("<handoff>"));
    assert!(
        agent
            .message_history_for_tests()
            .iter()
            .any(|message| message.is_compaction_summary)
    );
    Ok(())
}

/// An agent whose project "shots" holds two PNG files, for runs that view
/// images with `view_images`.
fn image_viewing_agent(
    responses: Vec<Result<LLMResponse, anyhow::Error>>,
) -> Result<(Agent, MockLLMProvider, Arc<MockUI>, tempfile::TempDir)> {
    let dir = tempdir()?;
    for name in ["first.png", "second.png"] {
        image::RgbImage::new(2, 2).save(dir.path().join(name))?;
    }
    let mock_llm = MockLLMProvider::new(responses);
    let mock_llm_ref = mock_llm.clone();
    let project_manager = MockProjectManager::default().with_project_path(
        "shots",
        dir.path().to_path_buf(),
        Box::new(Explorer::new(dir.path().to_path_buf())),
    );
    let ui = Arc::new(MockUI::default());
    let components = AgentComponents::new(
        Box::new(mock_llm),
        Arc::new(project_manager),
        Arc::new(create_command_executor_mock()),
        ui.clone(),
        Box::new(NoOpStatePersistence),
        crate::tools::test_registry(),
    );
    let session_config = SessionConfig {
        init_path: Some(dir.path().to_path_buf()),
        initial_project: String::new(),
        tool_syntax: ToolSyntax::Native,
        use_diff_blocks: false,
        sandbox_policy: SandboxPolicy::DangerFullAccess,
        ..SessionConfig::default()
    };
    let mut agent = Agent::new(components, session_config);
    agent.disable_naming_reminders();
    agent.set_test_session_metadata(
        "session-1".to_string(),
        SessionModelConfig::new_for_tests("test-model".to_string()),
    );
    Ok((agent, mock_llm_ref, ui, dir))
}

fn view_image_response(id: &str, path: &str) -> LLMResponse {
    create_test_response(
        id,
        "view_images",
        serde_json::json!({ "project": "shots", "paths": [path] }),
        "Looking at it",
    )
}

/// Images anywhere in a request: attachments and tool results.
fn images_in(messages: &[Message]) -> usize {
    messages
        .iter()
        .map(|message| match &message.content {
            MessageContent::Structured(blocks) => blocks
                .iter()
                .map(|block| match block {
                    ContentBlock::Image { .. } => 1,
                    ContentBlock::ToolResult { content, .. } => content.images().len(),
                    _ => 0,
                })
                .sum(),
            MessageContent::Text(_) => 0,
        })
        .sum()
}

/// How often the note for an image left out for a text-only model appears.
fn no_image_notes(messages: &[Message]) -> usize {
    format!("{messages:?}")
        .matches("[Image omitted: this model does not take images]")
        .count()
}

fn no_image_input() -> anyhow::Error {
    anyhow::anyhow!(
        "Invalid request: Invalid content type. image_url is only supported by certain models."
    )
}

/// A model without image input rejects a request that carries an image.
/// The same request goes again with a note in place of the image, without
/// compaction; later images of the run are left out without another
/// rejection. The history keeps the images.
#[tokio::test]
async fn test_a_model_without_image_input_gets_the_request_without_images() -> Result<()> {
    let (mut agent, mock_llm, _ui, _dir) = image_viewing_agent(vec![
        Ok(idle_response()),
        Ok(view_image_response("view-2", "second.png")),
        Err(no_image_input()),
        Ok(view_image_response("view-1", "first.png")),
    ])?;
    agent.append_message(Message::new_user("What do the screenshots show?"))?;

    agent.run_single_iteration().await?;

    let requests = mock_llm.get_requests();
    assert_eq!(requests.len(), 4, "view, rejected, again without, view");
    assert_eq!(images_in(&requests[1].messages), 1);
    assert_eq!(no_image_notes(&requests[1].messages), 0);
    // The same request again, the image replaced by the note.
    assert_eq!(images_in(&requests[2].messages), 0);
    assert_eq!(no_image_notes(&requests[2].messages), 1);
    assert_eq!(requests[2].messages.len(), requests[1].messages.len());
    // The second image is left out right away.
    assert_eq!(images_in(&requests[3].messages), 0);
    assert_eq!(no_image_notes(&requests[3].messages), 2);

    let history = agent.message_history_for_tests();
    assert!(!history.iter().any(|message| message.is_compaction_summary));
    assert_eq!(
        images_in(&agent.render_tool_results_in_messages()),
        0,
        "left out until the run ends"
    );
    Ok(())
}

/// A new run tries images once more (another model may run it); the
/// stored tool results still hold them.
#[tokio::test]
async fn test_a_new_run_sends_images_again() -> Result<()> {
    let (mut agent, mock_llm, _ui, _dir) = image_viewing_agent(vec![
        Ok(idle_response()),
        Ok(idle_response()),
        Err(no_image_input()),
        Ok(view_image_response("view-1", "first.png")),
    ])?;
    agent.append_message(Message::new_user("What does the screenshot show?"))?;
    agent.run_single_iteration().await?;

    agent.append_message(Message::new_user("And now?"))?;
    agent.run_single_iteration().await?;

    let requests = mock_llm.get_requests();
    assert_eq!(requests.len(), 4);
    assert_eq!(images_in(&requests[2].messages), 0);
    assert_eq!(
        images_in(&requests[3].messages),
        1,
        "the next run tries again"
    );
    Ok(())
}

/// Rejected again although the request carried no image, the turn fails
/// with the provider's error.
#[tokio::test]
async fn test_a_rejection_without_images_fails_the_turn() -> Result<()> {
    let (mut agent, mock_llm, _ui, _dir) =
        image_viewing_agent(vec![Err(no_image_input()), Err(no_image_input())])?;
    agent.append_message(user_message_with_images("What is on this?", 1))?;

    let error = agent.run_single_iteration().await.unwrap_err();

    assert!(error.to_string().contains("image_url is only supported"));
    let requests = mock_llm.get_requests();
    assert_eq!(requests.len(), 2, "sent again once");
    assert_eq!(images_in(&requests[1].messages), 0);
    Ok(())
}

/// The user learns that the model did not get the images they attached.
#[tokio::test]
async fn test_the_user_learns_that_attached_images_were_left_out() -> Result<()> {
    let (mut agent, _mock_llm, ui, _dir) =
        image_viewing_agent(vec![Ok(idle_response()), Err(no_image_input())])?;
    agent.append_message(user_message_with_images("What is on this?", 1))?;

    agent.run_single_iteration().await?;

    assert!(ui.events().iter().any(|event| matches!(
        event,
        UiEvent::ShowTransientStatus { message } if message.contains("does not take images")
    )));
    Ok(())
}

/// A compaction in a run that left images out carries none either.
#[tokio::test]
async fn test_a_compaction_after_leaving_images_out_carries_none() -> Result<()> {
    let mut near_the_limit = create_test_response(
        "list-1",
        "list_projects",
        serde_json::json!({}),
        "Checking projects",
    );
    near_the_limit.usage.input_tokens = 95;
    let (mut agent, mock_llm) = compaction_test_agent(vec![
        Ok(idle_response()),
        Ok(text_response("handoff text")),
        Ok(near_the_limit),
        Err(no_image_input()),
    ]);
    agent.set_test_image_limit(10);
    agent.append_message(user_message_with_images("What is on this?", 1))?;

    agent.run_single_iteration().await?;

    let requests = mock_llm.get_requests();
    assert_eq!(requests.len(), 4, "rejected, again without, handoff, retry");
    assert!(message_text(&requests[3].messages[0]).starts_with("<handoff>"));
    assert_eq!(images_in(&requests[2].messages), 0);
    assert_eq!(no_image_notes(&requests[2].messages), 1);
    Ok(())
}

#[tokio::test]
async fn test_compacts_before_a_queued_image_reaches_the_image_limit() -> Result<()> {
    let (mut agent, mock_llm) =
        compaction_test_agent(vec![Ok(idle_response()), Ok(text_response("handoff text"))]);
    agent.set_test_image_limit(10);
    agent.append_message(user_message_with_images("Screenshots so far", 8))?;
    agent.append_message(Message::new_assistant("Looked at them").with_request_id(1))?;
    agent.set_pending_message_ref(Arc::new(std::sync::Mutex::new(Some(vec![
        ContentBlock::new_text("One more"),
        image_block(),
    ]))));

    agent.run_single_iteration().await?;

    let requests = mock_llm.get_requests();
    assert_eq!(requests.len(), 2, "no request was rejected");
    assert_eq!(
        request_images(&requests[0]),
        8,
        "the handoff covers the history before the queued message"
    );
    assert_eq!(
        request_images(&requests[1]),
        1,
        "the queued image follows the handoff"
    );
    Ok(())
}

#[tokio::test]
async fn test_queued_notifications_arrive_apart_from_the_pending_user_message() -> Result<()> {
    let (mut agent, mock_llm) = compaction_test_agent(vec![Ok(text_response("Noted"))]);
    agent.append_message(Message::new_user("Original request"))?;
    agent.set_pending_message_ref(Arc::new(std::sync::Mutex::new(Some(vec![
        ContentBlock::new_text("Follow-up question"),
    ]))));
    agent.set_pending_notifications_ref(Arc::new(std::sync::Mutex::new(Some(vec![
        ContentBlock::new_text("[sub-agent #2] finished:\n\nDone."),
    ]))));

    agent.run_single_iteration().await?;

    let requests = mock_llm.get_requests();
    let texts: Vec<String> = requests[0].messages.iter().map(message_text).collect();
    assert_eq!(
        texts,
        [
            "Original request",
            "[sub-agent #2] finished:\n\nDone.",
            "Follow-up question"
        ],
        "the notification is its own message, ahead of what the user typed"
    );
    Ok(())
}

#[tokio::test]
async fn test_compaction_retries_once_when_the_model_answers_with_tool_calls() -> Result<()> {
    let tool_only = LLMResponse {
        content: vec![ContentBlock::new_tool_use(
            "t1",
            "read_files",
            serde_json::json!({"paths": ["x"]}),
        )],
        usage: Usage::zero(),
        rate_limit_info: None,
        stop_reason: None,
    };
    let (mut agent, mock_llm) = compaction_test_agent(vec![
        Ok(idle_response()),
        Ok(text_response("handoff text")),
        Ok(tool_only),
    ]);
    agent.append_message(Message::new_user("Original request"))?;
    agent.append_message(over_threshold_assistant("Working on it"))?;

    agent.run_single_iteration().await?;

    let requests = mock_llm.get_requests();
    assert_eq!(requests.len(), 3, "compaction, retry, follow-up");
    let retry_prompt = message_text(requests[1].messages.last().unwrap());
    assert!(
        retry_prompt.contains("system-compaction")
            && retry_prompt.contains("Reminder: Do not call any tools"),
        "{retry_prompt}"
    );
    let summary = agent
        .message_history_for_tests()
        .into_iter()
        .find(|message| message.is_compaction_summary)
        .expect("compaction summary in history");
    assert_eq!(message_text(&summary), "handoff text");
    Ok(())
}

#[tokio::test]
async fn test_compaction_fails_when_the_model_never_answers_with_text() -> Result<()> {
    let tool_only = || LLMResponse {
        content: vec![ContentBlock::new_tool_use(
            "t1",
            "read_files",
            serde_json::json!({"paths": ["x"]}),
        )],
        usage: Usage::zero(),
        rate_limit_info: None,
        stop_reason: None,
    };
    let (mut agent, _) = compaction_test_agent(vec![Ok(tool_only()), Ok(tool_only())]);
    agent.append_message(Message::new_user("Original request"))?;
    agent.append_message(over_threshold_assistant("Working on it"))?;

    let error = agent
        .run_single_iteration()
        .await
        .expect_err("a compaction without a handoff text fails the turn");
    assert!(error.to_string().contains("handoff"), "{error}");
    assert!(
        !agent
            .message_history_for_tests()
            .iter()
            .any(|message| message.is_compaction_summary),
        "no empty summary is stored"
    );
    Ok(())
}

#[tokio::test]
async fn a_disabled_builtin_tool_group_is_not_offered() -> Result<()> {
    let mock_llm = MockLLMProvider::new(vec![Ok(create_test_response_text("Done."))]);
    let mock_llm_ref = mock_llm.clone();

    let components = AgentComponents::new(
        Box::new(mock_llm),
        Arc::new(MockProjectManager::new()),
        Arc::new(create_command_executor_mock()),
        Arc::new(MockUI::default()),
        Box::new(NoOpStatePersistence),
        crate::tools::test_registry(),
    );

    let session_config = SessionConfig {
        init_path: Some(PathBuf::from("./test_path")),
        tool_syntax: ToolSyntax::Native,
        disabled_builtin_tools: vec!["browser".to_string()],
        ..SessionConfig::default()
    };

    let mut agent = Agent::new(components, session_config);
    agent.disable_naming_reminders();
    agent.start_with_task("Test task".to_string()).await?;

    let requests = mock_llm_ref.get_requests();
    let offered: Vec<String> = requests[0]
        .tools
        .as_ref()
        .expect("native tools are offered")
        .iter()
        .map(|tool| tool.name.clone())
        .collect();
    assert!(offered.iter().any(|name| name == "read_files"));
    assert!(
        !offered.iter().any(|name| name.starts_with("browser_")),
        "browser tools must not be offered: {offered:?}"
    );
    Ok(())
}

/// The tool names offered in the first request of a run with `components`.
async fn offered_tools(mut components: AgentComponents, llm: MockLLMProvider) -> Vec<String> {
    components.llm_provider = Box::new(llm.clone());
    let mut agent = Agent::new(components, SessionConfig::default());
    agent.disable_naming_reminders();
    agent
        .start_with_task("Test task".to_string())
        .await
        .unwrap();
    llm.get_requests()[0]
        .tools
        .as_ref()
        .expect("native tools are offered")
        .iter()
        .map(|tool| tool.name.clone())
        .collect()
}

#[tokio::test]
async fn tools_whose_service_is_missing_are_not_offered() -> Result<()> {
    let components = || {
        AgentComponents::new(
            Box::new(MockLLMProvider::new(Vec::new())),
            Arc::new(MockProjectManager::new()),
            Arc::new(create_command_executor_mock()),
            Arc::new(MockUI::default()),
            Box::new(NoOpStatePersistence),
            crate::tools::test_registry(),
        )
    };
    let reply = || MockLLMProvider::new(vec![Ok(create_test_response_text("Done."))]);
    let session_tools = [
        "schedule_wakeup",
        "cancel_wakeup",
        "monitor",
        "stop_monitor",
    ];

    let offered = offered_tools(components(), reply()).await;
    assert!(offered.iter().any(|name| name == "read_files"));
    for name in session_tools {
        assert!(
            !offered.iter().any(|offered| offered == name),
            "{name} has no service and must not be offered: {offered:?}"
        );
    }

    struct NullSink;
    #[async_trait::async_trait]
    impl crate::session::wakeup::WakeupSink for NullSink {
        async fn fire(&self, _session_id: &str, _wakeup_id: u64, _message: &str) {}
    }
    let mut with_services = components();
    with_services.wakeups = Some(crate::session::wakeup::SessionWakeups {
        handle: crate::session::wakeup::spawn_wakeup_scheduler(NullSink, None),
        session_id: "test-session".to_string(),
        used_ids: 0,
    });
    with_services.monitors = Some(crate::session::monitor::SessionMonitors {
        handle: crate::session::monitor::MonitorHandle::new(
            crate::mocks::RecordingMonitorSink::default(),
            None,
        ),
        session_id: "test-session".to_string(),
        used_ids: 0,
    });
    let offered = offered_tools(with_services, reply()).await;
    for name in session_tools {
        assert!(
            offered.iter().any(|offered| offered == name),
            "{name} has its service and is offered: {offered:?}"
        );
    }
    Ok(())
}

#[tokio::test]
async fn name_session_is_withdrawn_once_the_user_named_the_session() -> Result<()> {
    let mock_llm = MockLLMProvider::new(vec![
        Ok(create_test_response_text("Done.")),
        Ok(create_test_response(
            "name-id",
            "name_session",
            serde_json::json!({ "title": "Named by the agent" }),
            "Naming the session",
        )),
    ]);
    let mock_llm_ref = mock_llm.clone();
    let components = AgentComponents::new(
        Box::new(mock_llm),
        Arc::new(MockProjectManager::new()),
        Arc::new(create_command_executor_mock()),
        Arc::new(MockUI::default()),
        Box::new(NoOpStatePersistence),
        crate::tools::test_registry(),
    );
    // The user named the session; the run's own copy of the name may lag.
    let mut agent = Agent::new(components, SessionConfig::default());
    agent
        .app_state()
        .name_set_by_user
        .store(true, std::sync::atomic::Ordering::Release);

    agent.start_with_task("Test task".to_string()).await?;

    let requests = mock_llm_ref.get_requests();
    assert_eq!(requests.len(), 2);
    // A conversation without an earlier request has no cache to keep warm.
    let offered: Vec<_> = requests[0]
        .tools
        .iter()
        .flatten()
        .map(|tool| tool.name.as_str())
        .collect();
    assert!(!offered.contains(&"name_session"), "{offered:?}");
    // No reminder to call a tool the agent must not use.
    assert!(!format!("{:?}", requests[0].messages).contains("system-reminder"));

    // A call anyway is refused and changes nothing.
    let MessageContent::Structured(blocks) = &requests[1].messages[2].content else {
        panic!("expected the tool result");
    };
    let ContentBlock::ToolResult {
        content, is_error, ..
    } = &blocks[0]
    else {
        panic!("expected the tool result");
    };
    assert_eq!(*is_error, Some(true));
    assert!(content.contains("has been disabled"), "{content:?}");
    assert_eq!(agent.app_state().session_name, "");
    Ok(())
}

/// A response cut off at the output limit, in a text tool dialect.
fn cut_off_text(text: &str) -> LLMResponse {
    LLMResponse {
        stop_reason: Some(StopReason::OutputLimit),
        ..create_test_response_text(text)
    }
}

/// Run one turn in `syntax` whose first answer is `first`, and return the
/// requests and the commands that ran.
async fn run_text_dialect_turn(
    syntax: ToolSyntax,
    first: LLMResponse,
) -> Result<(Vec<LLMRequest>, Vec<crate::mocks::CapturedCommand>)> {
    let mock_llm = MockLLMProvider::new(vec![Ok(create_test_response_text("Ok.")), Ok(first)]);
    let mock_llm_ref = mock_llm.clone();
    let executor = create_command_executor_mock();
    let components = AgentComponents::new(
        Box::new(mock_llm),
        Arc::new(MockProjectManager::new()),
        Arc::new(executor.clone()),
        Arc::new(MockUI::default()),
        Box::new(NoOpStatePersistence),
        crate::tools::test_registry(),
    );
    let session_config = SessionConfig {
        init_path: Some(PathBuf::from("./test_path")),
        initial_project: String::new(),
        tool_syntax: syntax,
        use_diff_blocks: false,
        sandbox_policy: SandboxPolicy::DangerFullAccess,
        ..SessionConfig::default()
    };
    let mut agent = Agent::new(components, session_config);
    agent.disable_naming_reminders();
    agent.append_message(Message::new_user("Clean up"))?;
    agent.run_single_iteration().await?;
    Ok((
        mock_llm_ref.get_requests(),
        executor.get_captured_commands(),
    ))
}

fn last_message_text(request: &LLMRequest) -> String {
    match &request.messages.last().unwrap().content {
        MessageContent::Text(text) => text.clone(),
        MessageContent::Structured(blocks) => blocks
            .iter()
            .filter_map(|block| match block {
                ContentBlock::Text { text, .. } => Some(text.clone()),
                ContentBlock::ToolResult { content, .. } => Some(content.text_content().into()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n"),
    }
}

/// The caret parser takes a block without its closing fence as complete;
/// at the output limit such a block is cut off and must not run.
#[tokio::test]
async fn test_caret_tool_block_cut_off_at_the_limit_is_not_run() -> Result<()> {
    let (requests, commands) = run_text_dialect_turn(
        ToolSyntax::Caret,
        cut_off_text("Removing the build output:\n^^^execute_command\nproject: test\ncommand_line: rm -rf bu"),
    )
    .await?;

    assert!(commands.is_empty(), "{commands:?}");
    assert_eq!(requests.len(), 2);
    let result = last_message_text(&requests[1]);
    assert!(
        result.contains("output limit") && result.contains("not run"),
        "{result}"
    );
    Ok(())
}

/// A caret value never closed is not run: the model is told which line is
/// missing.
#[tokio::test]
async fn test_caret_unclosed_multiline_parameter_is_not_run() -> Result<()> {
    let (requests, commands) = run_text_dialect_turn(
        ToolSyntax::Caret,
        create_test_response_text(
            "^^^execute_command\nproject: test\ncommand_line ---\nrm -rf build\n^^^\nDone.",
        ),
    )
    .await?;

    assert!(commands.is_empty(), "{commands:?}");
    assert_eq!(requests.len(), 2);
    let result = last_message_text(&requests[1]);
    assert!(result.contains("'--- command_line'"), "{result}");
    assert!(!result.contains("output limit"), "{result}");
    Ok(())
}

/// Cut off at the output limit inside a caret value, the call is recorded
/// as cut off, with the wording about the limit.
#[tokio::test]
async fn test_caret_value_cut_off_at_the_limit_is_not_run() -> Result<()> {
    let (requests, commands) = run_text_dialect_turn(
        ToolSyntax::Caret,
        cut_off_text("^^^execute_command\nproject: test\ncommand_line ---\nrm -rf bu"),
    )
    .await?;

    assert!(commands.is_empty(), "{commands:?}");
    let result = last_message_text(&requests[1]);
    assert!(
        result.contains("while you were writing this tool call") && result.contains("not run"),
        "{result}"
    );
    Ok(())
}

/// The XML parser rejects an unclosed block; at the output limit the error
/// tells the model why the block was not closed.
#[tokio::test]
async fn test_xml_tool_block_cut_off_at_the_limit_names_the_limit() -> Result<()> {
    let (requests, commands) = run_text_dialect_turn(
        ToolSyntax::Xml,
        cut_off_text("Removing the build output:\n<tool:execute_command>\n<param:project>test</param:project>\n<param:command_line>rm -rf bu"),
    )
    .await?;

    assert!(commands.is_empty(), "{commands:?}");
    assert_eq!(requests.len(), 2);
    let result = last_message_text(&requests[1]);
    assert!(result.contains("unclosed"), "{result}");
    assert!(result.contains("output limit"), "{result}");
    Ok(())
}

/// An answer that spent the whole output limit on reasoning is not sent
/// again the way an empty answer is: it would end the same way.
#[tokio::test]
async fn test_no_answer_within_the_output_limit_fails_without_a_retry() -> Result<()> {
    let at_limit = LLMResponse {
        content: vec![ContentBlock::new_thinking("Considering the options", "sig")],
        stop_reason: Some(StopReason::OutputLimit),
        ..Default::default()
    };
    let mock_llm = MockLLMProvider::new(vec![Ok(create_test_response_text("Ok.")), Ok(at_limit)]);
    let mock_llm_ref = mock_llm.clone();
    let components = AgentComponents::new(
        Box::new(mock_llm),
        Arc::new(MockProjectManager::new()),
        Arc::new(create_command_executor_mock()),
        Arc::new(MockUI::default()),
        Box::new(NoOpStatePersistence),
        crate::tools::test_registry(),
    );
    let mut agent = Agent::new(components, SessionConfig::default());
    agent.disable_naming_reminders();
    agent.append_message(Message::new_user("Plan it"))?;

    let error = agent.run_single_iteration().await.unwrap_err();

    assert!(
        error.is::<agent_core::types::NoAnswerWithinLimit>(),
        "{error:#}"
    );
    assert_eq!(mock_llm_ref.get_requests().len(), 1);
    Ok(())
}

/// The system prompt lists the projects by name, so it is the same in
/// every run.
#[tokio::test]
async fn the_system_prompt_lists_projects_by_name() -> Result<()> {
    let mut project_manager = MockProjectManager::new();
    for name in ["h", "a", "g", "b", "f", "c", "e", "d"] {
        project_manager = project_manager.with_project_path(
            name,
            PathBuf::from(format!("./{name}")),
            Box::new(crate::mocks::create_explorer_mock()),
        );
    }
    let mock_llm = MockLLMProvider::new(vec![Ok(create_test_response_text("Done."))]);
    let mock_llm_ref = mock_llm.clone();
    let components = AgentComponents::new(
        Box::new(mock_llm),
        Arc::new(project_manager),
        Arc::new(MockCommandExecutor::new(vec![])),
        Arc::new(MockUI::default()),
        Box::new(NoOpStatePersistence),
        crate::tools::test_registry(),
    );
    let session_config = SessionConfig {
        init_path: Some(PathBuf::from("./test_path")),
        tool_syntax: ToolSyntax::Native,
        sandbox_policy: SandboxPolicy::DangerFullAccess,
        ..SessionConfig::default()
    };
    let mut agent = Agent::new(components, session_config);
    agent.disable_naming_reminders();
    agent.start_with_task("Hi".to_string()).await?;

    let prompt = &mock_llm_ref.get_requests()[0].system_prompt;
    let listed: Vec<&str> = prompt
        .split("## Available Projects:\n")
        .nth(1)
        .unwrap()
        .lines()
        .map_while(|line| line.strip_prefix("- "))
        .collect();
    assert_eq!(
        listed,
        [
            "a",
            "b",
            "c",
            "d",
            "e",
            "f",
            "g",
            "h",
            "temp_project",
            "test"
        ]
    );
    Ok(())
}
