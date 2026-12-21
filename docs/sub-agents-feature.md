# Sub-agents feature (`spawn_agent` tool)

## Implementation Status

### Completed
- [x] `SubAgentRunner` trait and `DefaultSubAgentRunner` implementation (`sub_agent.rs`)
- [x] `SubAgentCancellationRegistry` for managing cancellation tokens
- [x] `SubAgentUiAdapter` for streaming progress to parent tool block
- [x] `ToolScope::SubAgentReadOnly` and `ToolScope::SubAgentDefault` variants
- [x] Tool scope updates for read-only tools (search_files, read_files, glob_files, list_files, web_fetch, web_search, perplexity_ask)
- [x] `spawn_agent` tool implementation (`spawn_agent.rs`)
- [x] Tool registration in `mod.rs` and `registry.rs`
- [x] Session manager wiring of `DefaultSubAgentRunner` with UI and permission handler
- [x] Added required `Agent` methods: `set_tool_scope`, `set_session_model_config`, `set_session_identity`, `message_history`
- [x] File reference enforcement with retry logic (up to 2 retries)

### Completed (phase 2)
- [x] **Terminal UI rendering**: Update terminal tool block to show streaming sub-agent activity
  - Added output rendering in `ToolWidget` with color coding for activity lines
  - Updated height calculation to account for multi-line output
- [x] **Parallel execution**: Update `manage_tool_execution()` to run multiple `spawn_agent` calls concurrently
  - Multiple `spawn_agent` read-only tools now run in parallel using `futures::join_all`
  - Results are collected in deterministic order matching original tool request ordering
  - Only `read_only` mode spawn_agents are parallelized for safety

### Completed (phase 3)
- [x] **Integration tests**: Added tests in `tests/sub_agent_tests.rs`:
  - `test_spawn_agent_output_render` - output rendering for success/cancel/error
  - `test_spawn_agent_input_parsing` - input parsing with defaults
  - `test_cancellation_registry` - cancellation registration and triggering
  - `test_mock_sub_agent_runner` - basic mock runner execution
  - `test_parallel_sub_agent_execution` - verifies concurrent execution
  - `test_tool_scope_for_sub_agent` - verifies tool availability per scope
  - `test_can_run_in_parallel_logic` - parallel execution eligibility logic



### Completed (phase 4)
- [x] **Structured output format**: Sub-agent activity is now captured as structured JSON
  - Added `SubAgentOutput`, `SubAgentToolCall`, `SubAgentToolStatus` types in `sub_agent.rs`
  - JSON format is persisted with the session and can be restored/re-rendered
  - Format: `{"tools": [{"name": "read_files", "status": "success", "message": null}], "cancelled": null, "error": null}`
- [x] **SubAgentUiAdapter refactored**: Emits structured JSON instead of markdown
  - Tracks current tool state and updates status properly
  - Handles cancellation and error states
- [x] **GPUI rendering**: Custom tool output renderer for sub-agent progress display
  - Added `ToolOutputRendererRegistry` pattern (similar to `ParameterRendererRegistry`)
  - Implemented `SpawnAgentOutputRenderer` that parses JSON sub-agent output
  - Renders sub-tool calls in compact Zed-like style with icons and status colors
  - Falls back to plain text rendering for backwards compatibility
  - Located in `crates/code_assistant/src/ui/gpui/tool_output_renderers.rs`
- [x] **Terminal UI rendering**: Updated to parse JSON format
  - Renders sub-tool calls with status symbols and colors
  - Falls back to plain text for backwards compatibility
- [x] **ACP mode support**: Sub-agent activity streams through existing tool output mechanisms
  - Added `spawn_agent` icon mapping in `file_icons.rs` (uses `rerun.svg`)
  - JSON output flows as `ToolCallUpdate` content for display in Zed's ACP panel


### Completed (phase 5)
- [x] **UI integration for cancellation**: Cancel button per running `spawn_agent` block
  - Added `CancelSubAgent` event to `UiEvent` enum (`ui_events.rs`)
  - Added `CancelSubAgent` backend event and handler (`backend.rs`)
  - Added `sub_agent_cancellation_registry` field to `SessionInstance` for tracking active registries
  - Added `cancel_sub_agent` method to `SessionManager` to trigger cancellation
  - Added cancel button in `SpawnAgentOutputRenderer` that appears during active sub-agent execution
  - Button triggers `CancelSubAgent` event which flows through backend to the registry

### Completed (phase 6)
- [x] **ACP spawn_agent markdown rendering**: Convert SubAgentOutput JSON to markdown for Zed display
  - Added `render_sub_agent_output_as_markdown()` helper function in `acp/ui.rs`
  - Renders tool calls with status symbols (⟳/✓/✗), activity state, errors, and final response
  - Falls back to raw output if JSON parsing fails
  - Located in `build_content()` method, triggered when tool_name is "spawn_agent"

### Completed (phase 7: one kind of sub-agent, background runs, transcripts)
- [x] **One kind of sub-agent**: the `read_only` / `default` mode split is gone (`SubAgentMode`,
  `ToolScope::SubAgentReadOnly`). Every sub-agent gets the sub-agent scopes, which include the
  editing tools and the session's MCP tools. An old `mode` field in stored input is ignored.
- [x] **Parallel writing**: every `spawn_agent` call of a turn runs concurrently
  (`SpawnAgentParallelPolicy`). The main agent chooses where each one works with `workspace`
  (`SubAgentWorkspace`); which tools write cannot be told in general (MCP tools), so it is a
  choice per call, not derived from the tools.
  - `shared` (default): in the parent's tree. Every agent remembers the version of each file it
    last read or wrote (`tools::seen_files::SeenFiles`; the main agent's lives on the session
    instance and survives across runs, each sub-agent has its own). A change through the file
    tools (`edit`, `replace_in_file`, `write_file`, `delete_files`) to a file that differs from
    that version fails with a message to read it again, so no agent writes over changes it never
    saw, whether another agent, a command or the user made them. Files an agent never saw it may
    change. Check, change, format-on-save and read-back happen under the path's lock
    (`fs_explorer::locks`), as one step; writes replace files atomically. Commands are not
    guarded.
  - `copy`: in a git project, a worktree on a branch of its own, started from a snapshot of the
    parent's tree (uncommitted and untracked work included, `git::isolation`) and filled with a
    copy-on-write clone of everything in it, build outputs, installed dependencies and local
    configuration included (`agent/sub_agent/clone_tree.rs`), so it builds and tests without a
    setup step and without waiting for the parent's builds. `.git` is not copied: the worktree
    shares the parent's repository, so its branch is visible there. Worktrees nested in the
    project are left out. Where the file system cannot clone files (anything but APFS, btrfs or
    XFS), the worktree is a checkout of the snapshot.
  - `checkout`: the same worktree, but always a checkout of the snapshot, without ignored files.
  - Nothing flows back into the parent's tree by itself (`agent/sub_agent/workspace.rs`). When
    the sub-agent ends (finished, failed or cancelled), what it changed is committed to its
    branch and the worktree is removed; the result names the branch, the changed files and the
    commands to review the changes, apply them (`git diff --binary <base> <branch> | git apply`)
    and delete the branch. Without changes the branch goes too. Changes to ignored files go
    with the worktree.
  - Removing a worktree moves its files into `.worktrees/<repo>/.trash` first and deletes them
    in the background: deleting a copy of this repository with its `target/` (about 200,000
    files) takes half a minute, cloning it about three seconds.
  - Each worktree is locked (`git worktree lock`) with the id of the process running it and
    its base commit. Creating a workspace removes those of processes that are gone, keeping
    their changes on their branches, and deletes trash such processes left.
  - Asked for a worktree outside git, a sub-agent works in the parent's tree and the result
    says so.
- [x] **Background sub-agents**: `background: true` returns right away; the answer arrives
  later as a user message `[sub-agent #N] finished: …` (or `failed` / `cancelled`), which starts
  a turn when the session is idle and is queued otherwise (`SubAgentSink`,
  `SessionService::deliver_sub_agent_result`). Background agents end with the session.
  ACP starts turns only on the client's prompt and has no sink, so there `spawn_agent` is
  offered without `background` (`ForegroundSpawnAgentTool`, `FrontendTools::prompt_driven`).
- [x] **Running sub-agents view**: `UiEvent::UpdateRunningSubAgents` lists the running agents
  (`#id`, title, activity, elapsed). GPUI shows them in a panel above the input, outside the
  scrolling conversation, with Open and Cancel (`main_screen/agents_panel.rs`); in the
  conversation a `spawn_agent` call is one collapsed line, "Sub-agent · <task> running /
  finished / failed", expanding to its answer and a link to its transcript
  (`tool_cards/sub_agent_line.rs`). The terminal UI shows status lines and the
  `/agents [cancel <id>|cancel all|open <id>|back]` command. A finished background agent
  stays listed with "Result queued" (`RunningSubAgentInfo::result_queued_at`, its time
  stopped, nothing to cancel) until its result reaches the session's history: at once when it
  starts a turn, otherwise when the running agent takes it from the notification queue (the
  session's publisher sees the delivered `[sub-agent #N]` message).
- [x] **Transcripts**: each sub-agent's conversation is stored as a read-only session
  `<parent>/sub-agents/<N>`, left out of the session listings and openable from both UIs. In
  GPUI the input of an opened transcript is locked: no typing, sending, pasting, and its
  selectors and buttons take no clicks. Its browser panel shows the sub-agent's browsers
  while it runs.

### Completed (phase 8: choosing model and effort)
- [x] **Model per sub-agent**: `spawn_agent` takes an optional `model`; without it a sub-agent
  runs with the parent's model, as before. The name is resolved against the offered models
  (`model-selection.json`) by key, display name or model ID, case ignored
  (`tools::impls::list_models::resolve_model`); an unknown or ambiguous name fails the call
  with the way on. A sub-agent on another model edits with that model's edit format, since its
  history is its own; its transcript records the model it ran with.
- [x] **Effort per sub-agent**: `spawn_agent` takes an optional `effort`; without it the
  parent's effort carries over, also to another model. A model without the level runs at its
  closest one, as on a model switch (`SubAgentOptions`, `DefaultSubAgentRunner::child_model`).
- [x] The tool description tells the agent to pass `model` or `effort` only when the user asked
  for a particular one.
- [x] **`list_models`**: lists the offered models with key, name, context window and effort
  levels, marking the caller's model (`SubAgentRunner::default_model`). Offered where
  `spawn_agent` is (not to sub-agents) and in the `sub_agents` tool group.
- [x] GPUI: the `spawn_agent` line's tag shows the chosen model next to the id
  (`#3 · claude-haiku-4-5`).

### Pending
- [ ] **Steering input**: send messages into a running sub-agent from its transcript
- [ ] **Permission attribution**: Show permission requests as originating from sub-agent context (inline or popover)

### Notes
- The `sub_agent_cancellation_registry` field in `ToolContext` is reserved for future tool implementations that may need to cancel sub-agents programmatically.

---

## Goal

Add a new tool, `spawn_agent`, that launches a sub-agent to execute a task with **isolated context/history**, returning only the **final output** back to the main agent as the tool result.

The primary motivation is **context window management**: the sub-agent can perform repetitive/exploratory work without polluting the main agent’s conversation history. Additionally, sub-agent progress should be visible in the UI **inside the `spawn_agent` tool block**, and multiple sub-agents should be able to run **concurrently**.

## UX requirements (what the user sees)

### During execution
- The main chat history shows a single tool call: `spawn_agent`.
- While the sub-agent runs, the tool block output is continuously updated with a reduced view of sub-agent activity, such as:
  - progress lines (e.g. “Searching…”, “Reading file…”) and/or
  - a compact list of the sub-agent’s tool calls.

This output is **UI-only** and should not be appended to the main agent’s message history. However, when persisting the `span_agent` tool execution, it allows for re-creating the custom tool output UI.

### Completion
- When the sub-agent completes, the `spawn_agent` tool block gets its final output.
- The tool result handed back into the main agent context is **only** the sub-agent’s final answer (or a cancellation message).

### Parallel sub-agents
- If the main agent requests multiple `spawn_agent` tool calls in a single response, they should run **truly concurrently**.
- Since phase 7 every sub-agent may write; the main agent decides per call whether it works in
  the shared tree or in a worktree of its own (`workspace`).

### Cancellation
- Users can cancel a specific running sub-agent.
- The main agent sees a deterministic result: e.g. `"Sub-agent cancelled by user."`

### Permissions
- Sub-agents may use permission-gated tools.
- Permission requests should be attributed to the sub-agent (and ideally shown inline in the tool block, or as a popover anchored to it).

## Tool API

### Tool name
- `spawn_agent`

### Parameters
Keep parameters intentionally small:

- `instructions: string` (required)
- `require_file_references: bool` (optional, default `false`)
  - If true, the implementation appends a static instruction suffix telling the sub-agent to include exact file references with line ranges.
- `background: bool` (optional, default `false`, not offered under ACP): return right away, the answer arrives later.
- `workspace: "shared" | "copy" | "checkout"` (optional, default `shared`): see phase 7.
- `model: string` (optional, default: the parent's model): a key from `list_models`; see phase 8.
- `effort: "off" | "minimal" | "low" | "medium" | "high" | "xhigh" | "max"` (optional, default:
  the parent's effort); see phase 8.
- The original `mode: "read_only" | "default"` is gone (phase 7).

### Tool result returned to main agent
- For the main agent, the tool result content is the **final answer string**.
- If cancelled: return a cancellation string.
- Optional future extension: structured output (locations list), but not required for v1.

## File references (current code points likely to change)

The following files were identified during planning as the key implementation points:

### Tool registration & implementation
- `crates/code_assistant/src/tools/core/registry.rs`
  - Add registration for the new `spawn_agent` tool in `register_default_tools()`.
- `crates/code_assistant/src/tools/impls/mod.rs`
  - Add `pub mod spawn_agent;` and re-export `SpawnAgentTool`.
- New file: `crates/code_assistant/src/tools/impls/spawn_agent.rs`
  - Implement tool schema, invoke sub-agent runner, stream progress updates, and produce final tool output.

### Tool context / runtime plumbing
- `crates/code_assistant/src/tools/core/tool.rs`
  - Extend `ToolContext` to include a sub-agent spawning capability (e.g. `sub_agent_runner` or `agent_factory`).

### Agent loop changes (parallel tool execution)
- `crates/code_assistant/src/agent/runner.rs`
  - `manage_tool_execution()` currently executes tool requests sequentially.
  - Update it to run multiple `spawn_agent` tool calls concurrently (likely using `tokio::spawn` + join), while preserving deterministic ordering of tool-result blocks.
  - Add cancellation wiring hooks (tool-level cancellation signal).

### Session/UI integration (where agent is created)
- `crates/code_assistant/src/session/manager.rs`
  - This is where the main `AgentComponents` are built and the agent task is spawned.
  - Likely place to wire in factories/services needed by `spawn_agent` (e.g. LLM provider factory) and/or cancellation routing.

### Tool scopes
- `crates/code_assistant/src/tools/core/spec.rs`
  - Add new `ToolScope` variants:
    - `SubAgentReadOnly`
    - `SubAgentDefault`
- Tool implementations under `crates/code_assistant/src/tools/impls/*.rs`
  - Update each tool’s `ToolSpec.supported_scopes` to include/exclude the new sub-agent scopes.
  - Ensure edit/write/delete tools do **not** include `SubAgentReadOnly`.
  - The new `spawn_agent` tool includes neither scope, to prevent nesting agents.

### Permissions
- `crates/code_assistant/src/permissions/*` (exact files depend on current mediator implementation)
  - Ensure permission requests can be attributed to a sub-agent execution (ideally include parent tool id or sub-agent id in metadata).

### UI rendering for streaming sub-agent activity
- GPUI tool widget rendering:
  - `crates/code_assistant/src/ui/gpui/*` (tool widget / tool output renderer)
  - `crates/code_assistant/src/ui/terminal/tool_widget.rs` (terminal UI tool block rendering)

(Exact UI files depend on how tool outputs are currently rendered and updated; the runtime emits `UiEvent::UpdateToolStatus` in `crates/code_assistant/src/agent/runner.rs`.)

## Implementation approach

### 1) Add a sub-agent runner abstraction

Create an internal service (name flexible):
- `SubAgentRunner` (trait) or `AgentSpawner`

Responsibilities:
- Construct an in-process nested `Agent` configured for sub-agent operation.
- Ensure sub-agent state is isolated (no persistence into parent session).
- Provide a UI adapter that streams sub-agent activity into the parent `spawn_agent` tool block.
- Support cancellation via a per-sub-agent cancellation token.

### 2) LLM provider creation

Avoid requiring `LLMProvider: Clone`.

Implement a small factory interface used by the sub-agent runner:
- `LlmProviderFactory::create(model_name) -> Box<dyn LLMProvider>`

Use existing model configuration and construction:
- `crates/llm/src/factory.rs` provides `create_llm_client_from_model(...)`.

### 3) Tool scopes for sub-agent read-only mode (replaced in phase 7)

Add a new tool scope:
- `ToolScope::SubAgentReadOnly`

Update tools:
- Read/search/list/glob: include `SubAgentReadOnly`.
- Write/edit/delete/replace: exclude `SubAgentReadOnly`.

The sub-agent runner selects `tool_scope` based on `mode`.

### 4) `spawn_agent` tool implementation

In `crates/code_assistant/src/tools/impls/spawn_agent.rs`:

- Parse input parameters.
- Build final sub-agent instructions:
  - Always include `instructions`.
  - If `require_file_references`, append a fixed instruction block requesting references with line ranges.
- Ask runner to spawn sub-agent with:
  - chosen scope (`SubAgentReadOnly` for read-only mode),
  - cancellation token,
  - UI adapter target = the current tool id.
- Stream sub-agent activity into tool output.
- Return the final answer as the tool result content.

### 5) File reference enforcement (without rerunning)

If `require_file_references=true`:

- After sub-agent produces a candidate final answer, validate the presence of file references with line ranges.
- If missing, ask the *same* sub-agent to revise by appending a corrective user message.
- Bound number of retries (e.g. 2).
- If still missing, return a failure (or return best-effort answer with a warning — final behavior TBD).

This avoids rerunning from scratch and avoids involving the main agent in “please try again” loops.

### 6) Parallel execution of multiple `spawn_agent` tool calls

Update `Agent::manage_tool_execution()` (`crates/code_assistant/src/agent/runner.rs`):

- When tool requests include multiple `spawn_agent` calls, execute them concurrently.
- Keep deterministic ordering for the tool result blocks appended to the message history (match original tool request ordering).
- v1 ran only read-only sub-agents concurrently; since phase 7 all of them run concurrently.

### 7) Cancellation

- Each `spawn_agent` execution registers a cancellation handle keyed by the tool call id.
- UI exposes cancel control per running `spawn_agent` block.
- On cancellation:
  - cancel the sub-agent LLM request/tool loop,
  - mark tool status as cancelled,
  - return tool result text: `"Sub-agent cancelled by user."`

### 8) Permissions

- Sub-agent tool invocations may require permission.
- Ensure permission requests can be shown as originating from the sub-agent context.
- UX: inline within the tool block or popover.

## Testing plan

### Unit tests
- `spawn_agent` input validation.
- Rendering of tool result (only final output is returned to main agent).

### Integration tests
- Isolation: verify main agent message history contains only the `spawn_agent` tool result, not sub-agent transcript.
- Parallelism: multiple `spawn_agent` calls execute concurrently (use artificial delays/mocks).
- Cancellation: cancelling one sub-agent yields deterministic cancelled output and doesn’t cancel others.
- Permission routing: sub-agent permission prompts surface and block correctly.
- File reference enforcement: missing refs triggers in-sub-agent revision (bounded).

## Rollout notes

- Implement the UI streaming inside tool block first; ACP can initially show a markdown list.
- Keep the tool API minimal; add structured file reference extraction/enforcement later if needed.
