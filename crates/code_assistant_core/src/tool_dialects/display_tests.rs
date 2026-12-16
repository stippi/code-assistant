//! What every tool syntax shows the same way: the stream processors of all
//! three syntaxes (native, XML, caret) fed the same chunks.

use crate::types::ToolSyntax;
use crate::ui::streaming::test_utils::{TestUI, hidden_tools};
use crate::ui::streaming::{DisplayFragment, StreamProcessorTrait, create_stream_processor};
use llm::{ContentBlock, Message, MessageContent, StreamingChunk};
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

/// The chunks a provider streams `message` as, its text cut by `cut`.
/// Images have no chunk: they are left out of the parity samples.
fn chunks_of(message: &Message, cut: &dyn Fn(&str) -> Vec<String>) -> Vec<StreamingChunk> {
    let MessageContent::Structured(blocks) = &message.content else {
        panic!("samples are structured")
    };
    let mut chunks = Vec::new();
    for block in blocks {
        match block {
            ContentBlock::Thinking { thinking, .. } => {
                chunks.extend(cut(thinking).into_iter().map(StreamingChunk::Thinking));
            }
            ContentBlock::RedactedThinking { summary, .. } => {
                chunks.push(StreamingChunk::ReasoningStarted);
                for llm::ReasoningSummaryItem::SummaryText { text } in summary {
                    chunks.push(StreamingChunk::ReasoningSummaryStart);
                    chunks.extend(
                        cut(text)
                            .into_iter()
                            .map(StreamingChunk::ReasoningSummaryDelta),
                    );
                }
                chunks.push(StreamingChunk::ReasoningComplete);
            }
            ContentBlock::Text { text, .. } => {
                chunks.extend(cut(text).into_iter().map(StreamingChunk::Text));
            }
            ContentBlock::ToolUse {
                id, name, input, ..
            } => {
                chunks.push(StreamingChunk::InputJson {
                    content: String::new(),
                    tool_name: Some(name.clone()),
                    tool_id: Some(id.clone()),
                });
                chunks.extend(cut(&input.to_string()).into_iter().map(|content| {
                    StreamingChunk::InputJson {
                        content,
                        tool_name: None,
                        tool_id: None,
                    }
                }));
            }
            other => panic!("no chunk streams {other:?}"),
        }
    }
    chunks.push(StreamingChunk::StreamingComplete);
    chunks
}

/// `fragments` merged the way a UI merges them as they arrive.
fn merged(fragments: Vec<DisplayFragment>) -> Vec<DisplayFragment> {
    let ui = TestUI::new();
    for fragment in &fragments {
        crate::ui::UserInterface::display_fragment(&ui, fragment).unwrap();
    }
    ui.get_fragments()
}

/// Stored answers of each syntax, as the agent stores them: the text of
/// text syntaxes ends after the last tool block that runs.
fn parity_samples(syntax: ToolSyntax) -> Vec<Message> {
    let texts: &[&str] = match syntax {
        ToolSyntax::Native => &[
            "Hello\n\nworld\n",
            "Ends with <",
            "a < b and c > d",
            "<thinking>hm</thinking>\nAnswer here",
            "Some text <thinking>inner\n</thinking> after",
            "Grüße 😀 aus Köln\n\n- eins\n- zwei  \nEnde",
        ],
        ToolSyntax::Xml => &[
            "Hello\n\nworld\n",
            "Ends with <",
            "a < b and c > d, <tool:a",
            "<thinking>hm</thinking>\nAnswer here",
            "Grüße 😀 aus Köln\n\n- eins\n- zwei  \nEnde",
            "I'll read.\n<tool:read_files>\n<param:project>p</param:project>\n<param:paths>a.rs</param:paths>\n</tool:read_files>",
            "Text <tool:read_files>\n<param:project>p</param:project>\n</tool:read_files>\nThen more.",
            "Write:\n<tool:write_file>\n<param:project>p</param:project>\n<param:path>a.rs</param:path>\n<param:content>\nfn main() {\n    x < y;\n}\n</param:content>\n</tool:write_file>",
            "Cut:\n<tool:execute_command>\n<param:project>test</param:project>\n<param:command_line>rm -rf bu",
            "Plan:\n<tool:update_plan>\n<param:entries>[]</param:entries>\n</tool:update_plan>\nDone.",
            "<param:x>outside</param:x> a tool",
        ],
        ToolSyntax::Caret => &[
            "Hello\n\nworld\n",
            "Ends with ^^",
            "Grüße 😀 aus Köln\n\n- eins\n- zwei  \nEnde",
            "Mid-line ^^^read_files\nis no tool",
            "I'll read.\n^^^read_files\nproject: p\npaths: [\na.rs\n]\n^^^",
            "Text\n^^^read_files\nproject: p\n^^^\n\nThen more.",
            "Write:\n^^^write_file\nproject: p\npath: a.rs\ncontent ---\nfn main() {\n\n    x;\n}\n--- content\n^^^",
            "Cut:\n^^^execute_command\nproject: test\ncommand_line: rm -rf bu",
            "Plan:\n^^^update_plan\nentries: [\nx\n]\n^^^\nDone.",
        ],
    };
    let mut samples: Vec<Message> = texts
        .iter()
        .map(|text| {
            Message::new_assistant_content(vec![ContentBlock::new_text(*text)]).with_request_id(42)
        })
        .collect();
    samples.push(
        Message::new_assistant_content(vec![
            ContentBlock::new_thinking("Let me think", "sig"),
            ContentBlock::new_redacted_thinking("r1", vec!["Summary"], "data"),
            ContentBlock::new_text("Answer"),
        ])
        .with_request_id(42),
    );
    if syntax == ToolSyntax::Native {
        samples.push(
            Message::new_assistant_content(vec![
                ContentBlock::new_text("I'll read.\n"),
                ContentBlock::new_tool_use(
                    "toolu_1",
                    "read_files",
                    serde_json::json!({"project": "p", "paths": ["a.rs", "b.rs"]}),
                ),
                ContentBlock::new_tool_use(
                    "toolu_2",
                    "update_plan",
                    serde_json::json!({"entries": []}),
                ),
            ])
            .with_request_id(42),
        );
    }
    samples
}

/// What a stored answer shows equals what it showed while it streamed,
/// however the stream was cut. Differences that remain by design, and
/// are left out of the samples:
/// - Durations of thinking and tool calls come from the stored
///   timestamps; a streaming answer has none yet.
/// - Images arrive with the stored message only.
/// - `ReasoningStarted` marks what a live answer is busy with; a stored
///   one shows its reasoning summary without it.
/// - A native tool call shows its object and array values as the model
///   wrote them while streaming, compact JSON once stored (the samples
///   stream compact JSON). A call cut off at the output limit is stored
///   with the input the client could parse, often none.
#[test]
fn a_stored_answer_shows_what_it_showed_while_streaming() {
    for syntax in ALL_SYNTAXES {
        for message in parity_samples(syntax) {
            let (mut loader, _ui) = processor(syntax);
            let loaded = merged(loader.extract_fragments_from_message(&message).unwrap());
            let text: String = match &message.content {
                MessageContent::Structured(blocks) => blocks
                    .iter()
                    .filter_map(|block| match block {
                        ContentBlock::Text { text, .. } => Some(text.as_str()),
                        _ => None,
                    })
                    .collect(),
                MessageContent::Text(text) => text.clone(),
            };
            for index in 0..splittings(&text).len() {
                let cut = |part: &str| {
                    splittings(part).swap_remove(index.min(splittings(part).len() - 1))
                };
                let (mut streamer, ui) = processor(syntax);
                for chunk in chunks_of(&message, &cut) {
                    streamer.process(&chunk).unwrap();
                }
                let streamed: Vec<_> = ui
                    .get_fragments()
                    .into_iter()
                    .filter(|fragment| *fragment != DisplayFragment::ReasoningStarted)
                    .collect();
                assert_eq!(streamed, loaded, "{syntax:?}, cut #{index} of {text:?}");
            }
        }
    }
}

/// A tool call as a text syntax shows it: its name and the values of its
/// parameters.
type ShownCall = (String, Vec<(String, String)>);

/// The tool calls the answer `text` in a text syntax shows while it
/// streams, up to where the stream is ended.
fn shown_tool_calls(syntax: ToolSyntax, text: &str) -> Vec<ShownCall> {
    let (mut processor, ui) = processor(syntax);
    let stopped = processor
        .process(&StreamingChunk::Text(text.to_string()))
        .is_err();
    if !stopped {
        processor
            .process(&StreamingChunk::StreamingComplete)
            .unwrap();
    }
    let mut calls: Vec<ShownCall> = Vec::new();
    for fragment in ui.get_fragments() {
        match fragment {
            DisplayFragment::ToolName { name, .. } => calls.push((name, Vec::new())),
            DisplayFragment::ToolParameter { name, value, .. } => {
                calls.last_mut().unwrap().1.push((name, value));
            }
            _ => {}
        }
    }
    calls
}

/// The tool calls the agent runs of the answer `text` in a text syntax.
fn run_tool_calls(syntax: ToolSyntax, text: &str) -> Vec<(String, serde_json::Value)> {
    let response = llm::LLMResponse {
        content: vec![ContentBlock::new_text(text)],
        usage: llm::Usage::zero(),
        rate_limit_info: None,
        stop_reason: None,
    };
    let (requests, _) = crate::tool_dialects::dialect_for(syntax)
        .extract_requests(&response, 42, 0, &crate::tools::test_registry())
        .unwrap();
    requests
        .into_iter()
        .map(|request| (request.name, request.input))
        .collect()
}

/// Answers whose tool blocks the display and the execution parser once
/// read differently.
fn tool_block_samples(syntax: ToolSyntax) -> Vec<String> {
    match syntax {
        ToolSyntax::Xml => vec![
            format!(
                "<tool:update_plan>\n<param:entries>[]</param:entries>\n</tool:update_plan>\n{}",
                tool_block(syntax, true)
            ),
            format!("{}{}", tool_block(syntax, false), tool_block(syntax, true)),
        ],
        _ => vec![
            format!(
                "^^^update_plan\nentries: []\n^^^\n{}",
                tool_block(syntax, true)
            ),
            format!("{}{}", tool_block(syntax, false), tool_block(syntax, true)),
            "^^^write_file\nproject: p\npath: a.md\ncontent ---\nUse:\n^^^\nend\n--- content\n^^^\n"
                .to_string(),
            "^^^read_files  \nproject: p\npaths: [\na\n]\n^^^ \n".to_string(),
            "^^^write_file\nproject: p\npath: a\ncontent ---\n\n\nx\n--- content\n^^^\n".to_string(),
            "^^^write_file\nproject: p\npath: a\n  content ---\nx\n^^^\n--- content\n^^^\n"
                .to_string(),
        ],
    }
}

#[test]
fn the_tool_blocks_shown_are_the_tool_calls_that_run() {
    let hidden = hidden_tools();
    for syntax in [ToolSyntax::Xml, ToolSyntax::Caret] {
        for text in tool_block_samples(syntax) {
            let shown = shown_tool_calls(syntax, &text);
            let run = run_tool_calls(syntax, &text);
            let run_shown: Vec<_> = run.iter().filter(|(name, _)| !hidden(name)).collect();
            assert_eq!(
                shown.iter().map(|(name, _)| name).collect::<Vec<_>>(),
                run_shown.iter().map(|(name, _)| name).collect::<Vec<_>>(),
                "{syntax:?} {text:?}"
            );
            for ((_, params), (_, input)) in shown.iter().zip(&run_shown) {
                for (name, value) in input.as_object().unwrap() {
                    let Some(value) = value.as_str() else {
                        continue;
                    };
                    let shown_value = params.iter().find(|(shown, _)| shown == name);
                    assert_eq!(
                        shown_value.map(|(_, value)| value.as_str()),
                        Some(value),
                        "{syntax:?} {text:?}"
                    );
                }
            }
        }
    }
}
