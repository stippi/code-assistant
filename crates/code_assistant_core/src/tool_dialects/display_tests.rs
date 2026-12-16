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
