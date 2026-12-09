# Tool Search (deferred tools)

Tools tagged `deferrable` (`tools_core::spec::capabilities::DEFERRABLE`) may
stay out of the model's context until the model looks for them. Today only
MCP tools carry the tag (`tools::mcp::MCP_TOOL_CAPABILITIES`). Deferring only
pays off when their definitions are large (`llm::tool_search::worth_deferring`,
about 4K tokens); below that every tool is sent as before.

When a run starts, `AgentRuntime::settle_tool_offer` decides how
(`agent_core::tool_loading::ToolLoading`):

- **Native**: the provider loads them itself (`LLMProvider::
  supports_tool_search`, today the Anthropic clients with native tool
  calling); see below.
- **Fallback**: every other provider, and the XML/Caret dialects; see
  [Fallback](#fallback).
- **Eager**: nothing worth deferring.

The decision depends only on the tool set and the provider, so it is the same
for every run of a conversation. The broader plan is in
[lazy-tool-loading-plan.md](lazy-tool-loading-plan.md).

## Native (Anthropic)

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

## Fallback

For providers without tool search the agent does the same work itself
(`agent_core::tool_loading`), keeping the prompt cache intact:

- Deferred tools are left out of the request's `tools`; the list stays the
  same for the whole conversation.
- The system prompt ends with a *Deferred tools* section naming them.
- `search_tools` (`select:<name>,<name>`, or keywords; `+word` must occur in
  the name) is answered by the loop. Its answer holds the loaded definitions
  (JSON Schema for native tool calling, the dialect's own documentation for
  XML/Caret) and is stored with the call (`ToolSearchOutput`), so a replay is
  byte-identical and the definitions sit in the history, appended, cached like
  any tool result.
- With native tool calling a tool missing from `tools` cannot be called
  directly, so the model uses `call_tool { name, arguments }`. The loop
  unwraps it in `prepare_invocation` into a call of the named tool under the
  same id: permissions, journal, execution and UI updates see the real tool;
  the model's `call_tool` stays in the history as it was made. Missing
  required arguments are answered with the tool's schema, so the model may
  call a tool straight from the name list.
- XML/Caret parse any registered tool, so loaded tools are called directly
  and `call_tool` is not offered.
- Both tools are registered by `register_default_tools`
  (`agent_core::tool_loading::register`) for the agent and sub-agent scopes,
  and offered only in the fallback.
