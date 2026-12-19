# MCP client mode — design note

Status: **implemented** (branch `feature/mcp-client-mode`, 2026-07-05) — see
"Implementation notes" at the end for what landed and what deviates from
this note. Originally written for the pal handoff; pal (the first
downstream consumer of the agent stack) wants MCP servers as its
procurement channel for integrations — email, calendars, Jira-like
external systems — without bespoke code per service.

## What it is

A generic **`ToolRegistry` source** that connects to configured MCP servers
and registers each offered MCP tool as a `Tool` implementation (schema from
the MCP tool description, execution = MCP `tools/call` round-trip).

That sentence is the whole architecture: MCP stays a registry *source*,
never an architecture. Everything downstream of the registry — dialects,
scoping, the agent loop, permission checks at dispatch — must keep working
unchanged, which is why the design work is in the constraints, not in the
plumbing.

## Where it hooks in

- `tools_core::ToolRegistry` is composed by the embedder (see pal's
  `runtime::tool_registry` or code-assistant's `register_default_tools`).
  MCP client mode is one more `register_*` call:
  `mcp_client::register_mcp_tools(&mut registry, &config, extra_tags)` —
  connect, list tools, wrap, register. code-assistant uses the pooled
  variant (`register_mcp_tools_pooled`, see the implementation notes).
- Each wrapped tool carries `ToolSpec::capabilities` like any native tool.
  This is the integration point for both constraints below: capability tags
  are how tools enter scopes, and how the permission layer classifies them.
- Server connections live behind the wrapper (one client per server); a
  dead server degrades to tool errors, never a crashed agent. An HTTP
  server's session is reopened when a call fails at the transport; a stdio
  server whose process exited stays failed for the registries holding it
  until it is restarted (*Tools* menu, `SessionService::restart_mcp_server`)
  or a registry is built anew, which launches it again (once per build,
  never per call).

## Constraint 1: scoping — don't offer everything every turn

Local models degrade sharply with large tool sets, and MCP servers are
chatty (a single Jira server can export dozens of tools). Unconstrained
registration would flood every turn's tool list.

- **Per-server allowlist** in the MCP config: only named tools are
  registered at all. Default for a newly added server is *nothing* —
  the embedder opts tools in explicitly.
  ```json
  { "servers": { "jira": { "command": "...", "enabled_tools": ["search_issues", "get_issue"] } } }
  ```
- **Scope grouping via capability tags.** Each server (or tool group in the
  config) maps to a `scope:mcp-<server>` tag; `ToolScope::Custom` already
  lets an embedder select such a group per run, and the per-run scope
  override (`start_agent_for_session(..., tool_scope_override)`, commit
  33b12c5) lets a single turn run with a narrowed set. What is still
  missing upstream is *additive* selection — "the agent scope **plus**
  `scope:mcp-jira`" — today a scope override replaces the whole selection.
  Smallest useful upstream change: allow a set of tags where a request
  offers the union of the given scopes.
- Selection policy (which groups are active when) is embedder logic — e.g.
  pal will decide per lane or per conversation topic. Upstream only
  provides the vocabulary.

## Constraint 2: permission policy before the first outward integration

Reading mail is not sending mail. Before any outward-facing MCP tool is
registered, there must be a permission layer the embedder can trust:

- **Classification**: each allowlisted tool is marked read-only or
  outward-facing in the config (MCP has an `annotations.readOnlyHint`, but
  it is a *hint* from the server — the local config must be authoritative).
  Unclassified tools default to outward-facing.
- **Default deny for outward actions**: read-only tools execute directly;
  outward-facing ones (send mail, create ticket) require a confirmation
  through the embedder's channel before dispatch. The natural hook is a
  `ToolInterceptor` (agent_core hooks) that intercepts outward-tagged
  requests and resolves them against an embedder-provided confirmer — the
  agent loop itself stays policy-free.
- Confirmation UX is embedder-specific (pal: ask in the chat channel;
  code-assistant UI: dialog). Upstream provides the interception seam and
  the capability vocabulary (`mcp:read-only` / `mcp:outward`), nothing
  more.

## Non-goals

- No MCP *server* changes (code-assistant already has an MCP server mode;
  this is the client direction).
- No dynamic tool discovery during an agent run — a run keeps the tool set
  it started with (prompt caches and local models both prefer that). The
  registry is rebuilt from the configuration at the start of each run, see
  the implementation notes.
- No attempt to normalize MCP tool schemas beyond what the dialects already
  need; a tool whose schema doesn't survive the dialect conversion is
  skipped with a warning, not massaged.

## Suggested order

1. Upstream: additive scope selection (union of tags) — small, useful
   beyond MCP.
2. Upstream: `register_mcp_tools` with allowlist + per-server scope tag +
   read-only/outward classification.
3. Upstream: outward-confirmation `ToolInterceptor` with a pluggable
   confirmer.
4. pal: config + confirmer over its channel gateway, first server (email,
   read-only tools only) as the dogfooding target.

## Implementation notes (2026-07-05)

What landed (step 2 of the order above, plus code-assistant UI):

- **Protocol via the official SDK.** Instead of extracting `mcp_server`'s
  types into a shared crate, the client is built on `rmcp`
  (`modelcontextprotocol/rust-sdk`, features `client` +
  `transport-child-process` +
  `transport-streamable-http-client-reqwest`) — same choice as codex and
  vtcode. Both stdio and HTTP (streamable) transports are supported.
- **New generic crate `crates/mcp_client`** (depends only on `tools_core`
  + `rmcp`): `McpServersConfig`/`McpServerConfig` (pure data, file I/O is
  the embedder's), `McpTransport` (the untagged stdio/HTTP transport
  choice), `McpServerConnection`, the `DynTool` proxy `McpTool`
  (registry name `mcp__<server>__<tool>`, sanitized, 64-byte cap with
  deterministic hash suffix), and `register_mcp_tools(&mut registry,
  &config, extra_tags)`. A dead server degrades to error tool outputs.
  `discover_tools` provides ephemeral discovery for configuration UIs.

### Transports

A server is reached either as a child process over **stdio** or over an
**HTTP (streamable)** endpoint. The transport is chosen by the shape of the
server's JSON object — an object with a `url` is HTTP, one with a `command`
is stdio (so existing stdio configs stay valid):

```json
{
  "servers": {
    "jira":   { "command": "npx", "args": ["-y", "some-jira-server"] },
    "remote": {
      "url": "https://example.com/mcp",
      "headers": { "Authorization": "Bearer ${REMOTE_TOKEN}" }
    }
  }
}
```

`${VAR}` substitution applies to stdio `env` values and HTTP `headers`
values (both carry secrets); the raw placeholders are what the settings UI
shows and preserves.
- **Tool filter**: per-server `enabled` flag, `enabled_tools` allowlist
  (None = all, deviating from the opt-in-only default proposed above —
  code-assistant is interactive, the settings UI makes per-tool disabling
  cheap) and `disabled_tools` denylist (denylist wins).
- **Capability tags**: every MCP tool carries `mcp`, `scope:mcp-<server>`,
  and the embedder's tags (code-assistant: `MCP_TOOL_CAPABILITIES` in
  `tools/mcp.rs` — the four scopes `scope:agent`, `scope:agent-diff`,
  `scope:subagent-default`, `scope:subagent-default-diff`, plus
  `deferrable`, so their definitions load on demand). `ToolSpec` was widened to owned-capable fields
  (`Cow`) for runtime-discovered tools.
- **code-assistant binding** (`code_assistant_core::tools::mcp`):
  `<config_dir>/mcp-servers.json` with `${ENV_VAR}` substitution in `env`
  values. `backend::session_manager` installs `tools::ConfigToolRegistry` as the
  session manager's `ToolRegistryProvider`; it builds registries with
  `tools::registry_with_mcp_statuses(local_mcp_dir, pool, interactive)`
  (`tools::mcp::register_configured_mcp_tools_in` →
  `mcp_client::register_mcp_tools_pooled`, connections shared through a
  pool) and rebuilds them (cached per
  project behind a fingerprint, each project under its own lock, so a slow
  server in one project does not hold up another's run start) at the start
  of every agent run — so config changes apply on the next run, not only on
  restart. A running agent keeps
  the registry it started with. Projects can additionally ship servers in a
  `.mcp.json` at the project root, gated by a trust prompt — see
  [project-scoped-mcp-servers.md](project-scoped-mcp-servers.md).
- **gpui settings page** ("MCP Servers"): expandable card per server with
  enable switch, add/edit/delete (including a transport selector for
  stdio command/args/env vs HTTP url/headers), live tool discovery and
  per-tool toggles persisted to `disabled_tools`.
- **Which servers a session has on** (`tools::mcp_selection`), in three
  layers:
  - *Global*: a server with `"off_in_new_sessions": true` stays enabled,
    but new sessions start with it off (the settings card's "On in new
    sessions" switch). Servers of a project's `.mcp.json` start on.
  - *Project*: `<config_dir>/project-mcp-servers.json` keeps, per
    canonical project root, only the servers whose state differs from
    their global default. Switching a server in any session of the
    project records it there; a switch back to the default removes the
    entry.
  - *Session*: a new session (`SessionManager::new_session_config`)
    records every available server in `enabled_mcp_servers` /
    `disabled_mcp_servers` — the project's choice, else the global
    default — and keeps its own switches. Later changes to the project or
    global defaults leave it alone; only a server it has no state for
    (added since) is set as in a new session. Sessions derived from
    another one copy that session's lists.
- **Server status and restart** (GPUI input-bar MCP menu): every server row
  shows a dot — green connected, amber connecting, red failed (the error on
  hover), grey not connected yet — and a restart button that works in any
  state. A server skipped while loading the configuration (a `${VAR}` that
  cannot be resolved) shows as failed with the reason.
  `ConfigToolRegistry` keeps one state per server
  (`tools::mcp_server_state`), keyed like the connection pool by name plus
  transport, so a project's server that shares a global server's name has
  its own: pooled connection, `McpServerHealth`, and whether a login is
  needed. A registry build reports each server's outcome once, typed
  (`mcp_client::ConnectionProvider::registered`); renewals report how they
  ended (see below). Changes are published as the app-scoped
  `UiEvent::McpServerStatusChanged`, by name: when two servers share a
  name, the one whose state changed last speaks for it. Asking for the
  statuses (`SessionService::refresh_mcp_server_statuses`, sent when the
  menu opens) also reports a stdio server whose process exited as failed
  (`McpServerConnection::is_closed`); an HTTP server whose session ended
  stays connected, as its next request reopens it. A restart
  (`SessionService::restart_mcp_server`, through the
  `session::manager::McpServerControl` seam) closes the pooled connection
  of the server the session's configuration means by the name — calls in
  flight on it fail — makes all cached registries stale, and rebuilds the
  session's registry, which the session then holds so the new connection
  stays alive. Other sessions pick it up on their next run.

### OAuth logins

An HTTP server that demands OAuth (it answers `initialize` with `401`) and
has no stored login contributes no tools and shows as *login required*
(`McpServerHealth::NeedsLogin`). The browser login starts from:

- the *Log in* button of that server's row in the input row's *Tools* menu
  (`SessionService::login_mcp_server`), which also restarts the server so
  its tools join the session — this covers servers from the project's
  trusted `.mcp.json`;
- the *Authenticate* action in *Settings → MCP* (global servers,
  `SessionService::login_global_mcp_server`), which restarts nothing: the
  registries pick the server's tools up on their next run;
- `code-assistant mcp-login <server> [--path <project>]`, which finds
  servers in `mcp-servers.json` and in the project's `.mcp.json` (default:
  the current directory) once that file is trusted — the CLI cannot ask,
  so an untrusted one is ignored as in an agent run.

Both take the same path in the core (`McpServerControl::login`): it
answers a waiting request to log the server in again, joins a login already
running for it (opening its page again), and tells the server's state how
it ended. A completed login makes every cached registry stale, so the next
run of each project rebuilds and lists the server's tools.

A login belongs to the server's name and URL
(`<config_dir>/mcp-oauth/<name>-<url hash>.json`): a project server that
shares a global server's name neither uses nor replaces the global login.
Tokens from before, stored by name only (`<name>.json`), move to the global
server of that name on first use. `code-assistant mcp-logout <server>`
removes every login of the name. A login never starts on its own for a
server that was never logged in.

The client registers dynamically as a public PKCE client
(`token_endpoint_auth_method: none`). When the authorization server's
`token_endpoint_auth_methods_supported` lists `none` but neither
`client_secret_basic` nor `client_secret_post`, a `client_secret` the
registration hands out anyway is ignored, so token requests carry
`client_id` in the form body and no `Authorization` header
(`mcp_client::client::use_public_client`). Every other server keeps
rmcp's choice: Basic for `client_secret_basic` or no list, the body for
`client_secret_post`. Tests: `mcp_client/src/oauth_tests.rs`.

### Expired OAuth logins

An HTTP server that uses OAuth keeps its tokens in `<config_dir>/mcp-oauth/`
(see above); rmcp refreshes the access token
silently. When that fails too (the refresh token expired or was revoked),
the login is renewed automatically, unless `"auto_reauthorize": false` is set
at the top level of `mcp-servers.json` (the settings page's "Log in again
when a login expires" switch):

- **During a tool call**: a call that fails at the transport reopens the
  session (`McpServerConnection` swaps it under its tools). When the server
  demands authorization again, the connection asks its
  `mcp_client::Reauthorizer` — code-assistant's `AutoReauthorizer` runs the
  browser login — reconnects and retries the call. A call that failed for
  another transport reason is not retried, since it may have run.
- **At connect** (e.g. the login expired while the app was closed): a
  stored login the server rejects, or whose refresh fails, counts as
  missing — the connect retries without it and the server's `401` reports
  *login required*. The server contributes no tools to that run; the login starts in the
  background, and once it completes the registries rebuild on their next
  run.
  The registry is shared, so it connects servers a session has switched off
  too: the login starts only once a session that has the server switched on
  asks for a registry (`RegistryRequest::session_disabled_mcp_servers`) —
  never for the startup pre-warm.
- **At a rebuild** with a pooled connection: listing its tools and resources
  reopens an ended HTTP session with the stored credentials, but never runs
  the browser login (`McpServerConnection::list_tools`; the resource catalog
  likewise). A login the server demands there is handled as at connect.

The server's row follows what the next call will do: after a renewal that
failed or was postponed it needs a login (and offers *Log in*), after a
successful renewal during a call it is connected again, after a successful
background renewal it is not connected until the next build connects it.

A silent token refresh rewrites the token file; that does not rebuild any
registry (the registry fingerprint holds only which token files exist). A
login stored by `code-assistant mcp-login` in another process adds a token
file, which rebuilds; one stored in place of a login the server rejected is
noticed by the file's modification time, watched while the server needs a
login.

In the GPUI frontend a renewal asks before the browser opens: a prompt
above the input names the server (*Log in* / *Not now*). The core
publishes the waiting servers as the app-scoped `UiEvent::McpLoginsRequested`
(`tools::mcp_auth::LoginRequests`, a `LoginConsent`), the frontend answers
with `SessionService::answer_mcp_login`. *Not now* — or no answer within five
minutes — fails the renewal: a waiting tool call fails with a hint, the server
keeps its *Log in* button. Logging in from the *Tools* menu answers a waiting
question. Frontends without the prompt (terminal, ACP) open the browser at
once.

Only servers with a previous login are renewed, global and project-local
alike (the renewal uses the configuration the connection was made with). Concurrent requests for one
server share one browser login, which runs to completion even if the tool
call that started it is cancelled. With the switch off, the tool call fails
with a hint to log in from the settings or with `code-assistant mcp-login`.

### Stopping a call

A call in flight when the user stops the run is abandoned at once: `McpTool`
races the request against the run's token (`ToolContext::cancelled`) and
drops it, which makes rmcp send the server `notifications/cancelled` for the
request. The tool result says the call was stopped by the user and may or may
not have taken effect on the server.

### Resources

MCP servers can also expose *resources* (spec: `resources/list`,
`resources/templates/list`, `resources/read`); the spec leaves it to the
host how they reach the model. Rather than two more tools per server (Claude
Code's `ListMcpResourcesTool` / `ReadMcpResourceTool`), the file tools
address them through a reserved scope next to the skills' `:config:` /
`:system:`:

- `read_files` with project `:mcp:<server>` reads resources; the paths are
  resource URIs, optionally with a line range (`docs://guide.md:10-20`).
- `list_files` with project `:mcp:<server>` lists the server's current
  resources and templates; a path narrows them to a URI prefix (`.` for
  all).

How it is wired:

- **Registration** (`mcp_client::register_*`) leaves every server declaring
  the `resources` capability, with what it listed, in the registry's
  `McpResourceServers` extension (`ToolRegistry::extension`) — no tools are
  added. Resources and templates are listed alongside the tools and waited
  for at most 5 s; a server that does not answer in time is offered with an
  empty catalog.
- **`Agent::new`** takes them from the registry minus the servers the
  session switched off (`tools::mcp::session_resource_servers`) and puts
  them into `ToolServices::mcp_resources`. Sub-agents get the same set;
  code-assistant's own MCP server mode gets none, so its `read_files` cannot
  reach the resources of code-assistant's servers.
- **The system prompt** gets an *MCP Resources* section per server
  (`tools::mcp::resources_prompt_section`) where the tool scope offers
  `read_files`: 25 resources and 10 templates at most, resources annotated `audience: ["user"]` left out, the rest
  ordered by `priority`.
- **Line ranges**: a trailing `:N`, `:N-M`, `:N-`, `:-M` is a line range
  when what precedes it still has a scheme. A URI the server listed is
  taken whole, a listed remainder takes the range; so is a URI that only
  one of the server's templates produces whole (`log://app:{month}`). A
  bare number right after an authority (`http://host:8080`) of an unlisted
  URI is taken for a port. When the shortened URI of an unlisted one cannot
  be read, the path is read whole (`urn:docs:42`). A read returning several
  contents gives one file per content, named by its URI plus the range,
  which applies to each.

Contents become what the model can use (`mcp_client::ResourcePart`): text
as text, PNG/JPEG/GIF/WebP blobs as images, other blobs as text when they
decode to UTF-8 (JSON, SVG, …), anything else fails that path with a
reason. Tool results get the same treatment for embedded resources, and a
resource link becomes a line naming its URI. Reads, and listings asked for
by `list_files`, go through the same reconnect/re-authorization path as tool
calls; the catalog listed while building a registry reconnects but never
renews a login. Listings and reads, which have no side effects, are sent
again after any reconnect. Subscriptions and
`list_changed` notifications are not used, so the catalog is what the
server listed when the registry was built — and `ConfigToolRegistry` reuses
a registry while its configuration is unchanged and something still holds
it. The prompt may therefore name resources that are gone or miss new
ones; `list_files` always asks the server, and `read_files` reads any URI.

Still open from this note: additive scope selection (step 1) and a
read-only/outward classification of MCP tools in the server config. The
confirmation gate of step 3 exists in a different shape: the per-session
permission tiers (see [permission-tiers.md](permission-tiers.md)) decide
in the agent loop when a call needs approval. code-assistant tags no MCP
tool `read_only`, so `write-tools`, `all-tools` and `auto` treat every MCP
call as a write; `outward-tools` asks for tools tagged `outward`, a tag
embedders add per server through the extra-capabilities hook. Under the
default tier, `bypass-all`, MCP tools run without asking.
