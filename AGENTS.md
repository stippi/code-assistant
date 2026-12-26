# Repository Guidance

This file provides guidance to AI agents when working with code in this repository.
Additional documentation is available in the `docs` folder if needed.

## Essential Commands

- `cargo check` - Test if the project compiles
- `cargo check --tests` - Test if the tests compile
- `cargo test` - Run all tests
- `cargo test --package <crate>` - Test a single crate (names in Crate Layers below)
- `cargo fmt --all -- --check` - Check code formatting
- `cargo clippy --all-targets --all-features -- -D warnings` - Run linter
- `cargo deny check` - Check dependencies for advisories, licenses and sources (policy in `deny.toml`; `cargo install cargo-deny` once)

## Architecture Overview

This is a Rust-based AI coding agent harness with multiple operational modes.

### Crate Layers

```
Layer 0 (generic):    llm  command_executor  pty_session  fs_explorer  sandbox  web  git  github  terminal  terminal_output  audio
                      process_env       — the login environment every child process starts with
                      atomic_file       — replaces config/state files in one step (symlinks kept, modes not widened)
                      terminal_view     — GPUI element that paints a `terminal` grid
                      app_update        — self-update manifest, download, swap
Layer 1 (generic):    tools_core        — tool trait, registry, render, spec, permissions
                      mcp_client        — wraps MCP server tools as registry tools
                      agent_orchestration — goal/wait domain for `/goal` (types, controller policy, stores)
Layer 2 (generic):    agent_core        — agent loop, hook traits, dialect trait, AgentUi trait
Layer 3 (domain):     code_assistant_core — sessions, SessionService, event stream, UiEvent,
                                           tool impls, dialects (xml/caret), plugins, sub-agents
Layer 4 (frontends):  ui_gpui  ui_terminal  ui_acp  mcp_server
Layer 5 (binary):     code_assistant    — CLI, config, feature-gated frontend wiring
Dev tool:             terminal_test_app — standalone GPUI app for trying terminal cards
```

### Key Entry Points
- **Agent loop**: `crates/agent_core/src/runtime.rs`
- **Domain agent wrapper**: `crates/code_assistant_core/src/agent/runner.rs`
- **Tool implementations**: `crates/code_assistant_core/src/tools/`
- **Tool dialects (xml/caret)**: `crates/code_assistant_core/src/tool_dialects/`
- **Plugins/hooks**: `crates/code_assistant_core/src/plugins/`
- **Session management**: `crates/code_assistant_core/src/session/`
- **MCP client config/registration binding**: `crates/code_assistant_core/src/tools/mcp.rs`

### Tool Architecture
- `ToolRegistry` is an instance, not a singleton; `ToolSpec` carries capability tags (e.g. `read_only`)
- Tools reach the model in registration order (built-ins by topic in `register_default_tools`, then each MCP server in config order with its tools as listed); capability tags only filter. The order is part of the prompt-cache prefix, so it must not vary between registries
- Withdrawing tools at runtime: `agent_core::tool_offer` — the application
  names withdrawn tools (`ToolAvailability`, a hook in `HookRegistry`); the
  loop changes the offered set only when a run starts and the prompt cache of
  the last request has expired, persists it with the checkpoint
  (`withheld_tools`), and refuses calls of withdrawn tools in the dispatch
  check (`ToolDisabled`), so no tool implements this itself
- Tool search: tools tagged `deferrable` (MCP tools) stay out of the
  model's context until it loads them, once they are large. Anthropic models
  that support it get them with `defer_loading` and load them with the API's
  own search tool (`llm::tool_search`; search blocks kept as
  `ContentBlock::ServerToolUse`/`ServerToolResult`); every other provider and
  the text dialects get the loop's fallback: names in the system prompt,
  `search_tools`, and `call_tool` unwrapped before dispatch
  (`agent_core::tool_loading`); see `docs/tool-search.md`
- Example: once the user renames a session (title bar, `SessionService::
  rename_session`, `ChatSession::name_set_by_user`), `name_session` is
  withdrawn and agent checkpoints keep the user's name
- **Tool modes** (configured per agent instance via `ToolDialect`):
  - `native` — LLM provider's native tool calling (default in `agent_core`)
  - `xml` — XML-based tool syntax in system messages
  - `caret` — triple-caret-fenced tool syntax in system messages

### LLM Integration (`crates/llm/`)
- Multi-provider support: Anthropic, OpenAI, Google Vertex, Ollama, OpenRouter, AI Core
- Recording/playback system for debugging and testing
- Configurable context windows and model selection

## Configuration

### Models & Reasoning Effort
- Providers in `providers.json`; the models the picker offers in
  `model-selection.json`, keyed `provider/id` with optional overrides
  (`llm::model_selection`; while it is missing, an old `models.json` is
  imported in memory)
- What a model can do (context, output limit, edit format, effort levels and
  how to request them) comes from `llm::capabilities` — a hand-kept catalog
  (`catalog.json`), the provider's model listing (`llm::discovery`, cached in
  `model-discovery.json`) and fallback rules per API family
- Effort is chosen per session (`SessionModelConfig::effort`,
  `SessionService::set_effort`, `UiEvent::UpdateEffort`); the factory turns
  it into request fields, clients send no reasoning defaults of their own
- Model `config` blocks are JSON Merge Patches; see
  `docs/model-configuration.md`

### MCP Client Mode
- Connects to MCP servers configured in `<config_dir>/mcp-servers.json`
  (stdio or HTTP, via the `rmcp` SDK) and registers their tools in the
  `ToolRegistry` as `mcp__<server>__<tool>`; projects can add servers in a
  `.mcp.json` at the project root
- The registry is rebuilt from the current config at the start of every
  agent run (`ToolRegistryProvider` seam), cached per project behind a
  fingerprint of the config files and of which OAuth token files exist; a
  login completed in the app or a restart makes the cached registries stale
  (a generation counter), a silent token refresh does not
- Server resources are read through the file tools' `:mcp:<server>` scope
  (`read_files` paths = resource URIs, `list_files` lists them); servers
  travel in the registry's `McpResourceServers` extension into
  `ToolServices::mcp_resources`, and the system prompt lists their catalog
- An expired OAuth login is renewed by a browser login when a call or
  connect hits it (`mcp_client::Reauthorizer`, `tools::mcp_auth`), unless
  `auto_reauthorize` is off in `mcp-servers.json`; GPUI asks first
  (`UiEvent::McpLoginsRequested`, `SessionService::answer_mcp_login`); a server without a login
  shows as `McpServerHealth::NeedsLogin` with a *Log in* button in the
  *Tools* menu (`SessionService::login_mcp_server`, also for `.mcp.json`
  servers)
- Registry builds never renew a login: listings at build time reopen an
  ended HTTP session with the stored credentials only
  (`McpServerConnection::list_tools`); a login they find expired is renewed
  once a session that has the server on asks for a registry
- Every login inside the app (*Tools* menu, *Settings → MCP*
  `SessionService::login_global_mcp_server`) goes through
  `McpServerControl::login`, which answers a waiting request and joins a
  login already running (`mcp_auth::login_shared`)
- `ConfigToolRegistry` keeps one state per server
  (`tools::mcp_server_state`, keyed by name plus transport like the
  connection pool): connection, health (written from each build's typed
  outcome, `ConnectionProvider::registered`, and from renewal outcomes) and
  whether a login is needed; the frontends see it by name
  (`McpServerHealth`, app-scoped `UiEvent::McpServerStatusChanged`); it
  restarts a server on request (`McpServerControl`,
  `SessionService::restart_mcp_server`) without restarting the app
- Details: `docs/mcp-client-mode.md`, `docs/project-scoped-mcp-servers.md`

### Retrying Failed Requests
- One policy (`llm::RetryPolicy`, `<config_dir>/retry.json`, *Settings →
  General*): at most N retries, and the longest wait between retries
- LLM clients retry rate limits and transient server/network errors; the
  agent loop (`plugins::DefaultRecovery`) retries broken streams and empty
  answers (`agent_core::types::EmptyResponse`), which used to end a turn
  silently with *Resume*; see `docs/retry-policy.md`
- Clients report why an answer ended (`LLMResponse::stop_reason`,
  `llm::StopReason`); at the output limit the loop does not run a cut-off
  last tool call, ends a cut-off text answer with a notice
  (`AgentUiEvent::AnswerCutOff`) and fails an answer without content
  (`NoAnswerWithinLimit`) instead of retrying it; `runtime/output_limit.rs`,
  `docs/retry-policy.md`

### Built-in Tool Toggles
- Groups of built-in tools (browser, web, terminal, sub-agents, wakeups,
  session history) switch on/off like MCP servers: globally in `tools.json`
  (`builtin_tools`, *Settings → Tools*), remembered per project, and per
  session from the input row's *Tools* menu
  (`code_assistant_core::tools::builtin_selection`)
- Grouped tools carry a `toolset:<id>` tag the agent excludes when the group
  is off; see `docs/builtin-tool-toggles.md`

### Permission Tiers
- Per-session setting deciding when the agent asks before running a tool:
  `bypass-all` (default), `write-tools` (ask for anything not tagged
  `read_only`), `all-tools` (ask always), `auto` (a model configured
  centrally in `auto-mode.json` reviews calls, the user is asked only about
  those it blocks; `session::auto_mode`)
- Gate lives in the agent loop (`tools_core::ToolPermissions`); prompts go
  through the `PermissionMediator` seam; see `docs/permission-tiers.md`

### Asking the User
- `ask_question` tool: up to 4 multiple-choice questions (radio/checkbox +
  comment each); GPUI-only via `tools::register_interactive_tools`; flows
  through `UserInterface::ask_questions` and
  `SessionService::answer_questions`; see `docs/ask-question-tool.md`

### Voice Mode
- A global voice agent next to the sessions (`code_assistant_core::voice`):
  a realtime speech model (`llm::realtime`, OpenAI Realtime protocol) with
  tools only for conversations (list, read, message/create)
- Configured in `<config_dir>/voice.json` (*Settings → Voice*), started from
  the GPUI title bar; driven through `VoiceService`, observed via app-scoped
  `UiEvent::VoiceStatusChanged` / `VoiceTranscript`
- `voice::floor::Floor` is a pure state machine deciding when background
  notifications (a conversation finished / waits) may speak: never over the
  user or the model, only after playback drained plus a quiet period
- Audio through the `VoiceAudio` seam; the binary's `voice` feature plugs in
  the `audio` crate (macOS voice-processing I/O with echo cancellation,
  `cpal` half-duplex elsewhere); see `docs/voice-mode.md`

### Background Monitors
- `monitor` tool: a command whose output lines are events; each (batched)
  reaches the agent as a `[monitor #N] …` message that starts a turn when
  the session is idle or is queued while one runs — like a wakeup;
  `stop_monitor` ends it silently
- Background `execute_command` jobs (session mode) announce their exit with
  `[background job <id> exited] …` unless `write_stdin` saw it first
- `code_assistant_core::session::monitor` (`MonitorHandle`, installed with
  `SessionManager::set_monitor_handle`; `UiEvent::UpdateActiveMonitors`,
  activity throttled to once a second; recent output through
  `SessionService::monitor_output`); GPUI shows them in a panel above the
  input and with an eye in the sidebar; see `docs/background-monitors.md`

### Goals (`/goal`)
- A user sets a durable goal for a session with `/goal <completion criteria>`
  (`/goal status | pause | resume | cancel`); there is no model-facing goal
  tool, a goal reaches the model only as the framed goal-turn message
- Layer-1 `agent_orchestration`: goal and wait types, the controller policy,
  the attempt ledger, the `GoalEvaluator` seam (`LlmGoalEvaluator`), JSON
  stores, and the `/goal` command language (`goal_commands`); shared with pal
- `code_assistant_core::goal_commands` binds the command to a session
  (`goal_command_reply`: parse, run, text to show); GPUI, terminal and ACP
  frontends run it on `/goal`
- `code_assistant_core::goals`: `goals.json` / `waits.json` in the data
  directory; `GoalController` drives each `Running` goal one bounded turn at
  a time through `SessionService::start_turn_if_idle` and folds the verdict
  back into the store; `backend::SessionBackend::start` (GPUI, terminal)
  starts it with `spawn_goal_controller` (every 30 s) when a client for the
  configured model can be built; ACP runs `/goal` but starts no controller
- Continuation lives only while the app is open: no crash recovery or
  adoption of in-flight claims; see ROADMAP.md

### Pull Requests
- Layer-0 `github` crate: HTTP client for api.github.com (token from
  `GH_TOKEN` / `gh auth token`), typed model, every PR read and write;
  `fake::FakeTransport` (feature `test-utils`) for tests
- `code_assistant_core::pull_requests`: repo resolution for a session
  (`origin` remote → `RepoRef`), per-part read cache with TTLs, shared
  in-flight reads, stale-while-revalidate and disk snapshots; reached
  through `SessionService::pull_request_*`, refreshes announced with
  app-scoped `UiEvent::PullRequestChanged` / `PullRequestListChanged`
- Client and snapshot dir injected via `AgentRuntimeOptions::pull_requests`;
  the lifecycle sweep reads sessions' PRs through it in batches; see
  `docs/pull-request-view.md`
- A project folder holding several checkouts offers a choice of repository
  above the list (`session_checkouts`, `right_panel/pull_request/repo_picker.rs`);
  tabs are keyed by `PullRequestRef` and stay open when the list moves on
- Unsent comments, review texts and line comments live per PR in
  `right_panel/pull_request/review_draft.rs`, saved through `Stores`
- Checkout like `gh pr checkout` (`git::pull_request`, here or in a new
  worktree session) and stack rebases (`git::stack_rebase`, scratch repo)
  are git-crate work the core drives

### Code Views (PR Code tab, Review tab)
- Both show changed files stacked under sticky headers in one virtualized
  list, built on `ui_gpui::main_screen::right_panel::code_view`: a view holds
  a `CodeList` (diff options, folds, rows, selection, comment box, file
  tree) and implements `CodeHost` for what differs (files, "Viewed" ticks,
  annotations, text reads, footers)
- The PR tab reads GitHub (pages, ticks, threads, pending review); the
  Review tab reads the local repository, one repository at a time (the
  shared `repo_picker`), and keeps its ticks per repository in
  `Stores::reviewed_files` (fingerprint, else content hash decides
  "Changed")

### Self-update
- Release builds (the workflow compiles in `CODE_ASSISTANT_UPDATE_FEED`)
  read `update-manifest.json` from the latest GitHub release; all other
  builds never update themselves (`version::update_feed()`)
- Layer-0 `app_update`: manifest, download (resumed with `Range`, retried,
  sha256-checked), swap next to the installation (macOS bundle after a
  codesign/team check, bare executable, Windows rename trick), cleanup
- `code_assistant_core::updates::UpdateService`: checks after 15 s and every
  4 h, download on click, app-scoped `UiEvent::UpdateStateChanged`; the GPUI
  title-bar chip installs and calls `cx.restart()`; see `docs/self-update.md`

### Session Storage
- One folder per session below `sessions/`, the ID is its path:
  `<project-slug>/<YYYY-MM-DD>-<NNN>` (`persistence::layout`)
- The record is an append-only `journal.jsonl`; tool results over 4 KB live
  in content-addressed `blobs/`; checkpoints append deltas only
- Resident sessions keep those results unread; snapshots defer their
  outputs (`ToolResultData::output_deferred`), frontends fetch them with
  `SessionService::load_tool_outputs`; agent runs resolve all of them
- Flat legacy session files are migrated at startup; see
  `docs/session-storage.md`
- Blobs only keep the record small; the model still gets every result in
  full. When a tool finishes, the runtime renders its result once and
  offers it to the `ToolOutputSpill` hook (`agent_core::hooks`); results
  over `large_tool_output.threshold_bytes` (`tools.json`, 32 KiB by
  default; tools tagged `full_output` never) go to
  `<data_dir>/tool-output/<session id>/`, and the execution
  keeps a `SpilledToolOutput` whose stub (path, first and last lines) the
  model sees on every turn (`tools::output_spill`). The file tools read
  the session's own spill files without asking; they are removed with the
  session or after `retention_days`

### Session Lifecycle
- Visits and settlement per session live in `sessions/lifecycle.json`,
  never in the session file (`code_assistant_core::session::lifecycle`)
- The GPUI sidebar switches between an inbox (unsettled sessions across
  projects) and project folders (all sessions, folders in a stable,
  draggable order); rows derive a `SessionStatus` from activity state plus
  open permission requests
- Sessions settle by hand, after N idle days, or when their branch is
  merged (`SessionService::sweep_lifecycle`); see `docs/session-lifecycle.md`

### Cost Overview
- Every LLM request of a session's agent, sub-agents and auto-mode reviewer
  goes through a `usage::UsageMeter`; a writer thread appends its tokens to
  the session's `usage.jsonl` (`code_assistant_core::usage`, ledger owned by
  `SessionManager`); voice mode's realtime usage goes to
  `sessions/usage-voice.jsonl` (`SessionService::record_voice_usage`)
- Cost per request: the one the API reported (`llm::Usage::cost`, OpenRouter
  only), else computed from the model's configured `pricing` in
  `model-selection.json` (`ConfigurationSystem::model_pricing`, stored with
  the record), else tokens only; no built-in prices
- `SessionService::cost_report(CostPeriod)` sums a day/week/month of local
  time from `sessions/usage-index.json`, refreshed from changed usage files;
  journal usage from before is backfilled once; shown in *Settings → Costs*;
  see `docs/cost-overview.md`

### Child Processes
- Start every process with `process_env::command` / `std_command`: it gets
  the user's login environment (captured once from `$SHELL -l -i`, skipped
  when a shell started the app), so `uvx`, `gh` or Homebrew tools are found
  when the app was started from the Dock; `clippy.toml` disallows
  `Command::new` elsewhere; see `docs/process-environment.md`

## Development Notes

### Testing
- Unit tests distributed across modules; integration tests in `crates/code_assistant/src/tests/`
- Mock implementations in `code_assistant_core` behind the `test-utils` feature
- Use `tools::test_registry()` (exported under `test-utils`) for deterministic tool tests
- GPUI frontend: `Gpui::new` takes injected `Stores` (drafts, UI state); tests
  use `ui_gpui::test_support` — `MockStores` (in-memory, can fail on demand) and
  `MainScreenTest`, which drives the main screen through the same event paths
  as the app (`receive` for core events, `push` for command results);
  `MainScreenTest::with_core(TestCore::new(llm))` puts it in front of a real
  `SessionService` (scripted `MockLLMProvider`), awaited with `wait_until`

### UI Development
- GPUI frontend based on gpui-kit (gpui via `gpui_kit::*`, gpui-component via `gpui_kit::component`) with custom components
- GPUI API reference (contexts, entities, tasks, elements, actions, events):
  `docs/gpui-reference.md`
- Text is cut at the available width, never at a character count: `.truncate()`
  or `.line_clamp(n).text_ellipsis()`, with `min_w_0()` on flex items around it
  and `shared::text::single_line` for text that may hold line breaks
- The right panel shows the agent's browser live (CDP screencast, feature
  `browser-panel`, default): `docs/browser-panel-plan.md`. GPUI must not run
  inside a tokio `block_on` (tokio's cooperation budget would never renew on
  the main thread), so `main` is not `#[tokio::main]`
- The Files view can show a file other ways than as text (rendered
  Markdown, drawn SVG), picked in a dropdown above the file; renderers are a
  static table in `main_screen/right_panel/file_renderers/`:
  `docs/file-renderers.md`
- Frame profiling of the GPUI frontend (opt-in via
  `CODE_ASSISTANT_FRAME_PROFILE`, sweep runner and `sample` analysis in
  `scripts/frame-profile/`): `docs/frame-profiling.md`

## UI Communication Architecture

Two directions across one seam (`code_assistant_core::session`):

1. **UI → core: `SessionService`** (`session/service.rs`) — every frontend
   command is a typed async method. Internally a worker on the backend
   tokio runtime dispatches commands into lanes: commands that change one
   session run in that session's lane, others in a global lane, each lane in
   arrival order; read-only queries run as independent tasks, and stop
   requests and permission replies take a separate control mailbox so they
   never wait behind queued work. `load_session`
   returns an owned `SessionSnapshot`; `connect_events()` renders it as the
   canonical event sequence.

2. **Core → UI: broadcast `EventStream`** (`session/event_stream.rs`) — all
   notifications are published session-tagged; frontends `subscribe()` and
   filter by the session they view. A lagged subscriber gets
   `StreamError::Lagged` and resyncs via a fresh snapshot. The core does not
   know which session is "connected" or how many views exist.

Starting the core (`code_assistant_core::backend`):
- `backend::session_manager` builds the `SessionManager` every frontend
  starts from (registry provider, configured default model unless pinned)
- `backend::SessionBackend::new` creates the `SessionService` without a
  runtime (GPUI hands it to the UI before the backend thread runs);
  `start` on the backend runtime installs the wakeup scheduler, monitors,
  sub-agent sink and idle handoff, settles long-unused sessions, then
  spawns the worker, the lifecycle sweeper and the goal controller
- ACP uses the manager only (turns only on the client's prompt); voice,
  self-update, registry pre-warm and MCP status/control stay in the GPUI
  wiring (`crates/code_assistant/src/app/gpui.rs`)

Consequences:
- Multiple agents run concurrently, one per session; `SessionEventPublisher`
  (`session/instance.rs`) implements the agent's `UserInterface` and records
  the in-flight state that snapshots include
- Cancellation is a per-run token (`tools_core::RunCancellation`) that
  `request_stop` cancels: the agent loop checks it at its checkpoints and
  wakes on it while it waits, and running tools see it in
  `ToolContext::cancellation`, so long waits (blocking commands,
  `write_stdin`, MCP calls) end with what they have; background sub-agents
  hang off the session's own token and keep running
- ACP's session/prompt commands intentionally bypass `SessionService` and
  use `SessionManager` directly (protocol-adapter needs don't map onto it)
- The filesystem `SessionWatcher` still pushes `UiEvent`s directly into
  frontend channels, not via the stream — a known remaining seam

## GPUI API rules

GPUI has had some changes to its APIs. Always write code using the new APIs:

* `spawn` methods now take async closures (`AsyncFn`), and so should be called like `cx.spawn(async move |cx| ...)`.
* Use `Entity<T>`. This replaces `Model<T>` and `View<T>` which no longer exist and should NEVER be used.
* Use `App` references. This replaces `AppContext` which no longer exists and should NEVER be used.
* Use `Context<T>` references. This replaces `ModelContext<T>` which no longer exists and should NEVER be used.
* `Window` is now passed around explicitly. The new interface adds a `Window` reference parameter to some methods, and adds some new "*_in" methods for plumbing `Window`. The old types `WindowContext` and `ViewContext<T>` should NEVER be used.
