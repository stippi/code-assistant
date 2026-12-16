//! What every tool syntax shows the same way: the stream processors of all
//! three syntaxes (native, XML, caret) fed the same chunks.

use crate::types::ToolSyntax;
use crate::ui::streaming::test_utils::{TestUI, hidden_tools};
use crate::ui::streaming::{DisplayFragment, StreamProcessorTrait, create_stream_processor};
use llm::StreamingChunk;
use std::sync::Arc;

const ALL_SYNTAXES: [ToolSyntax; 3] = [ToolSyntax::Native, ToolSyntax::Xml, ToolSyntax::Caret];

/// A processor for `syntax` that shows what it emits on a fresh [`TestUI`].
fn processor(syntax: ToolSyntax) -> (Box<dyn StreamProcessorTrait>, TestUI) {
    let ui = TestUI::new();
    let processor = create_stream_processor(
        syntax,
        Arc::new(ui.clone()),
        42,
        hidden_tools(),
        crate::tools::test_registry(),
    );
    (processor, ui)
}

#[test]
fn rate_limit_and_retry_notices_reach_the_ui() {
    for syntax in ALL_SYNTAXES {
        let (mut processor, ui) = processor(syntax);
        for chunk in [
            StreamingChunk::Retrying {
                reason: "overloaded".into(),
                attempt: 1,
                max_attempts: 3,
            },
            StreamingChunk::RateLimit {
                seconds_remaining: 5,
            },
            StreamingChunk::RateLimitClear,
        ] {
            processor.process(&chunk).unwrap();
        }
        assert_eq!(
            ui.get_notices(),
            [
                "retrying 1/3: overloaded",
                "rate limit 5",
                "rate limit clear"
            ],
            "{syntax:?}"
        );
    }
}

#[test]
fn native_thinking_is_shown() {
    for syntax in ALL_SYNTAXES {
        let (mut processor, ui) = processor(syntax);
        processor
            .process(&StreamingChunk::Thinking("Let me see".into()))
            .unwrap();
        processor
            .process(&StreamingChunk::Text("Done.".into()))
            .unwrap();
        processor
            .process(&StreamingChunk::StreamingComplete)
            .unwrap();
        assert_eq!(
            ui.get_fragments(),
            [
                DisplayFragment::thinking_text("Let me see"),
                DisplayFragment::PlainText("Done.".into()),
            ],
            "{syntax:?}"
        );
    }
}

/// Stream `chunks` of text through a processor for `syntax`, end the
/// stream, and return the fragments the UI shows.
fn stream_text(syntax: ToolSyntax, chunks: &[&str]) -> Vec<DisplayFragment> {
    let (mut processor, ui) = processor(syntax);
    for chunk in chunks {
        processor
            .process(&StreamingChunk::Text(chunk.to_string()))
            .unwrap();
    }
    processor
        .process(&StreamingChunk::StreamingComplete)
        .unwrap();
    ui.get_fragments()
}

fn plain(text: &str) -> DisplayFragment {
    DisplayFragment::PlainText(text.into())
}

#[test]
fn text_that_could_start_a_tag_is_shown_when_the_stream_ends() {
    for syntax in ALL_SYNTAXES {
        for chunks in [&["Ends with <"][..], &["Ends with ", "<"]] {
            assert_eq!(
                stream_text(syntax, chunks),
                [plain("Ends with <")],
                "{syntax:?} {chunks:?}"
            );
        }
    }
    for syntax in [ToolSyntax::Native, ToolSyntax::Xml] {
        assert_eq!(
            stream_text(syntax, &["See a <thinking"]),
            [plain("See a <thinking")],
            "{syntax:?}"
        );
        assert_eq!(
            stream_text(syntax, &["<thinking>Is a < b"]),
            [DisplayFragment::thinking_text("Is a < b")],
            "{syntax:?}"
        );
    }
}

#[test]
fn text_that_could_start_a_caret_fence_is_shown_when_the_stream_ends() {
    for chunks in [&["Ends with ^^"][..], &["Ends with ", "^^"], &["^^"]] {
        let expected = chunks.concat();
        assert_eq!(
            stream_text(ToolSyntax::Caret, chunks),
            [plain(&expected)],
            "{chunks:?}"
        );
    }
}

#[test]
fn the_last_line_of_a_caret_block_cut_off_is_shown() {
    let fragments = stream_text(
        ToolSyntax::Caret,
        &["Cut:\n^^^execute_command\nproject: test\ncommand_line: rm -rf bu"],
    );
    assert_eq!(
        fragments.last(),
        Some(&DisplayFragment::ToolParameter {
            name: "command_line".into(),
            value: "rm -rf bu".into(),
            tool_id: "tool-42-1".into(),
        }),
        "{fragments:?}"
    );

    let fragments = stream_text(
        ToolSyntax::Caret,
        &["^^^write_file\nproject: test\npath: a.txt\ncontent ---\nfirst\nsecond li"],
    );
    assert_eq!(
        fragments.last(),
        Some(&DisplayFragment::ToolParameter {
            name: "content".into(),
            value: "first\nsecond li".into(),
            tool_id: "tool-42-1".into(),
        }),
        "{fragments:?}"
    );
}

#[test]
fn trailing_whitespace_is_not_shown_when_the_stream_ends() {
    for syntax in ALL_SYNTAXES {
        assert_eq!(
            stream_text(syntax, &["Done.", "\n"]),
            [plain("Done.")],
            "{syntax:?}"
        );
    }
}

#[test]
fn a_native_tool_value_cut_off_is_shown() {
    let (mut processor, ui) = processor(ToolSyntax::Native);
    for chunk in [
        StreamingChunk::InputJson {
            content: String::new(),
            tool_name: Some("read_files".into()),
            tool_id: Some("toolu_1".into()),
        },
        StreamingChunk::InputJson {
            content: r#"{"project": "p", "paths": ["a.rs", "b"#.into(),
            tool_name: None,
            tool_id: None,
        },
        StreamingChunk::StreamingComplete,
    ] {
        processor.process(&chunk).unwrap();
    }
    let fragments = ui.get_fragments();
    assert_eq!(
        fragments.last(),
        Some(&DisplayFragment::ToolParameter {
            name: "paths".into(),
            value: r#"["a.rs", "b"#.into(),
            tool_id: "toolu_1".into(),
        }),
        "{fragments:?}"
    );
}

/// A complete tool block of each text syntax: a write, which allows nothing
/// after it, or a read, which may be followed by more.
fn tool_block(syntax: ToolSyntax, write: bool) -> &'static str {
    match (syntax, write) {
        (ToolSyntax::Xml, true) => {
            "<tool:write_file>\n<param:project>p</param:project>\n<param:path>a</param:path>\n<param:content>x</param:content>\n</tool:write_file>\n"
        }
        (ToolSyntax::Xml, false) => {
            "<tool:read_files>\n<param:project>p</param:project>\n<param:paths>a</param:paths>\n</tool:read_files>\n"
        }
        (_, true) => "^^^write_file\nproject: p\npath: a\ncontent ---\nx\n--- content\n^^^\n",
        (_, false) => "^^^read_files\nproject: p\npaths: [\na\n]\n^^^\n",
    }
}

#[test]
fn thinking_after_a_tool_block_follows_the_chaining_rules_like_text() {
    for syntax in [ToolSyntax::Xml, ToolSyntax::Caret] {
        // After a write, nothing more is shown: the stream ends
        let (mut after_write, _ui) = processor(syntax);
        after_write
            .process(&StreamingChunk::Text(tool_block(syntax, true).into()))
            .unwrap();
        let error = after_write
            .process(&StreamingChunk::Thinking("And now".into()))
            .unwrap_err();
        assert!(
            matches!(error, agent_core::UIError::StopStreaming(_)),
            "{syntax:?}"
        );

        // After a read, it waits like text for the end of the answer
        let (mut processor, ui) = processor(syntax);
        processor
            .process(&StreamingChunk::Text(tool_block(syntax, false).into()))
            .unwrap();
        processor
            .process(&StreamingChunk::Thinking("And now".into()))
            .unwrap();
        assert!(
            !ui.get_fragments()
                .contains(&DisplayFragment::thinking_text("And now")),
            "{syntax:?}"
        );
        processor
            .process(&StreamingChunk::StreamingComplete)
            .unwrap();
        assert_eq!(
            ui.get_fragments().last(),
            Some(&DisplayFragment::thinking_text("And now")),
            "{syntax:?}"
        );
    }
}

/// Ways the stream may cut `text` into chunks: whole, one character at a
/// time, in pieces of a few characters, and at each side of every
/// multi-byte character.
fn splittings(text: &str) -> Vec<Vec<String>> {
    let chars: Vec<char> = text.chars().collect();
    let mut splittings = vec![vec![text.to_string()]];
    for size in [1, 2, 3, 5, 7] {
        splittings.push(chars.chunks(size).map(|c| c.iter().collect()).collect());
    }
    let mut cuts = Vec::new();
    for (index, ch) in text.char_indices() {
        if ch.len_utf8() > 1 {
            cuts.extend([index, index + ch.len_utf8()]);
        }
    }
    if !cuts.is_empty() {
        let mut pieces = Vec::new();
        let mut start = 0;
        for cut in cuts.into_iter().filter(|&cut| cut > 0 && cut < text.len()) {
            if cut > start {
                pieces.push(text[start..cut].to_string());
                start = cut;
            }
        }
        pieces.push(text[start..].to_string());
        splittings.push(pieces);
    }
    splittings
}

#[test]
fn text_shows_the_same_however_the_stream_is_cut() {
    let texts = [
        "Hello world",
        "Hello\n\nworld\n",
        "Grüße 😀 aus Köln\n\n- eins\n- zwei  \nEnde",
        "Mid-line ^^^read_files\nis no tool",
        "a < b",
    ];
    for syntax in ALL_SYNTAXES {
        for text in texts {
            let whole = stream_text(syntax, &[text]);
            for chunks in splittings(text) {
                let chunks: Vec<&str> = chunks.iter().map(String::as_str).collect();
                assert_eq!(stream_text(syntax, &chunks), whole, "{syntax:?} {chunks:?}");
            }
        }
    }
}

#[test]
fn a_tool_tag_without_its_end_is_text_after_a_while() {
    let text = format!("<tool:{}", "x".repeat(200));
    assert_eq!(stream_text(ToolSyntax::Xml, &[&text]), [plain(&text)]);
}
