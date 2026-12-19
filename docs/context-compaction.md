# Context Compaction

When the conversation nears the model's context window, the agent asks the
model for a handoff and continues in a fresh context that starts from it.
The full history stays in the session and the UI; only the prompt sent to
the LLM is trimmed. The user-initiated siblings `/new` and `/handoff` are
described in `docs/handoff.md`.

## Trigger

- `CompactionPolicy` (`crates/agent_core/src/hooks.rs`) decides when and
  with which prompt. The domain implementation is `TokenRatioCompaction`
  (`crates/code_assistant_core/src/plugins/compaction.rs`): it compacts once
  the last assistant turn's usage (input + cache write + cache read +
  output) reaches 80% of the model's context limit
  (`ConfigurationSystem::context_limit`). That is the `context_token_limit`
  override if the user set one, otherwise the model's context window
  (catalog or provider listing) capped at a budget: 272k tokens for GPT
  models, which charge more for input beyond that, 300k for Opus and Fable,
  200k for all others. A model whose window is unknown gets its budget. A
  model the configuration does not know at all (playback, injected test
  providers) runs without compaction.
- It also compacts once the next request would carry 90% of the image
  limit (prompt plus queued messages). Some providers reject requests with
  more images than that, wherever they sit in the history (Azure OpenAI:
  10 or 50 depending on the model; Anthropic: 100).
  The limit is one setting for all models, `max_images_per_request` in
  `handoff.json` (*Settings → General*, default 50, 0 for none); images are
  only counted while one is set.
- A request rejected for its images anyway
  (`Exceeded maximum number of images (50) …`, `… maximum allowed: 10`) is
  classified by `DefaultRecovery` as `RecoveryAction::TooManyImages` and
  compacts. The handoff request keeps the oldest images up to the limit
  (the smaller of the setting and the number the error names; none when it
  names none) and leaves the newest out, so its prefix still hits the
  prompt cache. A second rejection in a row fails the turn.
- A model that takes no images at all does not compact:
  OpenAI's "image_url is only supported by certain models", OpenRouter's
  "No endpoints found that support image input", vLLM's "… is not a
  multimodal model" / "At most 0 image(s) …", Ollama's "… does not support
  image input" are `RecoveryAction::NoImageInput`. The same request goes
  again with "[Image omitted: this model does not take images]" in place of
  each image, and later images of the run (a screenshot, `view_images`, a
  queued attachment) are left out right away, compaction and handoff
  requests included. It is a projection of the request: the history keeps
  the images. The user sees a transient status saying the images were left
  out. A run remembers it only until it ends, so the next run tries images
  again (also after a switch to a model that takes them). Rejected again
  although the request carried no image, the turn fails with the
  provider's error.
- The check runs at the top of every loop iteration in
  `AgentRuntime::run_until_complete` (`crates/agent_core/src/runtime.rs`),
  **before** a pending user message is appended. A request that arrives
  while the context is full therefore follows the handoff instead of being
  folded into it.

## The compaction request

`request_handoff` sends the current prompt plus one user message holding
the compaction prompt
(`crates/code_assistant_core/resources/compaction_prompt.md`). The prompt
frames the task as a handoff to another instance: what the user asked for
and expects, progress and decisions, verified facts with file paths, next
steps, open questions. It forbids tool calls.

The request keeps the system prompt and the tool definitions unchanged.
Dropping the tools would change the cached prompt prefix (tools → system →
messages) and make the whole request a cache miss; a `tool_choice` change
would still invalidate the messages block. If the model answers with tool
calls instead of text anyway, the request is repeated once with a reminder
appended; a second failure fails the turn rather than storing an empty
summary. Only text blocks count as the handoff; thinking blocks are
ignored. A handoff the provider cut off at a token limit
(`LLMResponse::stop_reason`) fails the turn as well: storing the fragment
would replace the context with part of the handoff.

## Storage

The handoff text is appended as a user message flagged
`is_compaction_summary`. The policy may append an addendum
(`post_compaction_summary_addendum`), e.g. a reminder of the skills that
were loaded before compaction dropped their tool results. The UI receives
a `DisplayFragment::CompactionDivider` with the summary text and renders a
collapsible banner; the divider does not include the addendum.

## Prompt after compaction

`prompt_messages` builds the request from the last summary node onwards
and rewrites the summary node into the handoff message
(`crates/agent_core/src/runtime/handoff.rs`):

```
<handoff>
<preamble: a previous instance hit the context limit and wrote this;
 build on its work>

<user_messages>
<message index="1">…verbatim…</message>
…
</user_messages>

<summary>
…handoff text (plus addendum)…
</summary>
</handoff>
```

The user messages are collected from the whole active path before the
summary, so a second compaction still carries the messages from before the
first. Tool-result messages and earlier summaries are skipped (they share
the user role); images are dropped. The newest messages are kept within a
character budget, older ones are counted as omitted. Everything is one
text message, which avoids consecutive user turns that some providers
reject.

## Tests

- `crates/agent_core/src/runtime/handoff.rs` — rendering and message
  selection.
- `crates/agent_core/src/runtime/tests.rs` — prompt projection after one
  and two compactions.
- `crates/code_assistant_core/src/agent/tests.rs` — end-to-end: summary
  insertion, pending message ordering, retry on tool-call answers,
  failure without text, skill reminder addendum.
