# Session-scoped wakeups

Status: design accepted, implementation in progress (2026-07-06).

## Motivation

An agent can currently only act when a user message (or `resume_session`)
starts a turn. There is no way for the agent to say "wake me in 20 minutes
and I'll check the build" or, later, "wake me when this condition holds".
Claude Code demonstrates the value of this primitive (its `ScheduleWakeup`
and `Monitor` tools): an agent that can schedule its own continuation can
self-orchestrate — kick off long-running work, go idle, and resume when
there is something to do.

Downstream, pal needs the same seam: its gateway wants to start turns
without a user message (scheduled jobs, IMAP IDLE events). The wakeup
mechanism is the generic, session-scoped foundation; durable cross-session
scheduling stays application-level (pal persists jobs itself, because its
sessions are deliberately short-lived).

## Scope and lifetime model

- **Session-scoped**: a wakeup belongs to one session. It is cancelled when
  the session is deleted. It is *not* persisted — process restart drops all
  armed wakeups. Durable scheduling is an application concern (see pal).
- **Time-based first**: v1 is `schedule_wakeup(delay_seconds, prompt)`;
  `schedule_wakeup(cron, prompt)` arms a recurring wakeup (see
  [Recurring wakeups](#recurring-wakeups)).
  Condition-based monitors (file changes, command exit, log markers) are a
  later producer feeding the same fire path; the seam is designed so they
  slot in without new session plumbing.

## Existing architecture this builds on

The runtime loop (`agent_core::AgentRuntime::run_single_iteration`) returns
on `LoopFlow::GetUserInput`; the session then sits in
`SessionManager::active_sessions` as an idle `SessionInstance` with **no
task running**. The next user message spawns a fresh turn task
(`start_agent_for_session`). `resume_session` already starts a turn against
existing history without a new user message.

So "idle-but-alive" already exists. A wakeup only needs a producer that,
at fire time, injects a message and starts a turn — exactly the path
`send_user_message` / `resume_session` take through the `SessionService`
command bus.

## Design

### WakeupScheduler

New module `code_assistant_core::session::wakeup`.

```rust
pub struct Wakeup {
    pub id: WakeupId,          // monotonic per process
    pub session_id: String,
    pub fire_at: SystemTime,
    pub prompt: String,        // what the agent asked to be told
}
```

`WakeupScheduler` is a single background tokio task owning a min-heap of
armed wakeups. It receives commands over an mpsc channel:

- `Arm(Wakeup)` — insert, recompute the next check.
- `Cancel(WakeupId)` / `CancelSession(session_id)` — remove.

The task loops on `tokio::select!` over the command channel and a timer.
No per-wakeup task spawns; one task, one timer. This mirrors the
`SessionWatcher` pattern (single observing task emitting into the core).

Deadlines are wall-clock times (`fires_at`), and the timer runs until the
soonest of them but at most `WALL_CLOCK_CHECK` (15 s) while a wakeup is
armed. Timers run on the monotonic clock, which on macOS stops while the
machine sleeps: a timer alone would fire a wakeup that came due during sleep
only as long after waking as the machine slept. Looking at the wall clock
every 15 s fires it at most 15 s after waking; wakeups due together fire
soonest first. The clock is injectable (`spawn_scheduler_with_clock`), so
tests can let it jump ahead like over a sleep.

The scheduler holds a handle to fire wakeups (see below) — installed with
the other handles by `backend::SessionBackend::start`, before the service
handles its first command.

### Fire path

On fire, the scheduler goes through the `SessionService` command bus:

1. Record in the stored `schedule_wakeup` result that it fired
   (`fired_at`, `SessionManager::mark_wakeup_fired`) and send the result's
   update to frontends.
2. Build the wakeup message: a user-role message with unambiguous framing,
   `[scheduled wakeup #{id}] {prompt}` (`wakeup_message`), so the agent and
   the transcript can tell it from a human message.
3. If the session is idle: `add_user_message` + `start_agent_for_session`
   (the `send_user_message_impl` path).
4. If a turn is running: queue it in `pending_notifications`
   (`SessionManager::queue_notification`) — the running turn picks it up at
   its next iteration as a message of its own, ahead of whatever the user
   queued in `pending_message`; no second task is spawned.
5. If the session no longer exists: drop silently.

The turn then ends naturally (`LoopFlow::GetUserInput` → task returns →
`Idle`), keeping the session idle-but-alive for the next wakeup.

### Tools

`schedule_wakeup` — registered in `register_default_tools`, offered in the
main agent scopes. Sub-agents don't get it in v1: they run to completion
inside the parent's turn, so a wakeup for "their" session would in effect
wake the parent — if that turns out useful it needs its own semantics.

- Input: exactly one of `delay_seconds: u64` (one-time, clamped to a sane
  range) and `cron: String` (recurring), plus `prompt: String`. Giving
  both or neither is an error.
- Effect: arms a wakeup for the calling session (session id from
  `ToolContext`), returns the wakeup id and resolved fire time.
- Ids are numbered per session and continue across restarts (seeded from
  the highest id in the session's history), so the model sees short ids;
  internally a wakeup is identified by session and id.
- The result records the process that armed it (`armed_by`,
  `process_instance()`). A frontend shows a wakeup armed by another process
  that never fired as lost with a restart. The text the model sees leaves
  out `fired_at`, so the conversation never changes after the fact.

`cancel_wakeup` — input: wakeup id. Cancels if still armed; for a
recurring wakeup that stops all future occurrences.

The tool reaches the scheduler handle via the `ToolContext` extensions
(same access pattern as `update_plan` reaching app services).

### Frontends

The scheduler keeps, per session, the wakeups still to fire
(`WakeupHandle::armed`) and reports every change
(`WakeupSink::armed_changed` → `UiEvent::UpdateArmedWakeups`, also part of
the session snapshot). The GPUI frontend shows an idle session with one as
`SessionStatus::Scheduled` in the sidebar and a countdown line below the
transcript, so a session that goes on later does not look finished. Such a
session never settles automatically.

### Recurring wakeups

`schedule_wakeup` with `cron` instead of `delay_seconds` arms a wakeup that
fires at every occurrence of a standard 5-field cron expression (minute
hour day-of-month month day-of-week; ranges, lists, steps, names like
`MON-FRI`, and the `croner` crate's extensions such as `L`), evaluated in
the user's local time zone. Day of month and day of week combine like in
Vixie cron: either one matching is enough. Expressions with a seconds
field, out-of-range values, and expressions that never fire are rejected
with an error the model can act on.

- The schedule is plain data on the wakeup (`WakeupSchedule { cron }`,
  serializable), carried in `ArmedWakeupInfo::schedule` and in the
  `schedule_wakeup` result (`ScheduleWakeupOutput::schedule`; `fires_at` is
  the first occurrence there).
- **Re-arming**: when a recurring wakeup fires, the scheduler computes the
  schedule's next occurrence strictly after the firing time (and after the
  occurrence that fired, so a wall clock that lags the timer cannot fire it
  twice) and keeps it armed under the same id. The armed list is published
  before the message is delivered, so frontends already show the next due
  time.
- **Missed occurrences**: because the next occurrence is computed from the
  firing time, occurrences that passed while the machine slept or the
  scheduler could not run fire once, not once each.
- **Busy session**: delivery is the same as for a one-time wakeup — queued
  in `pending_notifications` while a turn runs.
- **Message**: the frame says it is recurring and when the next one is due,
  so the agent does not arm it again:
  `[scheduled wakeup #3, recurring "0 8 * * 1-5", stays armed; next due Mon
  2026-12-28 08:00 +01:00] summarise my PRs` (`recurring_wakeup_message`;
  `parse_wakeup_message` reads both forms).
- The stored result's `fired_at` records the latest firing.
- Frontends: the tool card names the schedule and counts down to the first
  occurrence, later says when it last fired; the line below the transcript
  shows the next due time with the schedule; ACP names the schedule.
- Occurrences are computed on the wall clock, like every deadline
  (`WallClock`, which tests substitute). A machine that slept over many
  occurrences fires the wakeup once, within 15 s after it woke, and arms it
  for the next occurrence ahead.

### Interactions

- **Machine sleep**: armed wakeups do not keep the machine awake (running
  agents and monitors still hold the `SleepInhibitor`). The machine may sleep
  while a wakeup waits, even one due in 20 minutes; one that came due
  meanwhile fires within ~15 s after the machine wakes (see the scheduler
  above), a recurring one once however many occurrences it slept over.
- **Session deletion**: `SessionManager` cancels the session's wakeups
  (`CancelSession`) when a session is deleted.
- **Stop-requested / errored sessions**: firing into an errored session
  behaves like a user message would (it may un-stick it); no special case.

### Condition-based monitors

Implemented as another producer of the same inject-or-queue path: the
`monitor` tool (a command whose output lines are events) and exit
notifications for background `execute_command` jobs. See
`docs/background-monitors.md`.

## Downstream: pal's durable scheduler (for context)

pal cannot rely on session-scoped wakeups for reminders: its lanes rotate
incarnations on idle/daily reset, so "remind me tomorrow" must outlive the
session. pal therefore keeps a persistent job store (`$PAL_HOME/jobs.json`;
once / interval / daily jobs) and a gateway pass (sibling of its expiry
watcher) that resolves the lane's current session and starts a turn through
its backend seam — the same inject-and-run primitive, driven from
application code instead of the in-process scheduler. Session-scoped
wakeups and pal's jobs compose: a pal job fires, the woken agent may arm
short-lived wakeups within its incarnation to follow up on its own work.
