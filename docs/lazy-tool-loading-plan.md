# Lazy Tool Loading (Tool Search) — Research & Plan

Status: phases 1 (portable fallback, text dialects) and 2 (Anthropic native)
are implemented for MCP tools — see [tool-search.md](tool-search.md). OpenAI
Responses native support, deferred built-in toolsets and cache-neutral tool
toggles are still proposals.

## Goal

Today every request carries the full JSON schema of every offered tool
(`AgentRunner::offered_tool_definitions` → `LLMRequest::tools`, or for text
dialects the tool section of the system prompt). With a few MCP servers that is
tens of thousands of tokens before the first message, and tool-selection
accuracy drops beyond ~30–50 tools.

Claude Code loads tools lazily: the model first sees only the *names* of
rarely used tools and loads full definitions on demand. This plan brings that
to code-assistant for **all** providers, with one overriding requirement:
**it must be token-efficient including prompt caching** — saving schema tokens
is worthless if it causes extra cache writes or extra round trips over a large
context.

Secondary goal: use the same mechanism to make **activating/deactivating tools
mid-session** (Tools menu, MCP server connecting late) cache-neutral. Today
such a change alters the `tools` array, which sits at the very start of the
cached prefix, so the whole conversation is re-written to the cache.

## How Claude Code does it (observed behaviour)

- Core tools are sent eagerly; MCP tools (and some rarely used built-ins) are
  *deferred*.
- The deferred tool **names** are announced in a message; later
  connections/disconnections are announced as appended messages, so the cached
  prefix is never rewritten.
- A `ToolSearch` tool takes `select:Name1,Name2` (exact) or keywords
  (`+slack send`) and returns the full definitions. From then on the tools are
  callable like any other.
- With the Anthropic API it uses the API's native mechanism (below); behind
  gateways/models without support it falls back to loading everything upfront.

## Provider landscape (as of 2026-12)

| API in code-assistant | Native lazy loading? | Mechanism |
|---|---|---|
| **Anthropic** (`anthropic.rs`, AI Core Anthropic path) | **Yes**, stable, no beta header. Opus 4.5+, Sonnet 4.5+, Haiku 4.5+ and all 5.x models; also Bedrock (InvokeModel), Vertex, Foundry | `defer_loading: true` on tools; server-side `tool_search_tool_regex_20251119` / `_bm25_` (search runs **inside the same response**), or a custom client-side search returning `tool_reference` blocks in its `tool_result` |
| **OpenAI Responses** (`openai_responses.rs`, `_ws.rs`) | **Yes**, gpt-5.4 and later | `{"type":"tool_search"}` hosted (same response) or `execution: "client"` (`tool_search_call` → `tool_search_output` carrying the loaded `tools`); `defer_loading` on functions, namespaces, MCP servers |
| **OpenAI Chat Completions** (`openai.rs`, also Groq, Cerebras, Mistral, Moonshot, Z.ai, Minimax) | No | — |
| **Gemini** (`vertex.rs`, `generateContent`) | Not on our endpoint. Google's "Tool Retrieval" is preview and **Interactions API only**, Gemini 3.6+ | — |
| **Ollama** | No | — |
| **OpenRouter** (`openrouter.rs`, Chat Completions) | Router-level emulation (`openrouter:tool_search`, `deferred_tools` "portable" profile) | Possible delegate; our own fallback gives the same behaviour everywhere |

### Facts that shape the design

**Anthropic**
- All tools, deferred ones included, are still sent on every request, but the
  API excludes deferred tools from the model's context **and from the cached
  prefix**. Adding a deferred tool nothing has referenced yet does not change
  the prefix → cache-safe.
- A loaded tool's definition is expanded *inline at the position of its
  `tool_reference`* — i.e. appended, cached like any other history.
- Server-side search: `server_tool_use` + `tool_search_tool_result` blocks in
  the assistant message; search, expansion and the actual tool call happen in
  **one API call** — no extra round trip. Both blocks must be replayed
  unchanged.
- Constraints: ≥ 1 non-deferred tool; a deferred tool must not carry
  `cache_control` (400) — **our client currently puts `cache_control` on the
  last tool**; max 10 000 deferred tools; a `tool_reference` to a tool missing
  from `tools` is a 400.
- Beta (`mid-conversation-tool-changes-2026-07-01` / `inline-tools-2026-09-15`,
  Opus 4.8+, Opus 5/5.5, Fable/Mythos, Sonnet 5.5, Haiku 5.5 — not Sonnet 5,
  not Foundry): `tool_addition` / `tool_removal` blocks in an appended
  `role: "system"` message surface or withdraw a deferred tool **without a
  search and without touching the prefix**.

**OpenAI Responses**
- The model sees name + description of each deferred function at the start of
  the request (only the parameter schema is deferred); for namespaces/MCP
  servers only the namespace description. Loaded tools are injected later in
  the context → cache preserved.
- Hosted mode searches within the same response; client mode costs a round
  trip. With `store: false` we replay input items, so search items must be
  persisted and replayed in place.
- Community reports of 500s in some combinations → keep a kill switch.

## Token & cache economics

Notation: `S` = schema tokens of the deferrable tools, `K` = tokens of the
deferred catalog (names, ~10–25 tokens per tool), `C` = conversation size at
some point, `N` = requests in a session. Prices relative to base input
(Anthropic: cache read 0.1×, 5-min cache write 1.25×; OpenAI similar reads,
writes not surcharged).

| Event | All tools eager (today) | Deferred |
|---|---|---|
| Every request | 0.1·S (cache read) | 0.1·K |
| Every cache write (first request, TTL expiry, any prefix change) | 1.25·S on top | 1.25·K on top |
| Loading a tool | — | its schema once, appended, cached afterwards |
| Search via **server-side** tool (Anthropic, OpenAI hosted) | — | ≈ 0 extra (same response) |
| Search via **client-side** tool | — | one extra request ≈ 0.1·C + latency |
| Tool switched on/off mid-session | **≈ 1.25·C** (whole prefix rewritten) | ≈ size of an appended notice |
| Context window | S occupied for the whole session → earlier compaction | only K + loaded schemas |

Consequences that drive the design:

1. **Prefer server-side search where available.** A client-side search costs a
   full cached-context read per search; at C = 100K that is ~10K
   token-equivalents, far more than most schemas it saves. Server-side search
   is essentially free.
2. **Never move a tool in or out of the eager set mid-conversation.** The
   eager/deferred split and the catalog are frozen with the conversation
   (§ Freezing). Changes travel as appended messages.
3. **Keep the frequently used tools eager.** Every tool the model needs in
   most sessions costs a search; better to pay 0.1·s per request.
4. **Never "append loaded tools to `tools`"** on providers without native
   support: every load would cost ≈ 1.25·C instead of saving anything.
5. Deferral only pays off above a threshold — roughly ≥ 10K deferrable schema
   tokens (both Anthropic and our own estimate above agree). Below it, send
   everything eagerly.

## Design

### 1. Core concept (provider-independent)

**Tool loading policy** — new field on `ToolSpec` (Layer 1, `tools_core`):

```rust
pub enum ToolLoading { Eager, Deferred }
```

Decided by a policy in `code_assistant_core`:

- Built-in core tools (read/edit/write files, execute_command, search,
  plan…) stay `Eager`.
- MCP tools: `Deferred` when tool search is active, except an optional
  per-server `always_load` list.
- Rarely used built-in toolsets (browser, PR tools, session history, wakeups,
  monitors) are candidates — decided from phase-0 data.
- `auto`: defer only when the deferrable schemas exceed the threshold.

**Freezing** — the split, the deferred set and the catalog text are decided
when a conversation starts and stored with it (like `withheld_tools` today).
They are re-decided only at boundaries where the cache is cold anyway: a new
session, after compaction, or when the last request is older than the cache
TTL — exactly the condition `tool_offer::settle_withheld` already computes.
At such a boundary, accumulated deltas are folded back into the prompt.

**Deferred catalog** — the names the model can load:

- Rendered once at conversation start (end of the system prompt or start of
  the first user turn), as compact as possible: names grouped per MCP server
  with one line describing the server. A `catalog: "names" | "servers"`
  option allows only server lines for very large setups (the model then finds
  tools by search).
- Later changes are appended as a short notice message ("now available:
  …", "no longer available: …", "server x failed: …") — never re-rendered.

**Search** — one logical operation, two transports:

- *Server-side* where the provider has it (Anthropic regex tool, OpenAI
  hosted). Since the model knows the exact names, a regex like
  `^mcp__jira__(search|get)$` is an exact select.
- *Client-side* `search_tools` built-in (fallback providers, text dialects):
  `select:a,b` or keywords, `max_results` (default 5), BM25/substring scoring
  over name, description, parameter names/descriptions. On no match it lists
  failed / needs-login MCP servers (`McpServerHealth`).

**Loaded set** — derived from the transcript (search results and tool
references in the history), so it survives persistence, branching and app
restarts without new state. After compaction the summarised loads disappear;
the model loads again when needed.

**Dispatch** — a call of a deferred tool that was never loaded is still
dispatched if its parameters validate (the registry has the tool). If they
don't, the error includes the schema — so the error *is* the search, and no
separate round trip is needed in the common case. Withdrawn tools keep
answering with `ToolDisabled`.

### 2. LLM layer changes (`crates/llm`)

- `ToolDefinition` gains `defer_loading: bool`.
- `LLMRequest` gains `tool_search: Option<ToolSearchMode>` (server-side /
  client references / none) chosen by the agent from the model capability.
- `ToolResultContent` gains `tool_references: Vec<String>` next to `text` and
  `images`; the text part is always present, so a session that switches
  provider mid-conversation still replays (providers without native support
  use the text).
- New opaque `ContentBlock` variants to persist and replay provider search
  items unchanged (Anthropic `server_tool_use` + `tool_search_tool_result`,
  OpenAI search items). Other providers render them as short text
  ("loaded tools: a, b") or drop them.
- `ModelCapabilities` gets `tool_search: Option<ToolSearchSupport>` from
  `catalog.json` plus API-family fallback rules.

### 3. Strategies per provider

**A. Anthropic native** (Anthropic client, AI Core Anthropic path)
- Send all offered tools; deferred ones with `"defer_loading": true`, eager
  tools first in registry order, then deferred tools, then the server-side
  `tool_search_tool_regex_20251119`.
- `cache_control` moves to the last **non-deferred** tool.
- Persist/replay `server_tool_use` and `tool_search_tool_result` blocks.
- On a 400 that rejects tool search / `defer_loading` (gateways, older
  models): mark the model as unsupported, fall back to strategy C — Claude
  Code does the same for deployments that reject it.

**B. OpenAI Responses native** (HTTP and WS)
- `{"type":"tool_search"}` hosted; deferred functions with
  `"defer_loading": true`; later optionally one `namespace` per MCP server.
- Persist/replay the search items in place (we run `store: false`).
- To verify in phase 3: exact item shapes in hosted + stateless mode; whether
  hosted and client mode can be mixed (needed for mid-session activation, §4).
- Kill switch in the model config (JSON Merge Patch).

**C. Portable fallback** (Chat Completions family, Gemini, Ollama, OpenRouter,
any model without native support)
- Deferred tools are **not** in `tools`; the `tools` array stays fixed for the
  whole conversation.
- `search_tools` returns the full schemas as text (appended → cache-safe).
- One eager proxy tool `call_tool { name, arguments }`. The agent loop
  unwraps it into a regular `ToolRequest` for the named tool *before*
  permissions, UI rendering and persistence. Because a validation error
  returns the schema, the model may call a tool straight from the catalog and
  only pays a round trip when it guessed wrong.
- Trade-off: no constrained decoding of the arguments; we validate and return
  precise errors.

**D. Text dialects (XML / Caret)**
- The system prompt documents only eager tools plus the catalog.
- `search_tools` returns the loaded tools' documentation rendered by the
  dialect (`render_tool_section_for_prompt` for a subset); parsers already
  resolve any registry tool, so no proxy is needed. Append-only.

### 4. Activating tools later (secondary goal)

Same principle: the start of the prompt never changes mid-conversation; the
change travels as an appended notice, and the tool becomes reachable the way
deferred tools are.

| Change | Anthropic | OpenAI Responses | Fallback / text dialects |
|---|---|---|---|
| Tool/server switched **on** or connects late | Add it to `tools` as deferred (cache-safe while unreferenced) + notice; with the beta, a `tool_addition` loads it directly without a search | Not in `tools` (deferred entries are visible at the start → changing them breaks the cache); reachable via client-mode search output or `call_tool` (verify) | Notice only; reachable via `search_tools` / `call_tool` |
| Tool/server switched **off** | Unreferenced: drop from `tools` (cache-safe). Referenced: keep the definition (else 400), notice + `ToolDisabled`; with the beta, `tool_removal` | Keep, notice + `ToolDisabled` | Notice + `ToolDisabled` |

- This applies even to tools that would be *eager* at session start: a tool
  switched on mid-session is treated as deferred for the rest of this
  conversation; at the next cold-cache boundary (§ Freezing) it moves to its
  normal place.
- It replaces today's "effective from the next agent run" behaviour of the
  Tools menu and MCP server toggles, and lets `tool_offer.rs` apply additions
  immediately instead of waiting for the cache TTL. Withdrawals keep the
  existing lazy logic for eager tools.
- Works even when tool search is otherwise off (small tool sets): only
  late-activated tools take the deferred path.

### 5. Configuration

- `tools.json`: `tool_search: "auto" | "on" | "off"` (default `auto`),
  `catalog: "names" | "servers"`, exposed in *Settings → Tools*.
- `mcp-servers.json` / `.mcp.json`: per server `defer_loading: "auto" |
  "always" | "never"`, `always_load: [tool…]`.
- Per-session override in the input row's *Tools* menu.

### 6. UI

- Search (server- or client-side) gets a compact card ("Loaded 3 tools: …").
- The *Tools* menu marks deferred servers/tools; toggles apply immediately.
- `call_tool` never appears; the unwrapped call renders like a direct call.

## Phases

0. **Measure.** Log per request: schema tokens, `cache_read` / `cache_write`
   tokens (already in `Usage`), tools actually called per session, and how
   often toggles cause cache writes. Fix the `auto` threshold and the eager
   set from this data. The same metrics later prove the savings.
1. **Core + fallback + text dialects.** `ToolLoading`, policy, freezing,
   catalog + notices, `search_tools`, loaded-set tracking, `call_tool`
   unwrapping, config. Works for every provider. Tests with
   `tools::test_registry()` and `MockLLMProvider` (including the invariant "the
   request prefix is byte-identical across a toggle"); dialect tests in
   `tool_dialects/tests.rs`.
2. **Anthropic native.** `defer_loading`, server-side regex search, opaque
   block persistence, cache-breakpoint fix, capability gating, 400-fallback,
   cache-safe activation; optionally `tool_addition`/`tool_removal` behind the
   beta. Recording/playback test in `crates/llm/src/tests.rs`.
3. **OpenAI Responses native.** Hosted search on HTTP + WS, persisted search
   items, activation path, kill switch.
4. **Later / optional.** MCP servers as OpenAI namespaces; Gemini via the
   Interactions API once out of preview (new client); adaptive eager set
   (tools used often in a project become eager for its *new* sessions).
5. **Docs.** `docs/tool-search.md` and an AGENTS.md section.

## Open questions

- Sub-agents: inherit the parent's loaded set or start empty? (Proposal:
  start empty; their registries and caches are separate anyway.)
- Which built-in toolsets to defer by default — phase-0 data.
- Is a top-level `tool_reference` (outside a `tool_result`) accepted on
  Anthropic GA? If yes, activation could load a tool without the beta.
- Voice mode tools (`llm::realtime`) are out of scope.

## Sources

- Anthropic: [Tool search tool](https://platform.claude.com/docs/en/agents-and-tools/tool-use/tool-search-tool)
- OpenAI: [Tool search](https://developers.openai.com/api/docs/guides/tools-tool-search)
- Google: [Tool Retrieval in the Gemini API](https://blog.google/innovation-and-ai/technology/developers-tools/gemini-api-tool-retrieval/)
- OpenRouter: [Tool search](https://openrouter.ai/docs/guides/features/server-tools/tool-search.md)
