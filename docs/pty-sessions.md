# PTY Sessions (interactive & background commands)

`execute_command` classically blocks until the child exits and returns all
output at once — unusable for interactive programs and long-running
processes. PTY sessions add a second mode in which a process outlives the
tool call: the agent gets an output window plus a `session_id` and keeps
interacting through the `write_stdin` tool. The design follows Codex's
"unified exec" (`exec_command` / `write_stdin`).

## Model-facing behavior

- `execute_command` with `background: true` runs the command in a
  **session**: the tool waits 5 s. The tool description tells the model to
  use it only for long-running commands (slow builds, servers, watchers)
  and interactive programs; ordinary commands block.
  - Process exited in time → the result is the same as a blocking call's
    (output and exit code), nothing is tracked. A quick command is not
    worth a background job and its exit notification.
  - Process still running → result carries the output so far and a
    `session_id`; the process keeps running in the background.
- Sessions run on a real PTY with a controlling terminal — ssh logins,
  sudo prompts, and REPLs work, and stdin stays open. The model has no
  wait time or terminal settings to choose; the former parameters
  (`yield_time_ms`, `tty`) are still accepted and select background mode,
  `tty: false` still gives plain pipes with stdin closed.
- `write_stdin(session_id, chars, yield_time_ms)` sends `chars` verbatim
  to the session and returns the output since the last call. Empty
  `chars` polls without writing (default yield 10 s, max 300 s — for
  watching slow builds/servers). `"\u0003"` interrupts (Ctrl-C), which
  also works for pipe sessions (SIGINT to the process group).
- When a background process exits, the agent is told with a
  `[background job <id> exited]` message (a turn starts if it is idle),
  unless a `write_stdin` call saw the exit first; it then reads the rest of
  the output with `write_stdin` if it wants. See
  `docs/background-monitors.md`.

## Implementation

- **`crates/pty_session`** (Layer 0, UI-free): `PtySession` spawns via
  `portable-pty` (tty) or `tokio::process` (pipes); both paths make the
  child a process-group leader so terminate/interrupt reap descendants.
  Output accumulates between reads in a `HeadTailBuffer` (1 MiB cap,
  keeps head + tail, counts omitted middle bytes). `collect_output`
  waits for the yield window (early return + drain grace on exit); a
  character, CRLF or escape sequence cut by a window's end is decoded with
  the next window (`pty_session::decode`). `read_output` hands out the raw
  bytes instead, for the blocking driver, and `kill_process_group` also
  ends children a leader left behind.
- **`PtySessionManager`**: id-keyed registry (random ids, LRU cap of 32,
  prefers evicting exited sessions). One per `SessionInstance`, handed
  to tools via `ToolServices`; dropping the manager terminates all
  sessions, so PTY sessions survive across agent runs but die with the
  agent session. Sub-agents get a private manager that is dropped when
  the sub-agent completes.
- **Sandboxing**: `CommandExecutor::prepare_pty_spawn` returns the argv
  to spawn. `SandboxedCommandExecutor` wraps it in a seatbelt invocation
  (macOS); the profile temp file travels as a `keep_alive` guard on the
  session. `ask_user_approval` bypasses the sandbox as in classic mode
  (and asks nothing under Full Access, which has no sandbox).
- Environments without a session (e.g. MCP server mode) have no
  registry; session mode fails there with a clear error.

## Live colored output (GPUI)

Terminal output flows one-way from the backend to the frontends — the
agent loop never waits on a UI thread (the old GPUI terminal-worker
round-trip, a recurring source of stalls, is gone):

- A `PtySession` can carry a `TerminalOutputSink`, bound at spawn time,
  that receives every raw output chunk (ANSI escapes included) for the
  session's **whole lifetime** — including between turns, so a background
  process keeps streaming live colored output to its card while the agent
  does other work. `execute_command` session mode binds this sink (via
  `UserInterface::stream_terminal_output`, which publishes
  `DisplayFragment::ToolTerminalOutput` straight onto the broadcast
  stream, **bypassing** the in-flight fragment buffer so background
  streaming doesn't grow snapshots). `write_stdin` reactions surface on
  the same original card through the same sink.
- Alongside the live raw stream, the polling tools emit one sanitized
  plain `ToolOutput` chunk per window (the model result and what text
  frontends render). Text frontends (TUI, ACP) ignore the raw variant.
- A blocking command streams the same way through its callback
  (`StreamingCallback::on_terminal_output_chunk` for the raw bytes,
  `on_output_chunk` for plain text every 200 ms); the returned result text
  is always sanitized (escapes stripped, CR/CRLF normalized) for the LLM.
- GPUI feeds the raw bytes into a display-only alacritty terminal in the
  `TerminalPool` (keyed by tool_id); the terminal card picks it up and
  renders live colored output. `Terminal::write_output` keeps a
  persistent vte parser so escape sequences split across chunks parse
  correctly. A cap (32) evicts the oldest display terminals into the
  styled-output cache, which the card uses for static colored rendering.
- Classic blocking commands in GPUI run through
  `command_executor::PtyCommandExecutor` on a backend PTY. Since blocking
  commands can never receive input, pagers are disabled for them
  (`PAGER=cat`/`GIT_PAGER=cat`) so PTY-detecting tools like git don't
  hang waiting for a keypress; interactive sessions keep pagers enabled.
- **Sandboxed blocking commands are no special case**: when restrictions
  apply, `SandboxedCommandExecutor` prepares its seatbelt spec via
  `prepare_pty_spawn` and runs it through the same driver (see below):
  on a PTY with a callback, on pipes without one (format-on-save).
- The display terminal for a card is created **eagerly at spawn**, not on
  first output: both the blocking runner (via
  `StreamingCallback::on_terminal_attached`) and session mode emit a
  `DisplayFragment::ToolTerminal` right after spawning, which GPUI turns
  into `UiEvent::AttachToolTerminal` → `pool::ensure_display_terminal`.
  A silent command (e.g. `sleep 20`) therefore shows a running terminal
  card — with elapsed time and a working stop button — instead of a
  "Starting…" skeleton. As a fallback (e.g. the attach signal was lost to
  stream lag), the skeleton itself renders a stop button while the tool
  is running locally.
- Process exit is propagated to the display-only terminal so the card can
  stop the running spinner/stop button (the display terminal has no PTY
  event loop, so it never learns of the exit on its own). Both transports
  signal it: session mode via `TerminalOutputSink::on_exit` (driven from
  `PtySession`'s exit waiter, so even a background process the agent never
  polls again updates its card), classic blocking via
  `StreamingCallback::on_terminal_exit` — which the blocking runner fires
  on **every** path (normal exit, cancellation, timeout) so a card never
  keeps spinning. Both funnel through
  `UserInterface::stream_terminal_exit` → `DisplayFragment::ToolTerminalExited`
  (published directly, bypassing the in-flight buffer like the raw output),
  which GPUI turns into `Terminal::set_exit_status`.
- The terminal card's **stop button** interrupts the real backend process
  (the pool terminal is display-only, so writing to it is a no-op). The
  click routes through `SessionService::interrupt_terminal(session_id,
  tool_id)`, which sends Ctrl-C to a background `PtySession` via
  `PtySessionManager::interrupt_by_tool_id`, or — for a classic blocking
  command whose PTY lives in the executor — sets a per-tool cancel flag
  (`TerminalInterrupts`, on the session instance) that the executor polls
  via `StreamingCallback::should_continue` and then interrupts.
- The user's **Stop** of the whole run reaches a blocking command the same
  way: `should_continue` also turns false once the run's token
  (`ToolContext::cancellation`) is cancelled, and the streamer's
  `StreamingCallback::stop_signal` wakes the executor at once. The card's
  flag is polled every 200 ms. The result is marked `stopped` and tells
  the model the user stopped the command; `output` is what it printed
  until then.
- A `write_stdin` wait (up to 5 minutes for a poll) ends at the run's
  Stop with the output that arrived so far
  (`PtySession::collect_output_until`); the result says the user stopped
  the wait. The session itself keeps running — it is a background process
  by design, and only the terminal card's stop button (or a Ctrl-C sent by
  the agent) interrupts it. Session mode's initial 5-second wait in
  `execute_command` ends at the Stop the same way: the process goes to
  the background at once, and the result carries its `session_id`.

## Commands that run to their end (blocking mode)

Every executor behind blocking `execute_command` (and format-on-save, which
calls `CommandExecutor::execute`) ends a command the same way:

| | Local executors (`PtyCommandExecutor`, `DefaultCommandExecutor`, `SandboxedCommandExecutor`) | ACP client terminals (`ACPTerminalCommandExecutor`) |
|---|---|---|
| Runs on | `PtySession`: a PTY (with a callback for terminal cards) or plain pipes, stdin closed, its own process group | the client's terminal (`terminal/create`) |
| Timeout | 5 minutes (`command_executor::DEFAULT_TIMEOUT`) | the same |
| Timeout or Stop | Ctrl-C, up to 1 s to exit, then SIGKILL to the process group (also children that outlived the shell), up to 0.5 s for the last output | `terminal/kill`, `terminal/output`, `terminal/release` (each request limited to 1 s) |
| Result | output so far, `CommandOutput::interruption` = `Timeout` / `Stop`; `execute_command` renders "Timed out after N s" / "Stopped by the user" | the same |
| Call dropped | process group killed | `terminal/release` sent, which kills the command |
| Exit by itself | result with exit code; background children it started keep running | the same; the terminal is released |
| Output kept | first and last 8 MiB (`MAX_OUTPUT_BYTES`), a note `[... N bytes omitted ...]` in between; streaming to the card is complete | what the client keeps (1 MiB, the end), noted when it cut the start |
| Decoding | a character split between reads stays whole, invalid bytes become U+FFFD | decoded by the client |

The local executors share one loop, `command_executor::driver::run_to_end`;
they differ only in the argv (seatbelt or not) and PTY vs pipes. The ACP
executor cannot use it (the process lives in the client, which offers no
interrupt and keeps the output itself) and shares the decision when to end
a command, `command_executor::wait_for_interruption`. A stopped command
returns well within the 3 seconds after which the agent loop abandons a
tool (`STOP_GRACE` in `agent_core`). Sub-agents run commands through
`DefaultCommandExecutor` (sandboxed when the policy asks for it) with the
same callback, so the parent's Stop and the timeout reach them too.
