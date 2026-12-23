# Sessions survive a restart

Status: implemented (2026-12).

## Motivation

A session can have work going on in its background: wakeups armed with
`schedule_wakeup`, monitors watching a command, background `execute_command`
jobs and background sub-agents — and, most of all, the turn the agent is in
the middle of. All of it lives in the app's process. Quitting the app, an
update that restarts it or a crash used to end all of it silently: wakeups
were lost, monitors gone, the turn stopped mid-way and stayed that way until
the user noticed and said "continue".

Now what runs in the background of a session is recorded while it runs, and
the next start of the app picks it up again.

## What is recorded, and where

`code_assistant_core::session::restore::SessionRestore` keeps, per session:

- `turn_started_at`: set while a turn answering the user runs. Runs that are
  no turn of their own (preparing an idle handoff, opening a new context) are
  not recorded.
- `wakeups`: the armed wakeups, with their wall-clock fire time and prompt.
- `monitors`: the running monitors with description, command line, end of
  their timeout and how they were launched (`MonitorLaunch`: working
  directory, writable roots, whether the user let them run outside the
  sandbox).
- `jobs`: background `execute_command` jobs (id and command line).
- `sub_agents`: background sub-agents (id, `spawn_agent` call, title).

Each process keeps its record in a file of its own,
`<data_dir>/restore/<process>.json` (next to `sessions/`,
`FileSessionPersistence::restore_dir`), and holds an exclusive lock on
`restore/<process>.lock` for as long as it lives. The file is small and is
rewritten whenever something starts or ends — a turn starts or ends, a
wakeup is armed, fires or is cancelled, a monitor starts or stops, a job
exits, a sub-agent's result reached its session. When nothing is left, the
file is deleted. It is not a session file, so it never touches the journals.

The writers:

| What | Recorded by | Cleared by |
| --- | --- | --- |
| Turn | `SessionManager::note_turn_started` (service `append_and_run`, `start_agent_impl`, `start_agent_for_session`) | the run's end in the agent task (idle, errored or stopped), `finish_failed_setup`, `terminate_session_agent` |
| Wakeups | the scheduler (`spawn_restoring_wakeup_scheduler`) on every change | the same |
| Monitors | `MonitorHandle::with_restore` on start and stop | the same |
| Jobs | `SessionMonitors::watch_job_exit` | the job's exit |
| Sub-agents | `DefaultSubAgentRunner::start_background` | after its result was handed to the session |

Deleting a session forgets its record.

### Crash and quit alike

Nothing is written when the app quits: the record is cleared only at the
*logical* end of each thing (the turn ended, the wakeup fired). So a crash, a
force quit, Cmd-Q and the restart of a self-update all leave the same record
behind, and all of them are restored the same way. A turn the user stopped
ended — its record is cleared, and it is not resumed.

### Several processes

Another instance of the app (or the terminal UI) may run at the same time.
On startup a process only claims the files whose lock is free: their process
is gone. Claiming takes that lock, reads the file and deletes it, so two
processes starting at once never restore the same record twice. A session
another process is running right now does not get its turn resumed.

## On startup

The GPUI app opens its record before the session manager starts runs and
hands it to the manager, the wakeup scheduler and the monitor handle. After
the startup session is connected, `restore::spawn_restore` claims the
records left behind and, unless the user turned it off (below), runs
`SessionService::restore_after_restart` in the background.

First the **wakeups** of every session are armed again
(`SessionRecord::take_wakeups`, `rearm_wakeups_impl`), before anything else
is restored: one whose time passed while the app was closed fires right
away instead of waiting until the turns resumed before it ended, and all of
them are in this run's record at once, so a second restart soon after does
not lose them. They are armed again with their ids (`WakeupHandle::rearm`);
the stored `schedule_wakeup` results are taken over by this process
(`SessionManager::adopt_restored_wakeups`), so frontends show them armed
instead of lost and they are marked fired as usual. A due one fires once; in
a session whose turn is resumed below, it may start the turn, and the
restart's notes then join it.

Then the rest: sessions are restored at most three at a time, the ones
worked in last first. A session whose turn was resumed keeps its slot until that turn ended
(or for at most ten minutes), so a restart never starts dozens of turns at
once. Each session is restored by one command in its own lane: messages
that arrive meanwhile (a monitor's first event, a due wakeup) wait behind it.

Per session (`RestorePlan` decides, `restore_session_impl` does it):

1. The session is loaded; one that no longer exists is skipped.
2. **Monitors** whose timeout has not passed are started again with the
   same command, working directory and sandbox settings, keeping their id
   and the end of their timeout (`MonitorHandle::restart`). The agent is
   told so: lines printed while the app was closed were missed, and
   lines printed again may repeat events it handled already. A monitor whose
   timeout passed, or whose command cannot be started, is reported as ended.
3. **Background jobs** cannot survive (the process is gone): the agent is
   told the restart killed them.
4. **The interrupted turn** continues with a note that the app restarted
   and that a tool call may have been cut off — its result may be missing
   (the conversation then shows "No result was recorded for this tool
   call"), and it may have had partial effects.
5. The notes of 2–4 arrive as **one message**, which starts one turn:

   ```text
   [app restarted] Your turn was interrupted
   The app restarted while you were working. …

   [monitor #2 restarted] CI of PR #42
   The app restarted, so the monitor's command was started again; …

   [background job 4711 exited] npm run dev
   The app restarted, which killed it; …
   ```

   The frames parse as notifications
   (`monitor::parse_notification_messages`, kinds `AppRestarted`,
   `MonitorRestarted`), so the GPUI shows them as compact lines.
6. **Background sub-agents** are reported to the parent as failed, through
   the same path as a finished background agent
   (`deliver_sub_agent_result_impl`): `[sub-agent #3] failed: The app
   restarted while this sub-agent was running …`, naming its transcript.
   The stored `spawn_agent` result is updated, so its card shows the failure
   instead of a lost agent. Worktrees such agents left are cleaned up first
   (their changes are kept on their branches, as for any sub-agent whose
   process is gone). The parent agent restarts the work if it still needs
   it.
A session without an interrupted turn, monitor, job or sub-agent starts no
turn: restoring only its future wakeups is silent.

The restore runs right after the startup session is connected, often
before the window subscribed to the event stream, so the events announcing
the restarted monitors and armed wakeups reach nobody. Having subscribed,
the GPUI asks for them again (`SessionService::refresh_background_work`),
like it does for the MCP servers' states: the sidebar shows the sessions as
scheduled and the viewed session lists its wakeups and monitors.

### Why sub-agents are reported, not resumed

A background sub-agent's state is more than its conversation: it may have
worked in a worktree that is gone with its process, held browsers and
terminal sessions, and its result is expected by a `spawn_agent` call of a
turn that ended long ago. Continuing it from its transcript would need all of
that rebuilt, and would quietly continue work the parent may no longer want.
Telling the parent is robust: it has the instructions in its history, sees
what the transcript holds, and decides whether to spawn it again.

Foreground sub-agents are part of the parent's turn; when that turn
continues, the parent sees its `spawn_agent` call without a result and calls
it again if needed.

## Setting

*Settings → General → After a restart*: "Continue sessions after the app
restarts" (`resume_after_restart` in `<config_dir>/lifecycle.json`, default
on). Turned off, the records are still claimed at startup but dropped: all
of it ends with the app, as before. The records are still written while the
app runs, so turning it on again applies to the next restart.

## Scope

- Only the GPUI app restores sessions. The terminal UI and ACP mode run
  without a record; their wakeups and monitors end with the process.
- A monitor the user let run outside the sandbox (`ask_user_approval`) is
  started again outside the sandbox: the approval covered that monitor until
  its timeout, and the restart continues it unchanged.
- Code: `session/restore.rs` (record, claim, plan, notes),
  `session/service/restore.rs` (the restore), `session/wakeup.rs`
  (`rearm`), `session/monitor.rs` (`restart`, notes),
  `tools/impls/monitor.rs` (`spawn_monitor_process`).
