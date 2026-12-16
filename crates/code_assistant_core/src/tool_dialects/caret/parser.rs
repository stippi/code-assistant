//! Parsing Caret (triple-caret fenced) tool invocations out of LLM
//! response text.

use crate::tool_dialects::convert_params_to_json;
use crate::tools::ToolRequest;
use crate::tools::core::ToolRegistry;
use crate::tools::tool_use_filter::ToolUseFilter;
use crate::types::ToolError;
use anyhow::Result;
use serde_json::Value;
use std::collections::HashMap;
use std::sync::LazyLock;

/// The tool calls in `text` and the text up to the end of the last one
/// that runs. A multi-line value or an array that is never closed is an
/// error: the input is ambiguous.
pub fn parse_caret_tool_invocations(
    text: &str,
    request_id: u64,
    _start_tool_count: usize,
    filter: Option<&dyn ToolUseFilter>,
    registry: &ToolRegistry,
) -> Result<(Vec<ToolRequest>, String)> {
    parse_invocations(text, request_id, filter, registry, false)
}

/// Like [`parse_caret_tool_invocations`]; with `cut_off` (the answer ended
/// at a token limit) a value left open at the end of the text is where the
/// answer was cut off, and its block is returned like a block without its
/// closing fence.
pub(crate) fn parse_invocations(
    text: &str,
    request_id: u64,
    filter: Option<&dyn ToolUseFilter>,
    registry: &ToolRegistry,
    cut_off: bool,
) -> Result<(Vec<ToolRequest>, String)> {
    let mut tool_requests = Vec::new();
    // The opening fence; whitespace may follow the name, as in the stream
    // processor
    let tool_regex = regex::Regex::new(r"(?m)^\^\^\^([a-zA-Z0-9_]+)[^\S\n]*$").unwrap();

    let mut remaining_text = text;
    let mut truncation_pos = text.len(); // Default to end of text
    let mut current_offset = 0; // Track position in original text

    while let Some(captures) = tool_regex.captures(remaining_text) {
        let tool_match = captures.get(0).expect("the whole match");
        let tool_name = captures.get(1).expect("the name group").as_str();
        // Calculate absolute positions in original text
        let tool_start_abs = current_offset + tool_match.start();

        // Check filter before processing this tool
        let tool_index = tool_requests.len() + 1;
        if let Some(filter) = filter
            && !filter.allow_tool_at_position(tool_name, tool_index)
        {
            // Tool not allowed, keep existing truncation_pos
            break;
        }

        // Check if the tool exists in the registry
        if registry.get(tool_name).is_none() {
            return Err(ToolError::UnknownTool(tool_name.to_string()).into());
        }

        // The block runs to its closing fence, or to the end of the text
        let tool_start = tool_match.end();
        let block = parse_caret_block(&remaining_text[tool_start..], tool_name, cut_off)?;
        let tool_end_pos = block.fence_end.map(|end| tool_start + end);
        let tool_end_abs = tool_end_pos.map_or(text.len(), |end| current_offset + end);

        // Convert parameters to JSON using schema-based approach if tool exists, otherwise use fallback
        let tool_params = if registry.get(tool_name).is_some() {
            // Use schema-based conversion for registered tools
            convert_params_to_json(tool_name, &block.params, registry).map_err(|e| {
                ToolError::ParseError(format!("Error converting caret parameters to JSON: {e}"))
            })?
        } else {
            // Fallback to legacy conversion for unregistered tools (mainly for tests)
            convert_raw_params_to_json_fallback(&block.params)
        };

        // Generate a unique tool ID: tool-<request_id>-<tool_index_in_request>
        let tool_id = format!("tool-{request_id}-{tool_index}");

        // Create a ToolRequest with offset information
        let tool_request = ToolRequest {
            id: tool_id,
            name: tool_name.to_string(),
            input: tool_params,
            start_offset: Some(tool_start_abs),
            end_offset: Some(tool_end_abs),
        };

        tool_requests.push(tool_request);

        // Update remaining text for next iteration
        if let Some(end_pos) = tool_end_pos {
            // Always update truncation position after each successfully processed tool
            // This ensures we can truncate cleanly after the last allowed tool
            let absolute_tool_end = current_offset + end_pos;
            truncation_pos = absolute_tool_end;

            // Check if we should allow content after this tool
            if let Some(filter) = filter
                && !filter.allow_content_after_tool(tool_name, tool_index)
            {
                // No content allowed after this tool, truncate here
                break;
            }

            current_offset += end_pos;
            remaining_text = &remaining_text[end_pos..];
        } else {
            // No tool end found, stop processing
            break;
        }
    }

    // Return the parsed tools and truncated text
    let truncated_text = &text[..truncation_pos];
    Ok((tool_requests, truncated_text.to_string()))
}

/// The parameters of a tool block, and where it ends.
struct CaretBlock {
    params: HashMap<String, Vec<String>>,
    /// The end of the closing fence line (before its newline) in the text
    /// after the opening fence; `None` when the block is not closed
    fence_end: Option<usize>,
}

enum BlockState {
    Parameters,
    /// The lines of the value so far, blank ones at its start included
    Multiline {
        name: String,
        lines: Vec<String>,
    },
    Array {
        name: String,
        elements: Vec<String>,
    },
}

/// Parse the tool block of `tool_name` that `body`, the text after its
/// opening fence, starts with. A line `^^^` closes the block only between
/// parameters: inside a multi-line parameter or an array it is part of the
/// value, as in the stream processor. A value still open at the end of the
/// text is an error, unless `cut_off` says the answer was cut off there.
fn parse_caret_block(body: &str, tool_name: &str, cut_off: bool) -> Result<CaretBlock> {
    static MULTILINE_START: LazyLock<regex::Regex> =
        LazyLock::new(|| regex::Regex::new(r"^([a-zA-Z0-9_]+)\s+---\s*$").unwrap());
    static MULTILINE_END: LazyLock<regex::Regex> =
        LazyLock::new(|| regex::Regex::new(r"^---\s+([a-zA-Z0-9_]+)\s*$").unwrap());

    let mut params: HashMap<String, Vec<String>> = HashMap::new();
    let mut state = BlockState::Parameters;
    let mut offset = 0;

    for raw_line in body.split_inclusive('\n') {
        let line_start = offset;
        offset += raw_line.len();
        // The line without its line ending, like `str::lines`
        let line = match raw_line.strip_suffix('\n') {
            Some(line) => line.strip_suffix('\r').unwrap_or(line),
            None => raw_line,
        };

        state = match state {
            BlockState::Parameters => {
                if line.trim_end() == "^^^" {
                    return Ok(CaretBlock {
                        params,
                        fence_end: Some(line_start + line.len()),
                    });
                }
                let line = line.trim();
                if let Some((key, value)) = parse_simple_caret_parameter(line) {
                    if value == "[" {
                        BlockState::Array {
                            name: key,
                            elements: Vec::new(),
                        }
                    } else {
                        params.entry(key).or_default().push(value);
                        BlockState::Parameters
                    }
                } else if let Some(captures) = MULTILINE_START.captures(line) {
                    BlockState::Multiline {
                        name: captures[1].to_string(),
                        lines: Vec::new(),
                    }
                } else {
                    BlockState::Parameters
                }
            }
            BlockState::Multiline { name, mut lines } => {
                let ends_here = MULTILINE_END
                    .captures(line)
                    .is_some_and(|captures| captures[1] == name);
                if ends_here {
                    params.entry(name).or_default().push(lines.join("\n"));
                    BlockState::Parameters
                } else {
                    lines.push(line.to_string());
                    BlockState::Multiline { name, lines }
                }
            }
            BlockState::Array { name, mut elements } => {
                let element = line.trim();
                if element == "]" {
                    params.insert(name, elements);
                    BlockState::Parameters
                } else {
                    if !element.is_empty() {
                        elements.push(element.to_string());
                    }
                    BlockState::Array { name, elements }
                }
            }
        };
    }

    // A value still open: the model may have forgotten its closing line
    // (then the fence and what follows are not part of it) or meant them
    // as content. Only an answer cut off at a token limit explains it.
    let missing = match state {
        BlockState::Parameters => None,
        BlockState::Multiline { name, lines } => {
            let closing = format!("--- {name}");
            params
                .entry(name.clone())
                .or_default()
                .push(lines.join("\n"));
            Some((name, closing))
        }
        BlockState::Array { name, elements } => {
            params.insert(name.clone(), elements);
            Some((name, "]".to_string()))
        }
    };
    if let Some((name, closing)) = missing
        && !cut_off
    {
        return Err(ToolError::ParseError(format!(
            "Malformed tool invocation: unclosed parameter '{name}' in tool '{tool_name}' - \
             missing closing line '{closing}'"
        ))
        .into());
    }
    Ok(CaretBlock {
        params,
        fence_end: None,
    })
}

/// Convert raw parameters to JSON without schema validation (fallback for unregistered tools)
fn convert_raw_params_to_json_fallback(params: &HashMap<String, Vec<String>>) -> Value {
    let mut result = serde_json::Map::new();
    for (key, values) in params {
        if values.len() == 1 {
            result.insert(key.clone(), Value::String(values[0].clone()));
        } else if !values.is_empty() {
            result.insert(
                key.clone(),
                Value::Array(values.iter().map(|v| Value::String(v.clone())).collect()),
            );
        }
    }
    Value::Object(result)
}

fn parse_simple_caret_parameter(line: &str) -> Option<(String, String)> {
    if let Some((key, value)) = line.split_once(':') {
        let key = key.trim();
        let value = value.trim();

        // Skip lines that look like multiline markers
        if value == "---" || key.is_empty() {
            return None;
        }

        Some((key.to_string(), value.to_string()))
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_parse_caret_tool_invocations_simple() {
        let text = concat!("^^^list_projects\n", "^^^");

        let (result, _) =
            parse_caret_tool_invocations(text, 123, 0, None, &crate::tools::test_registry())
                .unwrap();
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].name, "list_projects");
    }

    #[tokio::test]
    async fn test_parse_caret_tool_invocations_multiline() {
        let text = concat!(
            "^^^write_file\n",
            "project: test\n",
            "path: test.txt\n",
            "content ---\n",
            "This is multiline content\n",
            "with several lines\n",
            "--- content\n",
            "^^^"
        );

        let (result, _) =
            parse_caret_tool_invocations(text, 123, 0, None, &crate::tools::test_registry())
                .unwrap();
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].name, "write_file");
        assert_eq!(result[0].input["project"], "test");
        assert_eq!(result[0].input["path"], "test.txt");
        assert!(
            result[0].input["content"]
                .as_str()
                .unwrap()
                .contains("multiline content")
        );
        assert!(
            result[0].input["content"]
                .as_str()
                .unwrap()
                .contains("several lines")
        );
    }

    #[tokio::test]
    async fn test_parse_caret_tool_invocations_array() {
        let text = concat!(
            "^^^read_files\n",
            "project: test\n",
            "paths: [\n",
            "src/main.rs\n",
            "Cargo.toml\n",
            "README.md\n",
            "]\n",
            "^^^"
        );

        let (result, _) =
            parse_caret_tool_invocations(text, 123, 0, None, &crate::tools::test_registry())
                .unwrap();
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].name, "read_files");
        assert_eq!(result[0].input["project"], "test");
        assert!(result[0].input["paths"].is_array());
        let paths_array = result[0].input["paths"].as_array().unwrap();
        assert_eq!(paths_array.len(), 3);
        assert_eq!(paths_array[0], "src/main.rs");
        assert_eq!(paths_array[1], "Cargo.toml");
        assert_eq!(paths_array[2], "README.md");
    }

    #[tokio::test]
    async fn test_parse_caret_tool_invocations_multiple_multiline() {
        let text = concat!(
            "^^^edit\n",
            "project: test\n",
            "path: test.rs\n",
            "old_text ---\n",
            "old code here\n",
            "--- old_text\n",
            "new_text ---\n",
            "new code here\n",
            "--- new_text\n",
            "^^^"
        );

        let (result, _) =
            parse_caret_tool_invocations(text, 123, 0, None, &crate::tools::test_registry())
                .unwrap();
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].name, "edit");
        assert_eq!(result[0].input["project"], "test");
        assert_eq!(result[0].input["path"], "test.rs");
        assert_eq!(result[0].input["old_text"], "old code here");
        assert_eq!(result[0].input["new_text"], "new code here");
    }

    #[tokio::test]
    async fn test_parse_caret_tool_invocations_with_text_before() {
        let text = concat!("I'll help you with that.\n\n", "^^^list_projects\n", "^^^");

        let (result, _) =
            parse_caret_tool_invocations(text, 123, 0, None, &crate::tools::test_registry())
                .unwrap();
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].name, "list_projects");
    }

    #[tokio::test]
    async fn test_parse_caret_tool_invocations_no_tools() {
        let text = "This is just plain text with no tools.";

        let (result, _) =
            parse_caret_tool_invocations(text, 123, 0, None, &crate::tools::test_registry())
                .unwrap();
        assert_eq!(result.len(), 0);
    }

    #[tokio::test]
    async fn test_parse_caret_tool_invocations_unknown_tool() {
        let text = concat!("^^^unknown_tool\n", "param: value\n", "^^^");

        let result =
            parse_caret_tool_invocations(text, 123, 0, None, &crate::tools::test_registry());
        assert!(result.is_err());
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("Unknown tool: unknown_tool")
        );
    }

    #[test]
    fn test_parse_simple_caret_parameter() {
        assert_eq!(
            parse_simple_caret_parameter("key: value"),
            Some(("key".to_string(), "value".to_string()))
        );

        assert_eq!(
            parse_simple_caret_parameter("  project  :  test-project  "),
            Some(("project".to_string(), "test-project".to_string()))
        );

        // Should skip multiline markers
        assert_eq!(parse_simple_caret_parameter("content: ---"), None);
        assert_eq!(parse_simple_caret_parameter("content ---"), None);

        // Should skip lines without colon
        assert_eq!(parse_simple_caret_parameter("just text"), None);
    }

    #[tokio::test]
    async fn test_parse_caret_tool_invocations_array_vs_single_value() {
        // Test that single value parameters remain as strings with write_file (has single path param)
        let text_single = concat!(
            "^^^write_file\n",
            "project: test\n",
            "path: single-file.txt\n",
            "content: test content\n",
            "^^^"
        );

        let (result, _) =
            parse_caret_tool_invocations(text_single, 123, 0, None, &crate::tools::test_registry())
                .unwrap();
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].name, "write_file");
        assert_eq!(result[0].input["project"], "test");

        // Single path should be a string
        let path = &result[0].input["path"];
        assert!(path.is_string());
        assert_eq!(path.as_str().unwrap(), "single-file.txt");

        // Test that array parameters are always arrays, even with single element
        let text_array = concat!(
            "^^^read_files\n",
            "project: test\n",
            "paths: [\n",
            "single-file.txt\n",
            "]\n",
            "^^^"
        );

        let (result, _) =
            parse_caret_tool_invocations(text_array, 123, 0, None, &crate::tools::test_registry())
                .unwrap();
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].name, "read_files");
        assert_eq!(result[0].input["project"], "test");

        // Array with single element should still be an array
        let paths = &result[0].input["paths"];
        assert!(paths.is_array());
        let paths_array = paths.as_array().unwrap();
        assert_eq!(paths_array.len(), 1);
        assert_eq!(paths_array[0], "single-file.txt");
    }

    #[tokio::test]
    async fn test_parse_caret_tool_invocations_empty_and_whitespace_arrays() {
        // Test with different array scenarios for read_files paths parameter
        let text_empty = concat!(
            "^^^read_files\n",
            "project: test\n",
            "paths: [\n",
            "]\n",
            "^^^"
        );

        let (result, _) =
            parse_caret_tool_invocations(text_empty, 123, 0, None, &crate::tools::test_registry())
                .unwrap();
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].name, "read_files");

        // Empty array should be empty
        let empty_array = result[0].input["paths"].as_array().unwrap();
        assert_eq!(empty_array.len(), 0);

        // Test with whitespace-only and mixed content
        let text_mixed = concat!(
            "^^^read_files\n",
            "project: test\n",
            "paths: [\n",
            "file1.txt\n",
            "  \n",
            "file2.txt\n",
            "\t\n",
            "]\n",
            "^^^"
        );

        let (result, _) =
            parse_caret_tool_invocations(text_mixed, 123, 0, None, &crate::tools::test_registry())
                .unwrap();
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].name, "read_files");

        // Mixed array should only contain non-empty elements (whitespace trimmed)
        let mixed_array = result[0].input["paths"].as_array().unwrap();
        assert_eq!(mixed_array.len(), 2);
        assert_eq!(mixed_array[0], "file1.txt");
        assert_eq!(mixed_array[1], "file2.txt");
    }

    #[tokio::test]
    async fn test_parse_caret_tool_invocations_multiline_and_array_mix() {
        // Test a combination of array parameters and numeric parameters
        let text = concat!(
            "^^^list_files\n",
            "project: test\n",
            "paths: [\n",
            "src/main.rs\n",
            "docs/README.md\n",
            "]\n",
            "max_depth: 3\n",
            "^^^"
        );

        let (result, _) =
            parse_caret_tool_invocations(text, 123, 0, None, &crate::tools::test_registry())
                .unwrap();
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].name, "list_files");

        // Single parameters should be strings
        assert_eq!(result[0].input["project"].as_str().unwrap(), "test");

        // Array parameters should be arrays
        let paths = result[0].input["paths"].as_array().unwrap();
        assert_eq!(paths.len(), 2);
        assert_eq!(paths[0], "src/main.rs");
        assert_eq!(paths[1], "docs/README.md");

        // Numeric parameters should be converted properly
        assert!(result[0].input["max_depth"].is_number());
        assert_eq!(result[0].input["max_depth"].as_u64().unwrap(), 3);
    }

    #[tokio::test]
    async fn test_parse_caret_tool_invocations_with_numeric_parameters() {
        // Test with list_files that has max_depth as integer parameter
        let text = concat!(
            "^^^list_files\n",
            "project: test\n",
            "paths: [\n",
            "src\n",
            "docs\n",
            "]\n",
            "max_depth: 3\n",
            "^^^"
        );

        let (result, _) =
            parse_caret_tool_invocations(text, 123, 0, None, &crate::tools::test_registry())
                .unwrap();
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].name, "list_files");

        // String parameters should remain strings
        assert_eq!(result[0].input["project"].as_str().unwrap(), "test");

        // Array parameters should be arrays
        let paths = result[0].input["paths"].as_array().unwrap();
        assert_eq!(paths.len(), 2);
        assert_eq!(paths[0], "src");
        assert_eq!(paths[1], "docs");

        // Integer parameters should be converted to numbers
        assert!(result[0].input["max_depth"].is_number());
        assert_eq!(result[0].input["max_depth"].as_u64().unwrap(), 3);
    }

    #[tokio::test]
    async fn test_parse_caret_tool_invocations_with_offsets() {
        let text = concat!(
            "Here's some text before the tool.\n",
            "^^^list_files\n",
            "project: test\n",
            "paths: [\n",
            "src\n",
            "]\n",
            "^^^\n",
            "And some text after the tool."
        );

        let (tool_requests, truncated_text) =
            parse_caret_tool_invocations(text, 123, 0, None, &crate::tools::test_registry())
                .unwrap();

        assert_eq!(tool_requests.len(), 1);
        let tool_request = &tool_requests[0];

        // Check that offsets are correctly set
        assert!(tool_request.start_offset.is_some());
        assert!(tool_request.end_offset.is_some());

        let start = tool_request.start_offset.unwrap();
        let end = tool_request.end_offset.unwrap();

        // The tool block should start after "Here's some text before the tool.\n"
        let expected_start = "Here's some text before the tool.\n".len();
        assert_eq!(start, expected_start);

        // Extract the tool block using the offsets
        let tool_block_text = &text[start..end];
        assert!(tool_block_text.starts_with("^^^list_files"));
        assert!(tool_block_text.ends_with("^^^"));

        // Verify the truncated text includes the tool
        assert!(truncated_text.contains("^^^list_files"));
        assert!(truncated_text.contains("^^^"));
    }

    #[tokio::test]
    async fn test_parse_caret_tool_invocations_tool_id_format() {
        let text = concat!(
            "^^^list_files\n",
            "project: test\n",
            "paths: [\n",
            "src\n",
            "]\n",
            "^^^"
        );

        // Test with specific request_id (start_tool_count is not used anymore)
        let request_id = 456;
        let start_tool_count = 0; // Not used in new format

        let (result, _) = parse_caret_tool_invocations(
            text,
            request_id,
            start_tool_count,
            None,
            &crate::tools::test_registry(),
        )
        .unwrap();
        assert_eq!(result.len(), 1);

        // Tool ID should follow the format: "tool-<request_id>-<tool_index_in_request>"
        // First tool in request gets index 1
        let expected_id = format!("tool-{}-{}", request_id, 1);
        assert_eq!(result[0].id, expected_id);
        assert_eq!(result[0].id, "tool-456-1");
    }

    #[tokio::test]
    async fn test_parse_caret_tool_invocations_multiple_tools_id_format() {
        let text = concat!(
            "^^^list_projects\n",
            "^^^\n",
            "^^^list_files\n",
            "project: test\n",
            "paths: [\n",
            "src\n",
            "]\n",
            "^^^\n",
            "^^^write_file\n",
            "project: test\n",
            "path: test.txt\n",
            "content: hello\n",
            "^^^"
        );

        let request_id = 789;
        let (result, _) =
            parse_caret_tool_invocations(text, request_id, 0, None, &crate::tools::test_registry())
                .unwrap();
        assert_eq!(result.len(), 3);

        // First tool should get index 1
        assert_eq!(result[0].id, "tool-789-1");
        assert_eq!(result[0].name, "list_projects");

        // Second tool should get index 2
        assert_eq!(result[1].id, "tool-789-2");
        assert_eq!(result[1].name, "list_files");

        // Third tool should get index 3
        assert_eq!(result[2].id, "tool-789-3");
        assert_eq!(result[2].name, "write_file");
    }
}
