//! Parsing helpers for tool inputs: paths with line ranges and
//! search/replace diff blocks. The dialect parsers (XML/Caret) live in
//! `crate::tool_dialects`.

use crate::types::ToolError;
use anyhow::Result;
use fs_explorer::FileReplacement;
use std::path::{Path, PathBuf};

/// Represents a parsed path with optional line ranges
#[derive(Debug, Clone)]
pub struct PathWithLineRange {
    pub path: PathBuf,
    pub start_line: Option<usize>,
    pub end_line: Option<usize>,
}

impl PathWithLineRange {
    /// Parse a path that may end in a line range: `file.txt:10-20`,
    /// `file.txt:15`, `file.txt:-20` or `file.txt:10-`.
    ///
    /// Only a suffix of that form after the last colon is a range; any other
    /// colon belongs to the path (`notes/12:30 meeting.md`, a drive letter
    /// like `C:\src`).
    pub fn parse(path_str: &str) -> Result<Self, ToolError> {
        Self::parse_preferring(path_str, |_| false)
    }

    /// Like [`Self::parse`], but when `literal_exists` says a file named by
    /// the whole string exists (`backup:12`), that file wins over the range.
    pub fn parse_preferring(
        path_str: &str,
        literal_exists: impl FnOnce(&Path) -> bool,
    ) -> Result<Self, ToolError> {
        let whole = || Self {
            path: PathBuf::from(path_str),
            start_line: None,
            end_line: None,
        };
        let Some((file_path, range)) = path_str.rsplit_once(':') else {
            return Ok(whole());
        };
        let is_drive = file_path.len() == 1 && file_path.chars().all(|c| c.is_ascii_alphabetic());
        let has_range_form = range.chars().any(|c| c.is_ascii_digit())
            && range.chars().all(|c| c.is_ascii_digit() || c == '-')
            && range.matches('-').count() <= 1;
        if file_path.is_empty() || is_drive || !has_range_form {
            return Ok(whole());
        }
        if literal_exists(Path::new(path_str)) {
            return Ok(whole());
        }

        let number = |part: &str| -> Result<Option<usize>, ToolError> {
            if part.is_empty() {
                return Ok(None);
            }
            part.parse::<usize>()
                .map(Some)
                .map_err(|_| ToolError::ParseError(format!("Invalid line number: {part}")))
        };
        let (start_line, end_line) = match range.split_once('-') {
            Some((start, end)) => (number(start)?, number(end)?),
            None => {
                let line = number(range)?;
                (line, line)
            }
        };
        Ok(Self {
            path: PathBuf::from(file_path),
            start_line,
            end_line,
        })
    }
}

pub fn parse_search_replace_blocks(content: &str) -> Result<Vec<FileReplacement>, ToolError> {
    let mut replacements = Vec::new();
    let mut lines = content.lines().peekable();
    let mut had_valid_block = false;

    // Skip leading empty lines
    while let Some(line) = lines.peek() {
        if line.trim().is_empty() {
            lines.next();
        } else {
            break;
        }
    }

    // Check first non-empty line is a start marker
    if let Some(line) = lines.peek() {
        let trimmed = line.trim_end();
        if !trimmed.starts_with("<<<<<<< SEARCH") {
            return Err(ToolError::ParseError(
                "Malformed diff: Unexpected content before diff markers".to_string(),
            ));
        }
    } else {
        // Empty content
        return Err(ToolError::ParseError(
            "Malformed diff: No search/replace blocks found. Expecting content to start with <<<<<<< SEARCH".to_string(),
        ));
    }

    while let Some(line) = lines.next() {
        // Skip empty lines between blocks
        if line.trim().is_empty() {
            continue;
        }

        // Match the exact marker without trimming leading whitespace
        let is_search_all = line.trim_end() == "<<<<<<< SEARCH_ALL";
        let is_search = line.trim_end() == "<<<<<<< SEARCH";

        if is_search || is_search_all {
            had_valid_block = true;
            let mut search = String::new();
            let mut replace = String::new();
            let mut found_separator = false;

            // Collect search content until we find the separator
            for line in lines.by_ref() {
                if line.trim_end() == "=======" {
                    found_separator = true;
                    break;
                }
                if !search.is_empty() {
                    search.push('\n');
                }
                search.push_str(line);
            }

            if !found_separator {
                return Err(ToolError::ParseError(
                    "Malformed diff: Missing separator marker (=======)".to_string(),
                ));
            }

            // Collect replace content
            let end_marker = if is_search_all {
                ">>>>>>> REPLACE_ALL"
            } else {
                ">>>>>>> REPLACE"
            };
            let mut found_end_marker = false;

            // Before collecting the replace content, we'll check if there are
            // additional separator markers in the remaining content
            {
                // Clone the iterator to peek ahead without consuming it
                let preview_iter = lines.clone();
                let mut lines_to_end_marker = Vec::new();
                let mut reached_end_marker = false;

                // Collect all lines until end marker
                for line in preview_iter {
                    if line.trim_end() == end_marker {
                        reached_end_marker = true;
                        break;
                    }
                    lines_to_end_marker.push(line);
                }

                if !reached_end_marker {
                    return Err(ToolError::ParseError(
                        "Malformed diff: Missing closing marker".to_string(),
                    ));
                }

                // Check for invalid separators
                let separator_count = lines_to_end_marker
                    .iter()
                    .filter(|line| line.trim_end() == "=======")
                    .count();

                // Special case: allow one separator if it's the last line before end marker
                if separator_count > 0 {
                    let last_line = lines_to_end_marker.last();

                    if separator_count > 1
                        || (last_line.is_some_and(|line| line.trim_end() != "======="))
                    {
                        return Err(ToolError::ParseError(
                            "Malformed diff: Multiple separator markers (=======) found in the content. This is not allowed as it would make it impossible to edit files containing separators.".to_string(),
                        ));
                    }
                }
            }

            // Now actually process the replace content
            while let Some(current_line) = lines.next() {
                // Check for end marker
                if current_line.trim_end() == end_marker {
                    found_end_marker = true;
                    break;
                }

                // Check if this is a separator right before end marker
                if current_line.trim_end() == "=======" {
                    if let Some(next_line) = lines.peek()
                        && next_line.trim_end() == end_marker
                    {
                        // Skip this separator if it's right before the end marker
                        continue;
                    }

                    // This should never happen due to our check above, but just in case
                    return Err(ToolError::ParseError(
                        "Malformed diff: Found separator marker (=======) in replace content. This is not allowed as it would make subsequent edits impossible.".to_string(),
                    ));
                }

                // Regular content line - add to replace content
                if !replace.is_empty() {
                    replace.push('\n');
                }
                replace.push_str(current_line);
            }

            if !found_end_marker {
                return Err(ToolError::ParseError(
                    "Malformed diff: Missing closing marker (>>>>>>> REPLACE)".to_string(),
                ));
            }

            replacements.push(FileReplacement {
                search,
                replace,
                replace_all: is_search_all,
            });
        } else {
            // Found a non-empty line that isn't a start marker
            return Err(ToolError::ParseError(
                "Malformed diff: Unexpected content between diff blocks".to_string(),
            ));
        }
    }

    // Check for non-whitespace content after all blocks are processed
    for line in lines {
        if !line.trim().is_empty() {
            return Err(ToolError::ParseError(
                "Malformed diff: Unexpected content after diff blocks".to_string(),
            ));
        }
    }

    if !had_valid_block {
        return Err(ToolError::ParseError(
            "Malformed diff: No valid search/replace blocks found".to_string(),
        ));
    }

    Ok(replacements)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parsed(path: &str) -> (PathBuf, Option<usize>, Option<usize>) {
        let p = PathWithLineRange::parse(path).unwrap();
        (p.path, p.start_line, p.end_line)
    }

    fn whole(path: &str) -> (PathBuf, Option<usize>, Option<usize>) {
        (PathBuf::from(path), None, None)
    }

    #[test]
    fn line_ranges_after_the_last_colon() {
        assert_eq!(
            parsed("src/main.rs:10-20"),
            (PathBuf::from("src/main.rs"), Some(10), Some(20))
        );
        assert_eq!(
            parsed("src/main.rs:15"),
            (PathBuf::from("src/main.rs"), Some(15), Some(15))
        );
        assert_eq!(
            parsed("src/main.rs:-20"),
            (PathBuf::from("src/main.rs"), None, Some(20))
        );
        assert_eq!(
            parsed("src/main.rs:10-"),
            (PathBuf::from("src/main.rs"), Some(10), None)
        );
        assert_eq!(parsed("src/main.rs"), whole("src/main.rs"));
    }

    #[test]
    fn a_colon_in_a_file_name_is_part_of_the_path() {
        assert_eq!(
            parsed("notes/12:30 meeting.md"),
            whole("notes/12:30 meeting.md")
        );
        assert_eq!(parsed("logs/a:b.txt"), whole("logs/a:b.txt"));
        assert_eq!(parsed("file:"), whole("file:"));
        assert_eq!(parsed("file:-"), whole("file:-"));
        assert_eq!(parsed("file:1-2-3"), whole("file:1-2-3"));
        // A range still applies after a colon in the name.
        assert_eq!(
            parsed("logs/a:b.txt:3-4"),
            (PathBuf::from("logs/a:b.txt"), Some(3), Some(4))
        );
    }

    #[test]
    fn windows_paths_keep_their_drive() {
        assert_eq!(parsed(r"C:\src\main.rs"), whole(r"C:\src\main.rs"));
        assert_eq!(parsed("C:/src/main.rs"), whole("C:/src/main.rs"));
        assert_eq!(
            parsed(r"C:\src\main.rs:5-6"),
            (PathBuf::from(r"C:\src\main.rs"), Some(5), Some(6))
        );
    }

    #[test]
    fn an_existing_file_with_the_literal_name_wins_over_a_range() {
        let exists = |path: &std::path::Path| path == std::path::Path::new("backup:12");
        let p = PathWithLineRange::parse_preferring("backup:12", exists).unwrap();
        assert_eq!((p.path, p.start_line, p.end_line), whole("backup:12"));
        let p = PathWithLineRange::parse_preferring("other:12", exists).unwrap();
        assert_eq!(
            (p.path, p.start_line, p.end_line),
            (PathBuf::from("other"), Some(12), Some(12))
        );
    }

    #[test]
    fn test_parse_search_replace_blocks_normal() {
        let content = concat!(
            "<<<<<<< SEARCH\n",
            "if a > b {\n",
            "    return a;\n",
            "}\n",
            "=======\n",
            "if a >= b {\n",
            "    return a;\n",
            "}\n",
            ">>>>>>> REPLACE"
        );

        let result = parse_search_replace_blocks(content).unwrap();
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].search, "if a > b {\n    return a;\n}");
        assert_eq!(result[0].replace, "if a >= b {\n    return a;\n}");
        assert!(!result[0].replace_all);
    }

    #[test]
    fn test_parse_search_replace_blocks_multiple() {
        let content = concat!(
            "<<<<<<< SEARCH\n",
            "if a > b {\n",
            "=======\n",
            "if a >= b {\n",
            ">>>>>>> REPLACE\n",
            "<<<<<<< SEARCH\n",
            "return a;\n",
            "=======\n",
            "return a + 1;\n",
            ">>>>>>> REPLACE"
        );

        let result = parse_search_replace_blocks(content).unwrap();
        assert_eq!(result.len(), 2);
        assert_eq!(result[0].search, "if a > b {");
        assert_eq!(result[0].replace, "if a >= b {");
        assert_eq!(result[1].search, "return a;");
        assert_eq!(result[1].replace, "return a + 1;");
    }

    #[test]
    fn test_parse_search_replace_blocks_with_second_separator() {
        let content = concat!(
            "<<<<<<< SEARCH\n",
            "if a > b {\n",
            "    return a;\n",
            "}\n",
            "=======\n",
            "if a >= b {\n",
            "    // Add a comment\n",
            "=======\n",
            ">>>>>>> REPLACE"
        );

        let result = parse_search_replace_blocks(content).unwrap();
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].search, "if a > b {\n    return a;\n}");
        assert_eq!(result[0].replace, "if a >= b {\n    // Add a comment");
    }

    #[test]
    fn test_parse_search_replace_blocks_empty_sections() {
        let content = concat!(
            "<<<<<<< SEARCH\n",
            "// This comment will be removed\n",
            "=======\n",
            ">>>>>>> REPLACE"
        );

        let result = parse_search_replace_blocks(content).unwrap();
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].search, "// This comment will be removed");
        assert_eq!(result[0].replace, "");
    }

    #[test]
    fn test_parse_search_replace_all_blocks() {
        let content = concat!(
            "<<<<<<< SEARCH_ALL\n",
            "console.log(\n",
            "=======\n",
            "logger.debug(\n",
            ">>>>>>> REPLACE_ALL"
        );

        let result = parse_search_replace_blocks(content).unwrap();
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].search, "console.log(");
        assert_eq!(result[0].replace, "logger.debug(");
        assert!(result[0].replace_all);
    }

    #[test]
    fn test_parse_mixed_search_replace_blocks() {
        let content = concat!(
            "<<<<<<< SEARCH\n",
            "function test() {\n",
            "=======\n",
            "function renamed() {\n",
            ">>>>>>> REPLACE\n",
            "<<<<<<< SEARCH_ALL\n",
            "console.log(\n",
            "=======\n",
            "logger.debug(\n",
            ">>>>>>> REPLACE_ALL"
        );

        let result = parse_search_replace_blocks(content).unwrap();
        assert_eq!(result.len(), 2);
        assert_eq!(result[0].search, "function test() {");
        assert_eq!(result[0].replace, "function renamed() {");
        assert!(!result[0].replace_all);
        assert_eq!(result[1].search, "console.log(");
        assert_eq!(result[1].replace, "logger.debug(");
        assert!(result[1].replace_all);
    }

    #[test]
    fn test_parse_multiple_search_replace_blocks_whitespace() {
        let content = concat!(
            "\n",
            "<<<<<<< SEARCH\n",
            "function test() {\n",
            "=======\n",
            "function renamed() {\n",
            ">>>>>>> REPLACE\n",
            "\n",
            "<<<<<<< SEARCH\n",
            "console.log(\n",
            "=======\n",
            "logger.debug(\n",
            ">>>>>>> REPLACE",
            "\n",
        );

        let result = parse_search_replace_blocks(content).unwrap();
        assert_eq!(result.len(), 2);
        assert_eq!(result[0].search, "function test() {");
        assert_eq!(result[0].replace, "function renamed() {");
        assert!(!result[0].replace_all);
        assert_eq!(result[1].search, "console.log(");
        assert_eq!(result[1].replace, "logger.debug(");
        assert!(!result[1].replace_all);
    }

    #[test]
    fn test_parse_malformed_diff_with_missing_closing_marker() {
        let content = concat!(
            "<<<<<<< SEARCH\n",
            "        content to search\n",
            "=======\n",
            "        content to replace with\n",
            "======="
        );

        // The diff is malformed (no closing >>>>>>> marker), so the function should return an error
        let result = parse_search_replace_blocks(content);
        assert!(result.is_err(), "Expected an error for malformed diff");
        let error_message = result.unwrap_err().to_string();
        assert!(
            error_message.contains("Missing closing marker"),
            "Error should mention the missing closing marker: {error_message}"
        );
    }

    #[test]
    fn test_parse_malformed_diff_with_multiple_separators() {
        let content = concat!(
            "<<<<<<< SEARCH\n",
            "        content to search\n",
            "=======\n",
            "        some more content to search\n",
            "=======\n",
            "        content to replace with\n",
            ">>>>>>> REPLACE\n",
        );

        // The diff is malformed (it has multiple separators), so the function should return an error
        let result = parse_search_replace_blocks(content);
        assert!(
            result.is_err(),
            "Expected an error for malformed diff with multiple separators"
        );
        let error_message = result.unwrap_err().to_string();

        assert!(
            error_message.contains("Multiple separator markers"),
            "Error should mention the problem with multiple separator markers: {error_message}"
        );
    }

    #[test]
    fn test_parse_malformed_diff_missing_start_marker() {
        let content = concat!(
            "Some regular content\n",
            "content to search\n",
            "=======\n",
            "content to replace with\n",
            ">>>>>>> REPLACE"
        );

        // The diff is malformed (no start <<<<<<< marker), so the function should return an error
        let result = parse_search_replace_blocks(content);
        assert!(result.is_err(), "Expected an error for malformed diff");
        let error_message = result.unwrap_err().to_string();
        assert!(
            error_message.contains("content before diff markers"),
            "Error should mention unexpected content: {error_message}"
        );
    }

    #[test]
    fn test_parse_malformed_diff_with_content_between_blocks() {
        let content = concat!(
            "<<<<<<< SEARCH\n",
            "content to search\n",
            "=======\n",
            "content to replace with\n",
            ">>>>>>> REPLACE\n",
            "Unexpected content between blocks\n",
            "<<<<<<< SEARCH\n",
            "second search\n",
            "=======\n",
            "second replace\n",
            ">>>>>>> REPLACE"
        );

        // The diff is malformed (non-whitespace content between blocks), so the function should return an error
        let result = parse_search_replace_blocks(content);
        assert!(result.is_err(), "Expected an error for malformed diff");
        let error_message = result.unwrap_err().to_string();
        assert!(
            error_message.contains("Unexpected content between diff blocks"),
            "Error should mention unexpected content between blocks: {error_message}"
        );
    }

    #[test]
    fn test_parse_malformed_diff_with_content_after_last_block() {
        let content = concat!(
            "<<<<<<< SEARCH\n",
            "content to search\n",
            "=======\n",
            "content to replace with\n",
            ">>>>>>> REPLACE\n",
            "Unexpected content after the last block"
        );

        // The diff is malformed (non-whitespace content after last block), so the function should return an error
        let result = parse_search_replace_blocks(content);
        assert!(result.is_err(), "Expected an error for malformed diff");
        let error_message = result.unwrap_err().to_string();

        // With the current implementation, this is detected as content between blocks
        // since we don't distinguish between "after last block" and "between blocks"
        assert!(
            error_message.contains("Unexpected content between diff blocks"),
            "Error should mention unexpected content: {error_message}"
        );
    }
}
