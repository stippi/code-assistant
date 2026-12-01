# Tool Search (deferred tools)

Tools tagged `deferrable` (`tools_core::spec::capabilities::DEFERRABLE`) may
stay out of the model's context until the model looks for them. Today only
MCP tools carry the tag (`tools::mcp::MCP_TOOL_CAPABILITIES`), and only the
Anthropic client acts on it; every other provider sends them like any other
tool. The broader plan, including other providers and cache-neutral tool
toggles, is in [lazy-tool-loading-plan.md](lazy-tool-loading-plan.md).

## How it flows

1. `ToolRegistry` sets `AnnotatedToolDefinition::defer_loading` from the tag;
   `agent_core::types::to_tool_definition` carries it into
   `llm::ToolDefinition::defer_loading`.
2. `AnthropicClient` defers them when
   - the model supports tool search
     (`llm::tool_search::anthropic_model_supports_tool_search`: Claude
     Opus/Sonnet/Haiku 4.5 and later, Fable, Mythos; AI Core decides from the
     configured model id), and
   - the deferrable definitions are large enough to be worth it
     (`MIN_DEFERRED_BYTES`, about 4K tokens). The decision depends on the tool
     set alone, so it is the same for every request with the same tools.
3. The request then
   - marks those tools `"defer_loading": true` (all tools are still sent; the
     API keeps deferred ones out of the context and out of the cached prefix),
   - appends the API's `tool_search_tool_regex_20251119`,
   - puts the tools' cache breakpoint on the last tool that is *not*
     deferred (deferred tools may not carry one),
   - adds a system block after the system prompt naming the deferred tools,
     which takes over the system prompt's cache breakpoint.
4. The search runs on Anthropic's side within the same response, so it costs
   no extra round trip. Its `server_tool_use` and `tool_search_tool_result`
   blocks are kept as `ContentBlock::ServerToolUse` /
   `ContentBlock::ServerToolResult` and replayed unchanged; the API expands
   the tool references in the history, so a loaded tool stays loaded. The
   agent never executes these blocks, the UI does not show them, and other
   providers leave them out.
5. If the endpoint rejects tool search (HTTP 400 mentioning `defer_loading`,
   `tool_search` or `tool_reference`, e.g. a gateway), the client resends the
   request without it and does not try again for its lifetime.

## Cache behaviour

- Without deferrable tools, or below the threshold, requests are byte-for-byte
  what they were before.
- Switching tool search on changes the request once (new tool list), like any
  other change to the tool set; afterwards the prefix is stable.
- Loading a tool appends to the conversation; it never rewrites the prefix.
