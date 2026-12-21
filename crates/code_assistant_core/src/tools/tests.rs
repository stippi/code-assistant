use crate::mocks::ToolTestFixture;
use crate::tools::ToolServicesAccess;
use crate::tools::core::{ResourcesTracker, ToolRegistry};
use crate::tools::impls::{ListFilesTool, ListProjectsTool, ReadFilesTool, WriteFileTool};

use anyhow::Result;
use serde_json::json;
use std::path::PathBuf;

use crate::tools::impls::{ExecuteCommandTool, ReplaceInFileTool};
use command_executor::CommandOutput;

#[tokio::test]
async fn test_read_files_tool() -> Result<()> {
    // Create a tool registry
    let mut registry = ToolRegistry::new();

    // Register just the read files tool
    registry.register(Box::new(ReadFilesTool));

    // Create test fixture with sample files
    let mut fixture = ToolTestFixture::with_files(vec![(
        "test.txt".to_string(),
        "line 1\nline 2\nline 3\n".to_string(),
    )]);
    let mut context = fixture.context();

    // Test read_files tool - full file
    {
        // Get the tool from the registry
        let read_files_tool = registry
            .get("read_files")
            .expect("read_files tool should be registered");

        // Parameters for read_files
        let mut params = json!({
            "project": "test-project",
            "paths": ["test.txt"]
        });

        // Execute the tool
        let result = read_files_tool.invoke(&mut context, &mut params).await?;

        // Format the output
        let mut tracker = ResourcesTracker::new();
        let output = result.as_render().render(&mut tracker);

        // Check the output
        assert!(output.contains("Successfully loaded"));
        assert!(output.contains(">>>>> FILE: test.txt"));
        assert!(output.contains("line 1"));
        assert!(output.contains("line 2"));
        assert!(output.contains("line 3"));
    }

    // Test read_files tool - with line range
    {
        // Get the tool from the registry
        let read_files_tool = registry
            .get("read_files")
            .expect("read_files tool should be registered");

        // Parameters for read_files with line range
        let mut params = json!({
            "project": "test-project",
            "paths": ["test.txt:2-3"]
        });

        // Execute the tool
        let result = read_files_tool.invoke(&mut context, &mut params).await?;

        // Format the output
        let mut tracker = ResourcesTracker::new();
        let output = result.as_render().render(&mut tracker);

        // Check the output
        assert!(output.contains("Successfully loaded"));
        // The important parts are the filename and the content
        assert!(output.contains("test.txt"));
        assert!(!output.contains("line 1"));
        assert!(output.contains("line 2"));
        assert!(output.contains("line 3"));
    }

    Ok(())
}

#[tokio::test]
async fn test_read_files_tool_coerces_scalar_path_to_array() -> Result<()> {
    // A model that passes `paths` as a bare string (instead of a one-element
    // array) must still succeed: the schema-directed coercion in DynTool::invoke
    // wraps it, and the re-serialized params reflect the corrected array form so
    // the conversation history records the canonical shape.
    let mut registry = ToolRegistry::new();
    registry.register(Box::new(ReadFilesTool));

    let mut fixture = ToolTestFixture::with_files(vec![(
        "test.txt".to_string(),
        "line 1\nline 2\n".to_string(),
    )]);
    let mut context = fixture.context();

    let read_files_tool = registry
        .get("read_files")
        .expect("read_files tool should be registered");

    // `paths` is a bare string, not an array.
    let mut params = json!({
        "project": "test-project",
        "paths": "test.txt"
    });

    let result = read_files_tool.invoke(&mut context, &mut params).await?;

    let mut tracker = ResourcesTracker::new();
    let output = result.as_render().render(&mut tracker);
    assert!(output.contains("Successfully loaded"));
    assert!(output.contains(">>>>> FILE: test.txt"));

    // The params were rewritten to the canonical array form.
    assert_eq!(params["paths"], json!(["test.txt"]));

    Ok(())
}

#[tokio::test]
async fn test_write_file_tool() -> Result<()> {
    // Create a tool registry
    let mut registry = ToolRegistry::new();

    // Register just the write file tool
    registry.register(Box::new(WriteFileTool));

    // Create test fixture with existing file
    let mut fixture = ToolTestFixture::with_files(vec![(
        "existing.txt".to_string(),
        "original content".to_string(),
    )]);
    let mut context = fixture.context();

    // Test write_file tool - create new file
    {
        // Get the tool from the registry
        let write_file_tool = registry
            .get("write_file")
            .expect("write_file tool should be registered");

        // Parameters for write_file
        let mut params = json!({
            "project": "test-project",
            "path": "new_file.txt",
            "content": "This is new content",
            "append": false
        });

        // Execute the tool
        let result = write_file_tool.invoke(&mut context, &mut params).await?;

        // Format the output
        let mut tracker = ResourcesTracker::new();
        let output = result.as_render().render(&mut tracker);

        // Check the output
        assert!(output.contains("Successfully wrote"));
        assert!(output.contains("new_file.txt"));
    }

    // Test write_file tool - overwrite existing file
    {
        // Get the tool from the registry
        let write_file_tool = registry
            .get("write_file")
            .expect("write_file tool should be registered");

        // Parameters for write_file
        let mut params = json!({
            "project": "test-project",
            "path": "existing.txt",
            "content": "This is replacement content",
            "append": false
        });

        // Execute the tool
        let result = write_file_tool.invoke(&mut context, &mut params).await?;

        // Format the output
        let mut tracker = ResourcesTracker::new();
        let output = result.as_render().render(&mut tracker);

        // Check the output
        assert!(output.contains("Successfully wrote"));
        assert!(output.contains("existing.txt"));
    }

    // Test write_file tool - append to file
    {
        // Get the tool from the registry
        let write_file_tool = registry
            .get("write_file")
            .expect("write_file tool should be registered");

        // Parameters for write_file
        let mut params = json!({
            "project": "test-project",
            "path": "existing.txt",
            "content": "\nAppended content",
            "append": true
        });

        // Execute the tool
        let result = write_file_tool.invoke(&mut context, &mut params).await?;

        // Format the output
        let mut tracker = ResourcesTracker::new();
        let output = result.as_render().render(&mut tracker);

        // Check the output
        assert!(output.contains("Success"));
        assert!(output.contains("existing.txt"));

        // Get the updated content from the explorer to verify it was appended
        let explorer = context
            .project_manager()
            .get_explorer_for_project("test-project")?;
        let updated_content = explorer
            .read_file(&PathBuf::from("./root/existing.txt"))
            .await?;
        assert!(updated_content.contains("This is replacement content\nAppended content"));
    }

    Ok(())
}

#[tokio::test]
async fn test_replace_in_file_tool() -> Result<()> {
    // Create a tool registry
    let mut registry = ToolRegistry::new();

    // Register just the replace in file tool
    registry.register(Box::new(ReplaceInFileTool));

    // Set up sample test files
    let source_file_content = concat!(
        "function test() {\n",
        "  console.log(\"old message\");\n",
        "  const x=42;\n",
        "  return x;\n",
        "}"
    );

    let mut fixture = ToolTestFixture::with_files(vec![(
        "source.txt".to_string(),
        source_file_content.to_string(),
    )]);
    let mut context = fixture.context();

    // Test replace_in_file tool
    {
        // Get the tool from the registry
        let replace_in_file_tool = registry
            .get("replace_in_file")
            .expect("replace_in_file tool should be registered");

        // Create diff content using the search-replace format
        let diff = concat!(
            "<<<<<<< SEARCH\n",
            "function test() {\n",
            "  console.log(\"old message\");\n",
            "=======\n",
            "function test() {\n",
            "  console.log(\"new message\");\n",
            ">>>>>>> REPLACE\n",
            "\n",
            "<<<<<<< SEARCH\n",
            "  const x=42;\n",
            "=======\n",
            "  const x = 42;\n",
            ">>>>>>> REPLACE"
        );

        // Parameters for replace_in_file
        let mut params = json!({
            "project": "test-project",
            "path": "source.txt",
            "diff": diff
        });

        // Execute the tool
        let result = replace_in_file_tool
            .invoke(&mut context, &mut params)
            .await?;

        // Format the output
        let mut tracker = ResourcesTracker::new();
        let output = result.as_render().render(&mut tracker);

        // Check the output
        assert!(output.contains("Successfully replaced"));

        // Verify the content was actually replaced by reading the file
        let explorer = context
            .project_manager()
            .get_explorer_for_project("test-project")?;
        let updated_content = explorer
            .read_file(&PathBuf::from("./root/source.txt"))
            .await?;

        // Verify both replacements were made
        assert!(updated_content.contains("console.log(\"new message\")"));
        assert!(updated_content.contains("const x = 42"));
    }

    // Test error case - text not found
    {
        // Get the tool from the registry
        let replace_in_file_tool = registry
            .get("replace_in_file")
            .expect("replace_in_file tool should be registered");

        // Create diff with content that doesn't match
        let diff = concat!(
            "<<<<<<< SEARCH\n",
            "This text doesn't exist in the file\n",
            "=======\n",
            "Replacement text\n",
            ">>>>>>> REPLACE\n"
        );

        // Parameters for replace_in_file
        let mut params = json!({
            "project": "test-project",
            "path": "source.txt",
            "diff": diff
        });

        // Execute the tool
        let result = replace_in_file_tool
            .invoke(&mut context, &mut params)
            .await?;

        // Format the output
        let mut tracker = ResourcesTracker::new();
        let output = result.as_render().render(&mut tracker);

        // Check the output indicates an error
        assert!(!output.contains("Successfully replaced"));
        assert!(output.contains("SEARCH block"));
    }

    Ok(())
}

#[tokio::test]
async fn test_execute_command_tool() -> Result<()> {
    // Create a tool registry
    let mut registry = ToolRegistry::new();

    // Register just the execute command tool
    registry.register(Box::new(ExecuteCommandTool));

    // Create test fixture with command response
    let mut fixture = ToolTestFixture::with_command_responses(vec![Ok(CommandOutput::success(
        "Command output\nLine 2\nWarning message",
    ))]);
    let mut context = fixture.context();

    // Test execute_command tool - successful command
    {
        // Get the tool from the registry
        let execute_command_tool = registry
            .get("execute_command")
            .expect("execute_command tool should be registered");

        // Parameters for execute_command
        let mut params = json!({
            "project": "test",
            "command_line": "ls -la",
            "working_dir": "src"
        });

        // Execute the tool
        let result = execute_command_tool
            .invoke(&mut context, &mut params)
            .await?;

        // Format the output
        let mut tracker = ResourcesTracker::new();
        let output = result.as_render().render(&mut tracker);

        // Check the output
        assert!(output.contains("Status: Success"));
        assert!(output.contains("Command output"));
        assert!(output.contains("Warning message"));
    }

    // Now test with a failing command
    {
        // Create new fixture with failing command
        let mut fixture = ToolTestFixture::with_command_responses(vec![Ok(CommandOutput::exited(
            Some(1),
            "Some output\nError: command failed",
        ))]);
        let mut context = fixture.context();

        // Get the tool from the registry
        let execute_command_tool = registry
            .get("execute_command")
            .expect("execute_command tool should be registered");

        // Parameters for execute_command
        let mut params = json!({
            "project": "test",
            "command_line": "invalid-command"
        });

        // Execute the tool
        let result = execute_command_tool
            .invoke(&mut context, &mut params)
            .await?;

        // Format the output
        let mut tracker = ResourcesTracker::new();
        let output = result.as_render().render(&mut tracker);

        // Check the output
        assert!(output.contains("Status: Failed"));
        assert!(output.contains("Error: command failed"));
    }

    Ok(())
}

#[tokio::test]
async fn test_tool_dispatch_via_registry() -> Result<()> {
    // Create a tool registry
    let mut registry = ToolRegistry::new();

    // Register tools manually rather than using the global registry
    registry.register(Box::new(ListFilesTool));
    registry.register(Box::new(ListProjectsTool));
    registry.register(Box::new(ReadFilesTool));
    registry.register(Box::new(WriteFileTool));

    // Create test fixture with test file
    let mut fixture = ToolTestFixture::with_files(vec![(
        "test.txt".to_string(),
        "Test file content".to_string(),
    )]);
    let mut context = fixture.context();

    // Test list_projects tool
    {
        // Get the tool from the registry
        let list_projects_tool = registry
            .get("list_projects")
            .expect("list_projects tool should be registered");

        // Parameters for list_projects (empty object)
        let mut params = json!({});

        // Execute the tool
        let result = list_projects_tool.invoke(&mut context, &mut params).await?;

        // Format the output
        let mut tracker = crate::tools::core::ResourcesTracker::new();
        let output = result.as_render().render(&mut tracker);

        // Check the output
        assert!(output.contains("Available projects:"));
        assert!(output.contains("- test-project"));
    }

    // Test read_files tool
    {
        // Get the tool from the registry
        let read_files_tool = registry
            .get("read_files")
            .expect("read_files tool should be registered");

        // Parameters for read_files
        let mut params = json!({
            "project": "test-project",
            "paths": ["test.txt", "test.txt:10-20"]
        });

        // Execute the tool
        let result = read_files_tool.invoke(&mut context, &mut params).await?;

        // Format the output
        let mut tracker = crate::tools::core::ResourcesTracker::new();
        let output = result.as_render().render(&mut tracker);

        // Check the output
        assert!(output.contains("Successfully loaded"));
        assert!(output.contains(">>>>> FILE: test.txt"));
    }

    // Test write_file tool
    {
        // Get the tool from the registry
        let write_file_tool = registry
            .get("write_file")
            .expect("write_file tool should be registered");

        // Parameters for write_file
        let mut params = json!({
            "project": "test-project",
            "path": "new_test.txt",
            "content": "This is a test content",
            "append": false
        });

        // Execute the tool
        let result = write_file_tool.invoke(&mut context, &mut params).await?;

        // Format the output
        let mut tracker = crate::tools::core::ResourcesTracker::new();
        let output = result.as_render().render(&mut tracker);

        // Check the output
        assert!(output.contains("Successfully wrote"));
        assert!(output.contains("new_test.txt"));
    }

    // Test list_files tool
    {
        // Get the tool from the registry
        let list_files_tool = registry
            .get("list_files")
            .expect("list_files tool should be registered");

        // Parameters for list_files
        let mut params = json!({
            "project": "test-project",
            "paths": ["."],
            "max_depth": 2
        });

        // Execute the tool
        let result = list_files_tool.invoke(&mut context, &mut params).await?;

        // Format the output
        let mut tracker = crate::tools::core::ResourcesTracker::new();
        let output = result.as_render().render(&mut tracker);

        // The output should contain information about our test file
        assert!(output.contains("Path: ."));
        assert!(output.contains("test.txt"));
    }

    Ok(())
}

#[test]
fn built_in_tools_are_ordered_by_topic_the_same_every_time() {
    let registry = crate::tools::test_registry();
    let names: Vec<&str> = registry.names().collect();
    let without_browser: Vec<&str> = names
        .iter()
        .copied()
        .filter(|name| !name.starts_with("browser_"))
        .collect();
    assert_eq!(
        without_browser,
        [
            "list_projects",
            "list_files",
            "glob_files",
            "search_files",
            "read_files",
            "view_documents",
            "view_images",
            "edit",
            "replace_in_file",
            "write_file",
            "delete_files",
            "execute_command",
            "write_stdin",
            "monitor",
            "stop_monitor",
            "web_search",
            "web_fetch",
            "update_plan",
            "spawn_agent",
            "list_models",
            "schedule_wakeup",
            "cancel_wakeup",
            "name_session",
            "search_sessions",
            "get_session_content",
            "list_skills",
            "read_skill",
            "search_tools",
            "call_tool",
        ]
    );
    // The browser's tools stay together, after the web's.
    let first = names
        .iter()
        .position(|n| n.starts_with("browser_"))
        .unwrap();
    let last = names
        .iter()
        .rposition(|n| n.starts_with("browser_"))
        .unwrap();
    assert_eq!(names[first - 1], "web_fetch");
    assert!(
        names[first..=last]
            .iter()
            .all(|n| n.starts_with("browser_"))
    );

    let again = crate::tools::test_registry();
    assert_eq!(again.names().collect::<Vec<_>>(), names);
}

#[test]
fn a_prompt_driven_frontend_gets_spawn_agent_without_background() {
    use crate::tools::core::ToolsConfig;
    use crate::tools::{FrontendTools, register_default_tools, register_frontend_tools};

    let build = |frontend: FrontendTools| {
        let mut registry = ToolRegistry::new();
        register_default_tools(&mut registry, &ToolsConfig::default());
        register_frontend_tools(&mut registry, frontend);
        registry
    };
    let background_of = |registry: &ToolRegistry| {
        let spec = registry.get("spawn_agent").unwrap().spec();
        (
            spec.parameters_schema["properties"]
                .get("background")
                .is_some(),
            spec.description.contains("background"),
        )
    };

    let default = build(FrontendTools::default());
    assert_eq!(background_of(&default), (true, true));

    let acp = build(FrontendTools {
        prompt_driven: true,
        ..FrontendTools::default()
    });
    assert_eq!(background_of(&acp), (false, false));
    // Same place in the tool list, same tool group.
    assert_eq!(
        acp.names().collect::<Vec<_>>(),
        default.names().collect::<Vec<_>>()
    );
    assert!(acp.tool_has_capability(
        "spawn_agent",
        &crate::tools::builtin_selection::group_capability("sub_agents")
    ));
}
