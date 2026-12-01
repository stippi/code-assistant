# Lazy Tool Loading (Tool Search) — Research & Plan

Status: proposal. Nothing here is implemented yet.

## Goal

Today every request carries the full JSON schema of every offered tool
(`AgentRunner::offered_tool_definitions` → `LLMRequest::tools`, or for text
dialects the tool section of the system prompt). With a few MCP servers that is
tens of thousands of tokens before the first message, and tool-selection
accuracy drops beyond ~30–50 tools.

Claude Code solves this by loading tools lazily: the model first sees only the
*names* of rarely used tools, and calls a `ToolSearch` tool (`select:a,b` or a
keyword query) to load full definitions when it needs them. This document
checks which of code-assistant's providers can do the same and proposes a
design that works for **all** providers — natively where the API supports it,
through a portable fallback everywhere else.

## How Claude Code does it (observed behaviour)

- Core tools are sent eagerly; MCP tools (and some rarely used built-ins) are
  *deferred*.
- The deferred tool **names** are announced in a message, and later
  connections/disconnections are announced as appended messages, so the cached
  prefix is never rewritten.
- A `ToolSearch` tool takes `select:Name1,Name2` (exact) or keywords
  (`+slack send` = name must contain "slack", rank by the rest) and returns the
  full definitions. From then on the tools are callable like any other.
- With the Anthropic API it uses the API's native mechanism (below); behind
  gateways/models without support it falls back to loading everything upfront.

## Provider landscape (as of 2026-12)

| API in code-assistant | Native lazy loading? | Mechanism |
|---|---|---|
| **Anthropic** (`anthropic.rs`, AI Core Anthropic path) | **Yes**, stable, no beta header. Opus 4.5+, Sonnet 4.5+, Haiku 4.5+ and all 5.x models; also Bedrock (InvokeModel), Vertex, Foundry | `defer_loading: true` on tools; server-side `tool_search_tool_regex_20251119` / `_bm25_` **or a custom client-side search tool returning `tool_reference` blocks in its `tool_result`** |
| **OpenAI Responses** (`openai_responses.rs`, `_ws.rs`) | **Yes**, gpt-5.4 and later | `{"type":"tool_search"}` (hosted) or `{"type":"tool_search","execution":"client",…}` → `tool_search_call` output item / `tool_search_output` input item carrying the loaded `tools`; `defer_loading` on functions, namespaces, MCP servers |
| **OpenAI Chat Completions** (`openai.rs`, also Groq, Cerebras, Mistral, Moonshot, Z.ai, Minimax) | No | — |
| **Gemini** (`vertex.rs`, uses `generateContent`) | Not on our endpoint. Google's "Tool Retrieval" (`tool_search` + `defer_loading`) is preview and **Interactions API only**, Gemini 3.6+ | — |
| **Ollama** | No | — |
| **OpenRouter** (`openrouter.rs`, Chat Completions) | Router-level emulation: `openrouter:tool_search` on Responses/Messages APIs; `deferred_tools` "portable" profile on Chat Completions | Could be delegated to, but our own fallback gives the same behaviour everywhere |

### Facts that shape the design

**Anthropic**
- All tools (including deferred ones) are still sent on every request; deferred
  ones are excluded from the model's context and from the cached prefix.
- A deferred tool that nothing has referenced yet is *outside the compared
  prefix*: adding one mid-conversation (e.g. an MCP server that connected late)
  does **not** invalidate the cache. Today `tool_offer.rs` has to wait for the
  cache TTL before changing the tool list; for deferred tools it would not.
- Custom search: our own tool returns
  `{"type":"tool_result","tool_use_id":…,"content":[{"type":"tool_reference","tool_name":"x"}]}`;
  the API expands references in the whole history, so loaded tools stay loaded
  across turns without re-searching.
- Constraints: at least one tool must be non-deferred; a deferred tool must not
  carry `cache_control` (400) — **our client currently puts `cache_control` on
  the last tool**, which must become "last non-deferred tool"; max 10 000
  deferred tools; `tool_reference` to an unknown tool is a 400.
- Works with strict mode, streaming and batches.

**OpenAI Responses**
- The model initially sees name + description of each deferred function (only
  the parameter schema is deferred); for namespaces/MCP servers only the
  namespace description. OpenAI recommends namespaces (one per MCP server would
  map naturally, < 10 functions each).
- Loaded tools are injected at the end of the context → cache preserved.
- Client mode: the model emits `tool_search_call {call_id, arguments}`; we
  answer with `tool_search_output {call_id, tools:[…full definitions…]}`.
  Because we run `store: false` and replay input items, both items must be
  persisted and replayed in place.
- Community reports of 500s in some combinations (deferred MCP rediscovery,
  mixing namespaced and top-level loads) → keep a kill switch.

## Design

### 1. Core concept (provider-independent)

**Tool loading policy** — new field on `ToolSpec` (Layer 1, `tools_core`):

```rust
pub enum ToolLoading { Eager, Deferred }
```

Decided per run by a policy in `code_assistant_core` rather than hard-coded:

- Built-in core tools (read/edit/write files, execute_command, search, plan…)
  stay `Eager`.
- MCP tools: `Deferred` when tool search is active (see config below).
- Built-in toolsets that are rarely used (browser, PR tools, session history,
  wakeups, monitors) are candidates for `Deferred`.
- If the deferrable set is small (e.g. below ~10 % of the context window or a
  token threshold), everything is sent eagerly — the search round trip is
  overhead below roughly 10K schema tokens.

**`search_tools` built-in tool** (always eager when anything is deferred):

- Input: `{ "query": "select:mcp__jira__search,mcp__jira__get" }` or keywords
  (`"+jira issue create"`), optional `max_results` (default 5).
- Search: exact select, then a small BM25/substring score over name,
  description, parameter names and parameter descriptions (same fields
  Anthropic and OpenAI search).
- Output: a provider-neutral result: the list of loaded tool names **plus**
  a text rendering of their definitions (used by fallbacks, see §3).
- If nothing matches, the result lists failed/needs-login MCP servers
  (`McpServerHealth`) — Claude Code does the same, it explains *why* a tool is
  missing.

**Deferred catalog announcement** — the model needs the names:

- At conversation start: a section in the system prompt (or first user turn)
  listing deferred tool names (and, for MCP, one line per server describing
  what it offers).
- Later changes (server connected, disconnected, toggled in the *Tools* menu)
  are announced as an appended message delta, never by re-rendering the
  prompt. This replaces the TTL wait in `tool_offer::settle_withheld` for
  deferred tools.

**Loaded set** — derived from the transcript (every `search_tools` result in
the history), so it survives persistence, session branching and app restarts
without new state. After context compaction the summarised results disappear
and the model simply searches again.

**Dispatch** — a call to a deferred tool that was never loaded is still
dispatched if its parameters validate (the registry has the tool); if they
don't, the error tells the model to load the schema with `search_tools` first.
Withdrawn tools keep answering with `ToolDisabled` as today.

### 2. LLM layer changes (`crates/llm`)

- `ToolDefinition` gains `defer_loading: bool`.
- `ToolResultContent` gains `tool_references: Vec<String>` next to `text` and
  `images`. Each provider decides how to render it; the text part is always
  present, so a session that switches model/provider mid-conversation still
  replays correctly (providers without native support just use the text).
- Capability: `ModelCapabilities` gets `tool_search: Option<ToolSearchSupport>`
  (`AnthropicReferences`, `OpenAiClientSearch`), filled from `catalog.json`
  plus fallback rules per API family (Anthropic: 4.5+ families; Responses:
  gpt-5.4+). `None` ⇒ portable fallback.
- A request-level switch so the agent knows which strategy the client will use
  (the agent must know whether deferred tools go into `tools` or not).

### 3. Strategies per provider

**A. Anthropic native** (Anthropic client, AI Core Anthropic path)
- Send every offered tool; deferred ones with `"defer_loading": true`.
- Put `cache_control` on the last *non-deferred* tool (keep deferred tools
  after eager ones; registry order is otherwise unchanged).
- Map `ToolResult.tool_references` → `tool_reference` content blocks.
- Use our client-side `search_tools`, not the server-side regex/BM25 tool: one
  search implementation for every provider, `select:` support, health info on
  misses, and no `server_tool_use`/`tool_search_tool_result` blocks to persist.
- On a 400 that says tool references/defer_loading aren't supported (gateways,
  older models), mark the model as unsupported for the session and fall back to
  strategy C — Claude Code does the same for deployments that reject it.

**B. OpenAI Responses native** (HTTP and WS clients)
- Declare `{"type":"tool_search","execution":"client", description, parameters}`
  in place of the `search_tools` function; deferred functions get
  `"defer_loading": true`.
- Converter: a `ToolUse` of `search_tools` ↔ `tool_search_call`; its
  `ToolResult` ↔ `tool_search_output` with the full definitions of
  `tool_references` (looked up in `request.tools`).
- Optional later: group each MCP server into a `namespace`.
- Kill switch in model config (JSON Merge Patch) because of reported API bugs.

**C. Portable fallback** (Chat Completions family, Gemini, Ollama, OpenRouter,
and any model without native support) — cache-safe and provider-agnostic:
- Deferred tools are **not** sent in `tools`.
- `search_tools` returns the full schemas as text in its tool result
  (append-only → prefix cache intact).
- One extra eager proxy tool `call_tool { name, arguments }`. The agent loop
  unwraps it into a regular `ToolRequest` for the named tool *before*
  permissions, UI rendering and persistence, so the rest of the system never
  sees the proxy.
- Trade-off: no constrained decoding of the arguments; we validate against the
  schema and return a precise error. (Alternative considered: appending loaded
  tools to `tools` — simpler, but every load busts the prompt cache on these
  providers because tools sit at the start of the prefix.)

**D. Text dialects (XML / Caret)** — work almost for free:
- The system prompt documents only eager tools plus the deferred name list.
- `search_tools` returns the loaded tools' documentation rendered by the
  dialect itself (`render_tool_section_for_prompt` for a subset).
- Parsers already resolve any registry tool, so the model can call it in
  dialect syntax right away; no proxy needed. Append-only, cache-safe.

### 4. Configuration

- `tools.json`: `tool_search: "auto" | "on" | "off"` (default `auto`; auto
  turns it on when the deferrable schemas exceed the threshold), exposed in
  *Settings → Tools*.
- `mcp-servers.json` / `.mcp.json`: per server `defer_loading: "auto" |
  "always" | "never"`, plus `always_load: [tool…]` for the few tools of a
  server the model should always see.
- Per-session override in the input row's *Tools* menu alongside the existing
  toggles.

### 5. UI

- `search_tools` gets a compact tool card ("Loaded 3 tools: …").
- The *Tools* menu marks deferred servers/tools.
- The proxy `call_tool` never appears; the unwrapped call renders like a
  direct call.

## Phases

0. **Measure.** Log the token size of tool definitions per request (with the
   user's real MCP setup) and the number of tools actually used per session.
   Decide the auto threshold from that data.
1. **Core + text dialects + portable fallback.** `ToolLoading`, policy,
   `search_tools`, deferred catalog announcement, loaded-set tracking,
   `call_tool` unwrapping, config. Works for every provider. Tests with
   `tools::test_registry()` and `MockLLMProvider`; dialect tests in
   `tool_dialects/tests.rs`.
2. **Anthropic native.** `defer_loading`, `tool_reference`, cache-breakpoint
   fix, capability gating, 400-fallback. Recording/playback test in
   `crates/llm/src/tests.rs`.
3. **OpenAI Responses native.** Client-mode tool search on HTTP + WS,
   persisted `tool_search_call`/`tool_search_output`, kill switch.
4. **Later / optional.** MCP servers as OpenAI namespaces; Gemini via the
   Interactions API once it leaves preview (needs a new client); delegate to
   OpenRouter's `deferred_tools` if it beats our fallback; defer built-in
   toolsets once the data from phase 0 justifies it.
5. **Docs.** `docs/tool-search.md` and an AGENTS.md section.

## Open questions

- Should sub-agents inherit the parent's loaded set or start empty? (Proposal:
  start empty; their registries are built separately.)
- Which built-in toolsets to defer by default — needs phase 0 data.
- How to treat `ToolAvailability` withdrawals of deferred tools on Anthropic:
  they can simply be dropped from the deferred set when never referenced
  (cache-safe), but must stay if referenced in the history (else the API 400s
  on the dangling `tool_reference`).
- Voice mode tools (`llm::realtime`) are out of scope.

## Sources

- Anthropic: [Tool search tool](https://platform.claude.com/docs/en/agents-and-tools/tool-use/tool-search-tool)
- OpenAI: [Tool search](https://developers.openai.com/api/docs/guides/tools-tool-search)
- Google: [Tool Retrieval in the Gemini API](https://blog.google/innovation-and-ai/technology/developers-tools/gemini-api-tool-retrieval/)
- OpenRouter: [Tool search](https://openrouter.ai/docs/guides/features/server-tools/tool-search.md)
