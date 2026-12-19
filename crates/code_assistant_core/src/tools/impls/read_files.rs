use super::outside_project::Resolved;
use crate::tools::ToolServicesAccess;
use crate::tools::core::{
    Render, ResourcesTracker, Tool, ToolContext, ToolResult, ToolSpec, capabilities,
};
use crate::tools::parse::PathWithLineRange;
use anyhow::{Result, anyhow};
use fs_explorer::CodeExplorer;
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::path::{Path, PathBuf};

/// Prefix each line of content with its line number.
/// Format: "  N | line content" where N is right-aligned based on max line number width.
/// The `start_line` parameter specifies the 1-indexed line number to start from (default 1).
fn prefix_lines_with_numbers(content: &str, start_line: usize) -> String {
    let lines: Vec<&str> = content.lines().collect();
    let total_lines = lines.len();
    let max_line_number = start_line + total_lines.saturating_sub(1);
    let width = max_line_number.to_string().len();

    lines
        .iter()
        .enumerate()
        .map(|(idx, line)| format!("{:>width$} | {}", start_line + idx, line, width = width))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Read a file, or only the requested lines of it.
async fn read_lines(
    explorer: &dyn CodeExplorer,
    full_path: &Path,
    parsed: &PathWithLineRange,
) -> Result<String> {
    if parsed.start_line.is_some() || parsed.end_line.is_some() {
        explorer
            .read_file_range(full_path, parsed.start_line, parsed.end_line)
            .await
    } else {
        explorer.read_file(full_path).await
    }
}

/// Maximum file size in bytes before requiring explicit opt-in
const MAX_FILE_SIZE: usize = 200 * 1024; // 200KB

// Input type for the read_files tool
#[derive(Deserialize, Serialize)]
pub struct ReadFilesInput {
    pub project: String,
    pub paths: Vec<String>,
    /// If true, prefix each line with its line number (1-indexed)
    #[serde(default, skip_serializing_if = "is_false")]
    pub prefix_line_numbers: bool,
    /// If true, bypass the file size limit check. Use when you explicitly need to read
    /// a large file in full.
    #[serde(default, skip_serializing_if = "is_false")]
    pub ignore_size_limit: bool,
}

fn is_false(b: &bool) -> bool {
    !b
}

/// Content of a loaded file with optional line offset information
#[derive(Serialize, Clone)]
pub struct LoadedFileContent {
    pub content: String,
    /// The 1-indexed line number where this content starts (for line range reads)
    pub start_line: usize,
}

// Custom deserializer for backward compatibility with old sessions
// that stored loaded_files as a map of path to String
impl<'de> Deserialize<'de> for LoadedFileContent {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        use serde::de::{self, MapAccess, Visitor};

        struct LoadedFileContentVisitor;

        impl<'de> Visitor<'de> for LoadedFileContentVisitor {
            type Value = LoadedFileContent;

            fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
                formatter.write_str("a string or a LoadedFileContent struct")
            }

            // Old format: just a string
            fn visit_str<E>(self, value: &str) -> Result<Self::Value, E>
            where
                E: de::Error,
            {
                Ok(LoadedFileContent {
                    content: value.to_string(),
                    start_line: 1,
                })
            }

            fn visit_string<E>(self, value: String) -> Result<Self::Value, E>
            where
                E: de::Error,
            {
                Ok(LoadedFileContent {
                    content: value,
                    start_line: 1,
                })
            }

            // New format: struct with content and start_line
            fn visit_map<M>(self, mut map: M) -> Result<Self::Value, M::Error>
            where
                M: MapAccess<'de>,
            {
                let mut content = None;
                let mut start_line = None;

                while let Some(key) = map.next_key::<String>()? {
                    match key.as_str() {
                        "content" => content = Some(map.next_value()?),
                        "start_line" => start_line = Some(map.next_value()?),
                        _ => {
                            let _ = map.next_value::<serde::de::IgnoredAny>()?;
                        }
                    }
                }

                Ok(LoadedFileContent {
                    content: content.ok_or_else(|| de::Error::missing_field("content"))?,
                    start_line: start_line.unwrap_or(1),
                })
            }
        }

        deserializer.deserialize_any(LoadedFileContentVisitor)
    }
}

// Output type
#[derive(Serialize, Deserialize)]
pub struct ReadFilesOutput {
    pub project: String,
    /// The files in the order they were read, which is the order they are
    /// rendered in
    pub loaded_files: IndexMap<PathBuf, LoadedFileContent>,
    pub failed_files: Vec<(PathBuf, String)>,
    /// If true, prefix each line with its line number when rendering
    #[serde(default)]
    pub prefix_line_numbers: bool,
    /// Images read from an MCP server's resources (`:mcp:<server>` scope).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<LoadedImage>,
}

/// An image resource, sent to the model as an image.
#[derive(Serialize, Deserialize, Clone)]
pub struct LoadedImage {
    pub path: PathBuf,
    pub media_type: String,
    pub base64_data: String,
}

// Render implementation for output formatting
impl Render for ReadFilesOutput {
    fn status(&self) -> String {
        let loaded = self.loaded_files.len() + self.images.len();
        if self.failed_files.is_empty() {
            format!("Successfully loaded {loaded} file(s)")
        } else {
            format!(
                "Loaded {loaded} file(s), failed to load {} file(s)",
                self.failed_files.len()
            )
        }
    }

    fn render(&self, tracker: &mut ResourcesTracker) -> String {
        let mut formatted = String::new();

        // Handle failed files first
        for (path, error) in &self.failed_files {
            formatted.push_str(&format!(
                "Failed to load '{}' in project '{}': {}\n",
                path.display(),
                self.project,
                error
            ));
        }

        // Format loaded files, checking for redundancy
        if !self.loaded_files.is_empty() || !self.images.is_empty() {
            formatted.push_str("Successfully loaded the following file(s):\n");

            for image in &self.images {
                formatted.push_str(&format!(
                    ">>>>> FILE: {} ({}, attached as an image)\n<<<<< END FILE\n",
                    image.path.display(),
                    image.media_type
                ));
            }

            for (path, file_content) in &self.loaded_files {
                // Generate a unique resource ID for this file with content hash
                let content_hash = format!("{:x}", md5::compute(&file_content.content));
                let resource_id =
                    format!("file:{}:{}:{}", self.project, path.display(), content_hash);

                if !tracker.is_rendered(&resource_id) {
                    // This file hasn't been rendered yet
                    let display_content = if self.prefix_line_numbers {
                        prefix_lines_with_numbers(&file_content.content, file_content.start_line)
                    } else {
                        file_content.content.clone()
                    };
                    formatted.push_str(&format!(
                        ">>>>> FILE: {}\n{}\n<<<<< END FILE\n",
                        path.display(),
                        display_content
                    ));

                    // Mark as rendered
                    tracker.mark_rendered(resource_id);
                } else {
                    // This file has already been rendered
                    formatted.push_str(&format!(
                        ">>>>> FILE: {} (content shown in another tool invocation)\n<<<<< END FILE\n",
                        path.display()
                    ));
                }
            }
        }

        formatted
    }

    fn render_images(&self) -> Vec<tools_core::render::ImageData> {
        self.images
            .iter()
            .map(|image| tools_core::render::ImageData {
                media_type: image.media_type.clone(),
                base64_data: image.base64_data.clone(),
            })
            .collect()
    }

    fn cap_images(&mut self, max_edge: u32) {
        for image in &mut self.images {
            if let Some((media_type, base64_data)) =
                tools_core::cap_base64_image(&image.media_type, &image.base64_data, max_edge)
            {
                image.media_type = media_type;
                image.base64_data = base64_data;
            }
        }
    }

    fn render_for_ui(&self, _tracker: &mut ResourcesTracker) -> String {
        // Emit structured JSON for the UI renderer to display with line numbers.
        // Each file entry contains path, content, and start_line.
        let files: Vec<serde_json::Value> = self
            .loaded_files
            .iter()
            .map(|(path, fc)| {
                json!({
                    "path": path.to_string_lossy(),
                    "content": fc.content,
                    "start_line": fc.start_line,
                })
            })
            .collect();

        let errors: Vec<serde_json::Value> = self
            .failed_files
            .iter()
            .map(|(path, err)| {
                json!({
                    "path": path.to_string_lossy(),
                    "error": err,
                })
            })
            .collect();

        // The images themselves reach the UI with the tool result; these name
        // them.
        let images: Vec<serde_json::Value> = self
            .images
            .iter()
            .map(|image| {
                json!({
                    "path": image.path.to_string_lossy(),
                    "media_type": image.media_type,
                })
            })
            .collect();

        json!({
            "kind": "read_files",
            "files": files,
            "errors": errors,
            "images": images,
        })
        .to_string()
    }
}

// ToolResult implementation
impl ToolResult for ReadFilesOutput {
    fn is_success(&self) -> bool {
        (!self.loaded_files.is_empty() || !self.images.is_empty()) && self.failed_files.is_empty()
    }
}

// Tool implementation
pub struct ReadFilesTool;

#[async_trait::async_trait]
impl Tool for ReadFilesTool {
    type Input = ReadFilesInput;
    type Output = ReadFilesOutput;

    fn spec(&self) -> ToolSpec {
        let description = concat!(
            "Read files in a project. You can specify line ranges by appending them to the file path using a colon.\n",
            "\n",
            "Examples:\n",
            "- file.txt - Read the entire file. Prefer this form unless you are absolutely sure you need only a section of the file.\n",
            "- file.txt:10-20 - Read only lines 10 to 20\n",
            "- file.txt:10- - Read from line 10 to the end\n",
            "- file.txt:-20 - Read from the beginning to line 20\n",
            "- file.txt:15 - Read only line 15"
        );
        ToolSpec {
            name: "read_files".into(),
            description: description.into(),
            parameters_schema: serde_json::json!({
                "type": "object",
                "properties": {
                    "project": {
                        "examples": ["project-name"],
                        "type": "string",
                        "description": "Name of the project containing the files. The reserved values `:config:` and `:system:` instead address the shared user and bundled skill directories (used to read skill resources); `:mcp:<server>` addresses an MCP server's resources, whose paths are resource URIs."
                    },
                    "paths": {
                        "examples": ["File path here"],
                        "type": "array",
                        "description": "Paths to the files relative to the project root directory. Can include line ranges using 'file.txt:10-20' syntax. A path outside the project (absolute, or leading out with `..`) is read only after the user approves it.",
                        "items": {
                            "type": "string"
                        }
                    },
                    "prefix_line_numbers": {
                        "type": "boolean",
                        "description": "If true, prefix each line with its line number (1-indexed). Line number and true content are separated by ' | '. Default is false.",
                        "default": false
                    },
                    "ignore_size_limit": {
                        "type": "boolean",
                        "description": "If true, bypass the file size limit check (~200KB). Only set this if you explicitly need to read a very large file in full.",
                        "default": false
                    }
                },
                "required": ["project", "paths"]
            }),
            annotations: Some(json!({
                "readOnlyHint": true,
                "idempotentHint": true
            })),
            capabilities: ToolSpec::capabilities(&[
                capabilities::READ_ONLY,
                // Refuses files over MAX_FILE_SIZE without a line range.
                capabilities::FULL_OUTPUT,
                capabilities::SCOPE_MCP,
                capabilities::SCOPE_AGENT,
                capabilities::SCOPE_AGENT_DIFF,
                capabilities::SCOPE_SUBAGENT_DEFAULT,
                capabilities::SCOPE_SUBAGENT_DEFAULT_DIFF,
            ]),
            multiline_params: &[],
            hidden: false,
            title_template: Some("Reading {paths}"),
        }
    }

    async fn execute<'a>(
        &self,
        context: &mut ToolContext<'a>,
        input: &mut Self::Input,
    ) -> Result<Self::Output> {
        if let Some(server) = crate::config::mcp_scope_server(&input.project) {
            return Ok(read_mcp_resources(context, server, input).await);
        }

        // Resolve the scope (a project name, or a reserved skills-scope token
        // such as `:config:` / `:system:`) to a sandboxed explorer.
        let explorer = crate::config::explorer_for_scope(context.project_manager(), &input.project)
            .map_err(|e| anyhow!("Failed to resolve scope {}: {}", input.project, e))?;

        let mut loaded_files = IndexMap::new();
        let mut failed_files = Vec::new();

        // Parse each path string to extract line range information
        let root = explorer.root_dir();
        let mut requests = Vec::new();
        for path_str in input.paths.clone() {
            // A file whose name only looks like `name:12` is read whole.
            match PathWithLineRange::parse_preferring(&path_str, |path| root.join(path).is_file()) {
                Ok(parsed) => requests.push((path_str, parsed)),
                Err(e) => failed_files.push((PathBuf::from(path_str), e.to_string())),
            }
        }

        // Reading outside the project needs the user's approval, asked once
        // for all such paths of this call.
        let resolved = super::outside_project::resolve_and_approve(
            context,
            "read_files",
            tools_core::FileAccess::Read,
            &root,
            requests.iter().map(|(_, parsed)| parsed.path.as_path()),
        )
        .await;

        // Files inside the project, announced to the UI as resources
        let mut project_files = Vec::new();
        for ((path_str, parsed_path), resolved) in requests.into_iter().zip(resolved) {
            // Determine the start line for line numbering
            // If a start_line is specified, use it; otherwise default to 1
            let start_line = parsed_path.start_line.unwrap_or(1);

            let outside_explorer;
            let (file_explorer, full_path, inside) = match resolved {
                Resolved::Refused(denial) => {
                    failed_files.push((PathBuf::from(&path_str), denial));
                    continue;
                }
                // Approved: read through an explorer rooted at the file's folder.
                Resolved::Outside(full_path) => {
                    outside_explorer = super::outside_project::explorer_for(&full_path);
                    (outside_explorer.as_ref(), full_path, false)
                }
                Resolved::Inside => (explorer.as_ref(), root.join(&parsed_path.path), true),
            };
            let read_result = read_lines(file_explorer, &full_path, &parsed_path).await;

            match read_result {
                Ok(content) => {
                    // Check file size unless explicitly opted out or using line ranges
                    let has_line_range =
                        parsed_path.start_line.is_some() || parsed_path.end_line.is_some();
                    if !input.ignore_size_limit && !has_line_range && content.len() > MAX_FILE_SIZE
                    {
                        let line_count = content.lines().count();
                        let size_kb = content.len() / 1024;
                        let line_info = if line_count <= 1 {
                            format!(
                                "{size_kb}KB, {line_count} line (this appears to be a minified or \
                                 single-line file)"
                            )
                        } else {
                            format!("{size_kb}KB, {line_count} lines")
                        };
                        failed_files.push((
                            PathBuf::from(&path_str),
                            format!(
                                "File is too large to read in full ({line_info}). Options:\n\
                                 - Use line ranges to read specific sections, e.g. {path_str}:1-200\n\
                                 - Use search_files to find relevant sections first\n\
                                 - Set ignore_size_limit to true if you need the entire file"
                            ),
                        ));
                        continue;
                    }
                    // The agent saw the file now: a later change to it by
                    // someone else makes its own next change fail.
                    if has_line_range {
                        if let Ok(whole) = file_explorer.read_file(&full_path).await {
                            context.seen_files().saw(&full_path, &whole);
                        }
                    } else {
                        context.seen_files().saw(&full_path, &content);
                    }
                    loaded_files.insert(
                        PathBuf::from(&path_str),
                        LoadedFileContent {
                            content,
                            start_line,
                        },
                    );
                    if inside {
                        project_files.push(parsed_path.path);
                    }
                }
                Err(e) => {
                    failed_files.push((PathBuf::from(&path_str), e.to_string()));
                }
            }
        }

        // Emit resource events for loaded files inside the project
        if let Some(ui) = context.ui() {
            for path in project_files {
                let _ = ui
                    .send_event(crate::ui::UiEvent::ResourceLoaded {
                        project: input.project.clone(),
                        path,
                    })
                    .await;
            }
        }

        Ok(ReadFilesOutput {
            project: input.project.clone(),
            loaded_files,
            failed_files,
            prefix_line_numbers: input.prefix_line_numbers,
            images: Vec::new(),
        })
    }
}

/// The requested lines of a resource's `text`, or why they are not read.
fn resource_text(
    request: &super::mcp_resources::ResourceRequest,
    text: &str,
    ignore_size_limit: bool,
) -> Result<String, String> {
    let content = request.select_lines(text)?;
    if !ignore_size_limit && !request.has_line_range() && content.len() > MAX_FILE_SIZE {
        return Err(format!(
            "Resource is too large to read in full ({}KB, {} lines). Read a line range, \
             e.g. {}:1-200, or set ignore_size_limit to true",
            content.len() / 1024,
            content.lines().count(),
            request.uri
        ));
    }
    Ok(content)
}

/// Read resources of the MCP server an `:mcp:<server>` scope names: each
/// path is a resource URI, optionally with a line range.
async fn read_mcp_resources(
    context: &mut ToolContext<'_>,
    server: &str,
    input: &ReadFilesInput,
) -> ReadFilesOutput {
    use super::mcp_resources::{ResourceRequest, resource_server};
    use mcp_client::ResourcePart;

    let mut output = ReadFilesOutput {
        project: input.project.clone(),
        loaded_files: IndexMap::new(),
        failed_files: Vec::new(),
        prefix_line_numbers: input.prefix_line_numbers,
        images: Vec::new(),
    };
    let server = match resource_server(context, server) {
        Ok(server) => server,
        Err(error) => {
            for path in &input.paths {
                output
                    .failed_files
                    .push((PathBuf::from(path), error.clone()));
            }
            return output;
        }
    };

    for path in &input.paths {
        let mut request = ResourceRequest::parse(path, &server.catalog);
        let mut result = server.connection.read_resource(request.uri).await;
        // A range cut off an unlisted URI may have been part of it.
        if result.is_err() && request.has_line_range() && !server.catalog.lists(request.uri) {
            let whole = ResourceRequest::whole(path);
            if let Ok(whole_result) = server.connection.read_resource(whole.uri).await {
                request = whole;
                result = Ok(whole_result);
            }
        }
        let result = match result {
            Ok(result) => result,
            Err(error) => {
                output
                    .failed_files
                    .push((PathBuf::from(path), format!("{error:#}")));
                continue;
            }
        };
        let parts: Vec<ResourcePart> = result
            .contents
            .iter()
            .map(ResourcePart::from_contents)
            .collect();
        // Several parts become one file each, named by their own URI with the
        // requested range, which applies to each of them.
        let range = &path[request.uri.len()..];
        let single = parts.len() == 1;
        for part in parts {
            let name = if single || part.uri().is_empty() {
                path.clone()
            } else {
                format!("{}{range}", part.uri())
            };
            match part {
                ResourcePart::Text { text, .. } => {
                    match resource_text(&request, &text, input.ignore_size_limit) {
                        Ok(content) => {
                            output.loaded_files.insert(
                                PathBuf::from(name),
                                LoadedFileContent {
                                    content,
                                    start_line: request.start_line.unwrap_or(1),
                                },
                            );
                        }
                        Err(error) => output.failed_files.push((PathBuf::from(name), error)),
                    }
                }
                ResourcePart::Image {
                    media_type,
                    base64_data,
                    ..
                } => output.images.push(LoadedImage {
                    path: PathBuf::from(name),
                    media_type,
                    base64_data,
                }),
                unusable => {
                    let reason = unusable.unusable_reason().unwrap_or_default();
                    output.failed_files.push((PathBuf::from(path), reason));
                }
            }
        }
    }
    output
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mocks::ToolTestFixture;

    #[test]
    fn test_loaded_file_content_deserialize_backward_compat() {
        // Old format: just a string value in the map
        let old_json = r#"{
            "project": "test",
            "loaded_files": {
                "file.txt": "file content here"
            },
            "failed_files": []
        }"#;

        let output: ReadFilesOutput = serde_json::from_str(old_json).unwrap();
        assert_eq!(output.loaded_files.len(), 1);
        let content = output.loaded_files.get(&PathBuf::from("file.txt")).unwrap();
        assert_eq!(content.content, "file content here");
        assert_eq!(content.start_line, 1);
        assert!(!output.prefix_line_numbers);
    }

    #[test]
    fn test_loaded_file_content_deserialize_new_format() {
        // New format: struct with content and start_line
        let new_json = r#"{
            "project": "test",
            "loaded_files": {
                "file.txt:10-20": {
                    "content": "file content here",
                    "start_line": 10
                }
            },
            "failed_files": [],
            "prefix_line_numbers": true
        }"#;

        let output: ReadFilesOutput = serde_json::from_str(new_json).unwrap();
        assert_eq!(output.loaded_files.len(), 1);
        let content = output
            .loaded_files
            .get(&PathBuf::from("file.txt:10-20"))
            .unwrap();
        assert_eq!(content.content, "file content here");
        assert_eq!(content.start_line, 10);
        assert!(output.prefix_line_numbers);
    }

    /// A result renders its files in the order it holds them, also once
    /// stored and loaded again.
    #[test]
    fn files_render_in_a_stable_order() {
        let names = [
            "h.rs", "a.rs", "g.rs", "b.rs", "f.rs", "c.rs", "e.rs", "d.rs",
        ];
        let output = ReadFilesOutput {
            project: "p".to_string(),
            loaded_files: names
                .iter()
                .map(|name| {
                    (
                        PathBuf::from(name),
                        LoadedFileContent {
                            content: format!("// {name}"),
                            start_line: 1,
                        },
                    )
                })
                .collect(),
            failed_files: Vec::new(),
            prefix_line_numbers: false,
            images: Vec::new(),
        };
        let rendered = output.render(&mut ResourcesTracker::new());
        let order: Vec<&str> = rendered
            .lines()
            .filter_map(|line| line.strip_prefix(">>>>> FILE: "))
            .collect();
        assert_eq!(order, names);

        let stored = serde_json::to_string(&output).unwrap();
        for _ in 0..3 {
            let loaded: ReadFilesOutput = serde_json::from_str(&stored).unwrap();
            assert_eq!(loaded.render(&mut ResourcesTracker::new()), rendered);
            assert_eq!(
                loaded.render_for_ui(&mut ResourcesTracker::new()),
                output.render_for_ui(&mut ResourcesTracker::new())
            );
        }
    }

    #[tokio::test]
    async fn test_read_files_output_rendering() {
        // Create output with some test data
        let mut loaded_files = IndexMap::new();
        loaded_files.insert(
            PathBuf::from("test.txt"),
            LoadedFileContent {
                content: "Test file content".to_string(),
                start_line: 1,
            },
        );

        let failed_files = vec![(PathBuf::from("missing.txt"), "File not found".to_string())];

        let output = ReadFilesOutput {
            project: "test-project".to_string(),
            loaded_files,
            failed_files,
            prefix_line_numbers: false,
            images: Vec::new(),
        };

        let mut tracker = ResourcesTracker::new();
        let rendered = output.render(&mut tracker);

        // Verify rendering
        assert!(rendered.contains("Failed to load 'missing.txt'"));
        assert!(rendered.contains("File not found"));
        assert!(rendered.contains(">>>>> FILE: test.txt"));
        assert!(rendered.contains("Test file content"));
    }

    #[tokio::test]
    async fn test_read_files_emits_resource_loaded_events() -> Result<()> {
        use crate::ui::UiEvent;

        // Create a tool registry
        let registry = crate::tools::test_registry();

        // Get the read_files tool
        let read_files_tool = registry
            .get("read_files")
            .expect("read_files tool should be registered");

        // Create test fixture with files and UI for event capture
        let mut fixture = ToolTestFixture::with_files(vec![
            (
                "test.txt".to_string(),
                "Line 1\nLine 2\nLine 3\nLine 4\nLine 5".to_string(),
            ),
            ("test2.txt".to_string(), "Another file content".to_string()),
        ])
        .with_ui();
        let mut context = fixture.context();

        // Parameters for read_files
        let mut params = json!({
            "project": "test-project",
            "paths": ["test.txt", "test2.txt"]
        });

        // Execute the tool
        let result = read_files_tool.invoke(&mut context, &mut params).await?;

        // Format the output
        let mut tracker = crate::tools::core::ResourcesTracker::new();
        let output = result.as_render().render(&mut tracker);

        // Check the output
        assert!(output.contains("Successfully loaded"));

        // Drop context to release borrow before checking events
        drop(context);

        // Verify ResourceLoaded events were emitted
        let events = fixture.ui().unwrap().events();
        let resource_events: Vec<_> = events
            .iter()
            .filter(|e| matches!(e, UiEvent::ResourceLoaded { .. }))
            .collect();

        assert_eq!(resource_events.len(), 2, "Expected 2 ResourceLoaded events");

        // Check that both files have events
        let has_test_txt = events.iter().any(|e| {
            matches!(e, UiEvent::ResourceLoaded { project, path }
                if project == "test-project" && path == &PathBuf::from("test.txt"))
        });
        let has_test2_txt = events.iter().any(|e| {
            matches!(e, UiEvent::ResourceLoaded { project, path }
                if project == "test-project" && path == &PathBuf::from("test2.txt"))
        });

        assert!(has_test_txt, "Expected ResourceLoaded event for test.txt");
        assert!(has_test2_txt, "Expected ResourceLoaded event for test2.txt");

        Ok(())
    }

    #[test]
    fn test_prefix_lines_with_numbers_basic() {
        let content = "line one\nline two\nline three";
        let result = prefix_lines_with_numbers(content, 1);
        assert_eq!(result, "1 | line one\n2 | line two\n3 | line three");
    }

    #[test]
    fn test_prefix_lines_with_numbers_double_digits() {
        // Create content with 12 lines to test padding
        let lines: Vec<&str> = (1..=12).map(|_| "content").collect();
        let content = lines.join("\n");
        let result = prefix_lines_with_numbers(&content, 1);

        // Lines 1-9 should be padded with a space
        assert!(result.contains(" 1 | content"));
        assert!(result.contains(" 9 | content"));
        // Lines 10-12 should not have extra padding
        assert!(result.contains("10 | content"));
        assert!(result.contains("12 | content"));
    }

    #[test]
    fn test_prefix_lines_with_numbers_empty_lines() {
        let content = "first\n\nthird";
        let result = prefix_lines_with_numbers(content, 1);
        assert_eq!(result, "1 | first\n2 | \n3 | third");
    }

    #[test]
    fn test_prefix_lines_with_numbers_single_line() {
        let content = "only line";
        let result = prefix_lines_with_numbers(content, 1);
        assert_eq!(result, "1 | only line");
    }

    #[test]
    fn test_prefix_lines_with_numbers_with_offset() {
        // Simulate reading lines 30-32 of a file
        let content = "line thirty\nline thirty-one\nline thirty-two";
        let result = prefix_lines_with_numbers(content, 30);
        assert_eq!(
            result,
            "30 | line thirty\n31 | line thirty-one\n32 | line thirty-two"
        );
    }

    #[test]
    fn test_prefix_lines_with_numbers_offset_padding() {
        // Test that padding works correctly with offset (e.g., lines 95-105)
        let lines: Vec<&str> = (0..11).map(|_| "content").collect();
        let content = lines.join("\n");
        let result = prefix_lines_with_numbers(&content, 95);

        // Lines 95-99 should be padded with a space
        assert!(result.contains(" 95 | content"));
        assert!(result.contains(" 99 | content"));
        // Lines 100-105 should not have extra padding
        assert!(result.contains("100 | content"));
        assert!(result.contains("105 | content"));
    }

    #[tokio::test]
    async fn test_read_files_with_prefix_line_numbers() -> Result<()> {
        // Create a tool registry
        let registry = crate::tools::test_registry();

        // Get the read_files tool
        let read_files_tool = registry
            .get("read_files")
            .expect("read_files tool should be registered");

        // Create test fixture with files
        let mut fixture = ToolTestFixture::with_files(vec![(
            "test.txt".to_string(),
            "Line 1\nLine 2\nLine 3".to_string(),
        )]);
        let mut context = fixture.context();

        // Parameters for read_files with prefix_line_numbers enabled
        let mut params = json!({
            "project": "test-project",
            "paths": ["test.txt"],
            "prefix_line_numbers": true
        });

        // Execute the tool
        let result = read_files_tool.invoke(&mut context, &mut params).await?;

        // Format the output
        let mut tracker = crate::tools::core::ResourcesTracker::new();
        let output = result.as_render().render(&mut tracker);

        // Check that line numbers are prefixed
        assert!(output.contains("1 | Line 1"));
        assert!(output.contains("2 | Line 2"));
        assert!(output.contains("3 | Line 3"));

        Ok(())
    }

    #[tokio::test]
    async fn test_read_files_without_prefix_line_numbers() -> Result<()> {
        // Create a tool registry
        let registry = crate::tools::test_registry();

        // Get the read_files tool
        let read_files_tool = registry
            .get("read_files")
            .expect("read_files tool should be registered");

        // Create test fixture with files
        let mut fixture = ToolTestFixture::with_files(vec![(
            "test.txt".to_string(),
            "Line 1\nLine 2\nLine 3".to_string(),
        )]);
        let mut context = fixture.context();

        // Parameters for read_files without prefix_line_numbers (default)
        let mut params = json!({
            "project": "test-project",
            "paths": ["test.txt"]
        });

        // Execute the tool
        let result = read_files_tool.invoke(&mut context, &mut params).await?;

        // Format the output
        let mut tracker = crate::tools::core::ResourcesTracker::new();
        let output = result.as_render().render(&mut tracker);

        // Check that line numbers are NOT prefixed
        assert!(!output.contains("1 | Line 1"));
        assert!(output.contains("Line 1"));
        assert!(output.contains("Line 2"));
        assert!(output.contains("Line 3"));

        Ok(())
    }

    #[tokio::test]
    async fn test_read_files_output_rendering_with_line_numbers() {
        // Create output with some test data
        let mut loaded_files = IndexMap::new();
        loaded_files.insert(
            PathBuf::from("test.txt"),
            LoadedFileContent {
                content: "first\nsecond\nthird".to_string(),
                start_line: 1,
            },
        );

        let output = ReadFilesOutput {
            project: "test-project".to_string(),
            loaded_files,
            failed_files: vec![],
            prefix_line_numbers: true,
            images: Vec::new(),
        };

        let mut tracker = ResourcesTracker::new();
        let rendered = output.render(&mut tracker);

        // Verify rendering with line numbers
        assert!(rendered.contains(">>>>> FILE: test.txt"));
        assert!(rendered.contains("1 | first"));
        assert!(rendered.contains("2 | second"));
        assert!(rendered.contains("3 | third"));
    }

    #[tokio::test]
    async fn test_read_files_output_rendering_with_line_numbers_and_offset() {
        // Create output simulating a line range read (lines 30-32)
        let mut loaded_files = IndexMap::new();
        loaded_files.insert(
            PathBuf::from("test.txt:30-32"),
            LoadedFileContent {
                content: "line thirty\nline thirty-one\nline thirty-two".to_string(),
                start_line: 30,
            },
        );

        let output = ReadFilesOutput {
            project: "test-project".to_string(),
            loaded_files,
            failed_files: vec![],
            prefix_line_numbers: true,
            images: Vec::new(),
        };

        let mut tracker = ResourcesTracker::new();
        let rendered = output.render(&mut tracker);

        // Verify rendering with line numbers starting at 30
        assert!(rendered.contains(">>>>> FILE: test.txt:30-32"));
        assert!(rendered.contains("30 | line thirty"));
        assert!(rendered.contains("31 | line thirty-one"));
        assert!(rendered.contains("32 | line thirty-two"));
    }

    #[tokio::test]
    async fn test_read_files_with_line_range_and_prefix() -> Result<()> {
        // Create a tool registry
        let registry = crate::tools::test_registry();

        // Get the read_files tool
        let read_files_tool = registry
            .get("read_files")
            .expect("read_files tool should be registered");

        // Create test fixture with a file that has 10 lines
        let mut fixture = ToolTestFixture::with_files(vec![(
            "test.txt".to_string(),
            "Line 1\nLine 2\nLine 3\nLine 4\nLine 5\nLine 6\nLine 7\nLine 8\nLine 9\nLine 10"
                .to_string(),
        )]);
        let mut context = fixture.context();

        // Parameters for read_files with line range and prefix_line_numbers enabled
        let mut params = json!({
            "project": "test-project",
            "paths": ["test.txt:3-5"],
            "prefix_line_numbers": true
        });

        // Execute the tool
        let result = read_files_tool.invoke(&mut context, &mut params).await?;

        // Format the output
        let mut tracker = crate::tools::core::ResourcesTracker::new();
        let output = result.as_render().render(&mut tracker);

        // Check that line numbers start at 3 (the line range start)
        assert!(output.contains("3 | Line 3"));
        assert!(output.contains("4 | Line 4"));
        assert!(output.contains("5 | Line 5"));

        // Make sure we don't have line 1 or 2
        assert!(!output.contains("1 | "));
        assert!(!output.contains("2 | "));

        Ok(())
    }

    #[tokio::test]
    async fn test_read_files_rejects_large_file() -> Result<()> {
        let registry = crate::tools::test_registry();
        let read_files_tool = registry
            .get("read_files")
            .expect("read_files tool should be registered");

        // Create a file larger than MAX_FILE_SIZE (200KB)
        let large_content = "x".repeat(250 * 1024);

        let mut fixture =
            ToolTestFixture::with_files(vec![("large.txt".to_string(), large_content)]);
        let mut context = fixture.context();

        let mut params = json!({
            "project": "test-project",
            "paths": ["large.txt"]
        });

        let result = read_files_tool.invoke(&mut context, &mut params).await?;

        let mut tracker = crate::tools::core::ResourcesTracker::new();
        let output = result.as_render().render(&mut tracker);

        // Should fail with a size error
        assert!(!result.is_success());
        assert!(output.contains("too large to read in full"));
        assert!(output.contains("ignore_size_limit"));
        // Should include line count info
        assert!(output.contains("1 line"));

        Ok(())
    }

    #[tokio::test]
    async fn test_read_files_large_file_with_ignore_size_limit() -> Result<()> {
        let registry = crate::tools::test_registry();
        let read_files_tool = registry
            .get("read_files")
            .expect("read_files tool should be registered");

        let large_content = "line\n".repeat(50_000); // ~250KB

        let mut fixture =
            ToolTestFixture::with_files(vec![("large.txt".to_string(), large_content.clone())]);
        let mut context = fixture.context();

        let mut params = json!({
            "project": "test-project",
            "paths": ["large.txt"],
            "ignore_size_limit": true
        });

        let result = read_files_tool.invoke(&mut context, &mut params).await?;

        let mut tracker = crate::tools::core::ResourcesTracker::new();
        let output = result.as_render().render(&mut tracker);

        // Should succeed when ignore_size_limit is true
        assert!(result.is_success());
        assert!(output.contains("Successfully loaded"));

        Ok(())
    }

    #[tokio::test]
    async fn test_read_files_large_file_with_line_range_bypasses_limit() -> Result<()> {
        let registry = crate::tools::test_registry();
        let read_files_tool = registry
            .get("read_files")
            .expect("read_files tool should be registered");

        let large_content = (1..=50_000)
            .map(|i| format!("Line {i}"))
            .collect::<Vec<_>>()
            .join("\n");

        let mut fixture =
            ToolTestFixture::with_files(vec![("large.txt".to_string(), large_content)]);
        let mut context = fixture.context();

        // Reading a specific range should always work regardless of file size
        let mut params = json!({
            "project": "test-project",
            "paths": ["large.txt:1-50"]
        });

        let result = read_files_tool.invoke(&mut context, &mut params).await?;

        let mut tracker = crate::tools::core::ResourcesTracker::new();
        let output = result.as_render().render(&mut tracker);

        assert!(result.is_success());
        assert!(output.contains("Line 1"));
        assert!(output.contains("Line 50"));

        Ok(())
    }

    #[tokio::test]
    async fn test_read_files_large_file_error_shows_line_count() -> Result<()> {
        let registry = crate::tools::test_registry();
        let read_files_tool = registry
            .get("read_files")
            .expect("read_files tool should be registered");

        // Multi-line file over 200KB
        let large_content = (1..=10_000)
            .map(|i| format!("This is line number {i} with some extra padding text"))
            .collect::<Vec<_>>()
            .join("\n");

        let mut fixture = ToolTestFixture::with_files(vec![("big.rs".to_string(), large_content)]);
        let mut context = fixture.context();

        let mut params = json!({
            "project": "test-project",
            "paths": ["big.rs"]
        });

        let result = read_files_tool.invoke(&mut context, &mut params).await?;

        let mut tracker = crate::tools::core::ResourcesTracker::new();
        let output = result.as_render().render(&mut tracker);

        assert!(!result.is_success());
        assert!(output.contains("10000 lines"));

        Ok(())
    }

    #[tokio::test]
    async fn test_read_files_large_single_line_file_shows_minified_warning() -> Result<()> {
        let registry = crate::tools::test_registry();
        let read_files_tool = registry
            .get("read_files")
            .expect("read_files tool should be registered");

        // Single-line file (minified JSON) over 200KB
        let large_content = format!("{{{}}}", "\"key\":\"value\",".repeat(20_000));

        let mut fixture =
            ToolTestFixture::with_files(vec![("data.json".to_string(), large_content)]);
        let mut context = fixture.context();

        let mut params = json!({
            "project": "test-project",
            "paths": ["data.json"]
        });

        let result = read_files_tool.invoke(&mut context, &mut params).await?;

        let mut tracker = crate::tools::core::ResourcesTracker::new();
        let output = result.as_render().render(&mut tracker);

        assert!(!result.is_success());
        assert!(output.contains("minified") || output.contains("single-line"));

        Ok(())
    }

    use super::super::outside_project::tests::{OutsideAccessMediator, outside_setup};

    fn read_input(paths: &[&str]) -> ReadFilesInput {
        ReadFilesInput {
            project: "proj".into(),
            paths: paths.iter().map(|p| p.to_string()).collect(),
            prefix_line_numbers: false,
            ignore_size_limit: false,
        }
    }

    #[tokio::test]
    async fn reading_outside_the_project_asks_once_and_reads_when_allowed() {
        let (dir, fixture) = outside_setup();
        let mediator = OutsideAccessMediator::new(tools_core::PermissionDecision::GrantedOnce);
        let mut fixture = fixture.with_permission_handler(mediator.clone());
        let absolute = dir.path().join("outside.txt");
        let absolute = absolute.to_str().unwrap();
        let mut input = read_input(&["inside.txt", "../outside.txt:2", absolute]);

        let output = ReadFilesTool
            .execute(&mut fixture.context(), &mut input)
            .await
            .unwrap();

        assert!(output.failed_files.is_empty(), "{:?}", output.failed_files);
        assert_eq!(
            output.loaded_files[&PathBuf::from("inside.txt")].content,
            "inside"
        );
        assert_eq!(
            output.loaded_files[&PathBuf::from("../outside.txt:2")].content,
            "two"
        );
        assert_eq!(
            output.loaded_files[&PathBuf::from(absolute)].content,
            "one\ntwo\nthree"
        );
        let canonical = dir.path().join("outside.txt").canonicalize().unwrap();
        assert_eq!(*mediator.asked.lock().unwrap(), vec![vec![canonical]]);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn file_names_with_colons_are_read() {
        let (dir, mut fixture) = outside_setup();
        let project = dir.path().join("proj");
        std::fs::write(project.join("12:30 notes.md"), "notes").unwrap();
        std::fs::write(project.join("backup:2"), "literal").unwrap();
        std::fs::write(project.join("backup"), "one\ntwo").unwrap();
        let mut input = read_input(&["12:30 notes.md", "backup:2", "inside.txt:1"]);

        let output = ReadFilesTool
            .execute(&mut fixture.context(), &mut input)
            .await
            .unwrap();

        assert!(output.failed_files.is_empty(), "{:?}", output.failed_files);
        let content = |path: &str| output.loaded_files[&PathBuf::from(path)].content.clone();
        assert_eq!(content("12:30 notes.md"), "notes");
        assert_eq!(content("backup:2"), "literal");
        assert_eq!(content("inside.txt:1"), "inside");
    }

    #[tokio::test]
    async fn denied_outside_read_fails_only_the_outside_paths() {
        let (_dir, fixture) = outside_setup();
        let mediator = OutsideAccessMediator::new(tools_core::PermissionDecision::Denied);
        let mut fixture = fixture.with_permission_handler(mediator);
        let mut input = read_input(&["inside.txt", "../outside.txt"]);

        let output = ReadFilesTool
            .execute(&mut fixture.context(), &mut input)
            .await
            .unwrap();

        assert!(
            output
                .loaded_files
                .contains_key(&PathBuf::from("inside.txt"))
        );
        assert_eq!(output.failed_files.len(), 1);
        assert!(output.failed_files[0].1.contains("denied"));
    }

    #[tokio::test]
    async fn outside_read_without_a_permission_handler_is_rejected() {
        let (_dir, mut fixture) = outside_setup();
        let mut input = read_input(&["../outside.txt"]);

        let output = ReadFilesTool
            .execute(&mut fixture.context(), &mut input)
            .await
            .unwrap();

        assert!(output.loaded_files.is_empty());
        assert!(output.failed_files[0].1.contains("outside project root"));
    }

    #[tokio::test]
    async fn session_grant_for_outside_reads_stops_asking() {
        let (_dir, fixture) = outside_setup();
        let mediator = OutsideAccessMediator::new(tools_core::PermissionDecision::GrantedSession);
        let mut fixture = fixture.with_permission_handler(mediator.clone());

        for _ in 0..2 {
            let mut input = read_input(&["../outside.txt"]);
            let output = ReadFilesTool
                .execute(&mut fixture.context(), &mut input)
                .await
                .unwrap();
            assert!(output.failed_files.is_empty(), "{:?}", output.failed_files);
        }
        assert_eq!(mediator.asked.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn the_sessions_spill_files_are_read_without_asking() {
        let (dir, fixture) = outside_setup();
        let mediator = OutsideAccessMediator::new(tools_core::PermissionDecision::Denied);
        let mut fixture = fixture
            .with_permission_handler(mediator.clone())
            .with_session_id("proj/2026-12-09-001".into())
            .with_spill_threshold(10);
        let spill = fixture.output_spill().unwrap().clone();
        let own = spill
            .spill_text(
                Some("proj/2026-12-09-001"),
                "execute_command",
                Some("a"),
                "first\nsecond\nthird\n",
            )
            .and_then(|spilled| spilled.path)
            .unwrap();
        let other = spill
            .spill_text(
                Some("proj/2026-12-09-002"),
                "execute_command",
                Some("b"),
                "another session's\n",
            )
            .and_then(|spilled| spilled.path)
            .unwrap();
        let own_range = format!("{}:2-3", own.display());
        let other_path = other.display().to_string();
        let outside = dir.path().join("outside.txt");
        let outside = outside.to_str().unwrap();
        let mut input = read_input(&[&own_range, &other_path, outside]);

        let output = ReadFilesTool
            .execute(&mut fixture.context(), &mut input)
            .await
            .unwrap();

        assert_eq!(
            output.loaded_files[&PathBuf::from(&own_range)].content,
            "second\nthird"
        );
        // Another session's spill file and ordinary outside files still
        // need approval, which was denied.
        let failed: Vec<_> = output
            .failed_files
            .iter()
            .map(|(path, _)| path.clone())
            .collect();
        assert_eq!(
            failed,
            vec![PathBuf::from(&other_path), PathBuf::from(outside)]
        );
        let asked = mediator.asked.lock().unwrap().clone();
        assert_eq!(asked.len(), 1);
        assert!(!asked[0].contains(&own), "{asked:?}");
    }
}
