# Session lifecycle and the sidebar inbox

The GPUI sidebar is an inbox, not a file tree. It answers "what wants
something from me" first and "where are my sessions for project X" second.
This document describes the model behind it and where the pieces live.

## Model

Two questions are kept apart on purpose.

**What is the session doing?** The `SessionStatus`
(`code_assistant_core::session::lifecycle`) is derived from the live
`SessionActivityState` plus whether a tool permission request is open:

| Status             | Derived from                                   | Row treatment            |
|--------------------|------------------------------------------------|--------------------------|
| `NeedsApproval`    | an open `RequestToolPermission`                | warning icon and label   |
| `Working`          | `AgentRunning`, `WaitingForResponse`           | spinner, recedes         |
| `RateLimited`      | `RateLimited { .. }`                           | spinner, recedes         |
| `Scheduled`        | `Idle` with a wakeup still to fire             | alarm clock and fire time, recedes |
| `Failed`           | `Errored { .. }`                               | danger icon and label    |
| `RunningElsewhere` | `RunningExternally` (foreign agent lock)       | lock icon, recedes       |
| `Ready`            | `Idle`                                         | no label                 |

`Ready` is the unlabelled resting state: an idle agent waiting on the user,
whether it finished, asked a question, or failed to start. Colour is
reserved for "act now" (approval), "in motion" (working) and "broken"
(failed).

**Does it need me?** A session is *unread* when its `updated_at` is newer
than the user's last visit. Visits are recorded by
`SessionService::load_session` (showing a session is visiting it) and by
the frontend when the viewed session's agent goes idle under the user's
eyes. A session that was never visited counts as read, so the mark means
something after an upgrade. An unread ready row keeps a strong title and a
dot; a read ready row recedes.

`SessionStatus::should_recede` combines the two: busy rows recede because
they need nothing, ready rows recede once read, approval and failure never
recede.

## Settlement

Finished work leaves the inbox by *settling*. Nothing is deleted: a
settled session stays in its project's folder and comes back on request
(hover action "Un-settle"). Three routes:

- **Manual** — the row's hover action "Settle".
- **Inactivity** — no activity (`updated_at`) for
  `auto_settle_after_days` days; default 14, `0` turns the rule off.
- **Branch merged** — the session works on a branch (see below) and that
  branch is merged: either the host reports its pull request as merged, or
  `git::GitRepository::is_branch_merged` finds it merged locally. The local
  check recognises fast-forward and rebase merges by ancestry and squash
  merges by comparing the branch's diff against the base patch-wise
  (`git cherry`). The base is `origin/HEAD`'s target when the remote
  declares one, otherwise `origin/main`, `origin/master`, `main`, `master`.
  A session on the base branch itself never settles by this rule.

Busy sessions never settle. **Un-settling** records `unsettled_at`; the
automatic rules then wait for activity newer than that moment, so a session
the user deliberately keeps does not sink again the next day. An un-settled
session re-anchors at the top of the inbox.

The rules are evaluated in two steps. `SessionManager::settle_inactive`
applies what needs no lookup — inactivity, and a pull request already known
to be merged — to every candidate in one write and asks the views to reload
their list once. `backend::SessionBackend::start` runs it before the
service handles its first command, so a long-unused store does not paint a
thousand rows that then settle one by one. `SessionService::sweep_lifecycle`, run by
`lifecycle::run_lifecycle_sweeper` at startup and every ten minutes while a
frontend is open, calls it again and then handles the rest: it refreshes
pull requests and runs the git merge checks outside the session lock and
settles those sessions one by one. An inactivity settlement is dated by the
session's last activity, so a settled row's date reads as "when work
ended"; a merge settles at the time it was noticed. Several processes sweeping at
once is harmless: writes are idempotent and locked.

## Branch and pull request

A session is associated with a branch in two ways:

- **Explicitly**, when it is switched to or created in a worktree
  (`SessionManager::set_session_worktree` sets `SessionConfig::branch`).
- **By observation**, after a run: `record_observed_branch` reads the branch
  checked out in the session's project and keeps it when the session has
  none yet and it is not the base branch. So a session that ran
  `git checkout -b feature/x` in the main checkout learns its branch at the
  end of that run. The first observed branch sticks; the user switching the
  checkout later does not relabel old sessions.

`ChatMetadata::branch` mirrors the config field for the sidebar.

The pull request behind the branch is read through the `github` crate's
client (`session::pull_request::read_branch_pull_requests`) and stored as a
`PullRequestSnapshot` (number, url, title, open/draft/merged/closed, review
decision, checks verdict) in the lifecycle record. The repository comes
from the checkout's `origin` remote (else the first GitHub remote). It is
refreshed after each run of the session and by the sweep for every
unsettled session on a branch: one batched `PullRequestSummary` request for
all sessions whose pull request is known, a lookup by branch for the others
(and for a known one that is gone or now has another head), then one more
batch for what that found. The token comes from `GH_TOKEN` / `GITHUB_TOKEN`
or `gh auth token`; without one, the reads fail and sessions show only their
branch. See [pull-request-view.md](pull-request-view.md) for the client.

## Storage

Lifecycle records never touch the session file: a visit must not rewrite a
multi-megabyte conversation. They live in `sessions/lifecycle.json`, a map
from session id to `SessionLifecycle`, guarded by `lifecycle.lock`, with
the same read-modify-write discipline as `metadata.json`
(`FileSessionPersistence::update_lifecycle`). Deleting a session removes
its record. The rules live in `<config_dir>/lifecycle.json`
(`LifecycleConfig`), editable under Settings → General.

## Event flow

- `UiEvent::UpdateSessionLifecycle { session_id, lifecycle }` is published
  for every change and forwarded to the sidebar regardless of which session
  is viewed.
- `SessionService::list_session_lifecycles` delivers the full map alongside
  `list_sessions` when the frontend refreshes its list.
- `RequestToolPermission` is now kept per asking session in the GPUI
  frontend whichever session is viewed, so the sidebar can flag it; the
  prompt itself still renders only in the asking session.

## Sidebar layout (GPUI)

The sidebar has two views of the same sessions, switched in its header.
The **Active** view is the inbox; the **Projects** view answers "where
are my sessions for project X" and is where settled sessions are found.

```
[Active│Projects]        [💬+] [📁+]   ← view switch, new session, new project
  ⛉ Title                      2m
    project · Needs approval
  ◌ Title                     14m
    project · Working
  ⑂ Title                    ●  1d    ← open pull request, unread
    project · #220 feature/x · approved
  ⌥ Title                        3d    ← branch without a pull request
    project · feature/y
```

**Inbox.** Every unsettled session. A session enters at the top, newest
first by creation time; one the user un-settles enters at the top again.
After that only the user moves a session, by dragging its row onto
another; a line above or below the target shows where it lands. The order
persists in `ui-settings.json` (`sidebar.inbox_order`,
`sidebar/session_order.rs`); a session that leaves the inbox leaves the
stored order. Until the first complete session listing has arrived (the
session loaded at startup can come first), no session leaves it. Activity
changes emphasis, not position. When nothing is
left, a link leads to the projects view.

**Projects.** A folder per project, holding all its sessions, settled ones
receding, most recently updated first; five show before "Show more".
Sessions without a project come last under "No project". Folders keep a
stable order (`sidebar/project_order.rs`): a project seen for the first
time goes to the top, the first start orders by activity, and otherwise
only the user moves a folder, by dragging it onto another; a line above or
below the target's block shows where it lands. A collapsed
folder carries a dot for the most urgent thing inside: approval, failure,
or an unread session. A folder's hover actions start a session in it and,
for a temporary project, save it to projects.json. Rows leave out the
project name here.

The switch is drawn in `sidebar/view_switch.rs` rather than with
gpui-component's segmented tab bar, which paints its active segment from
the global background token and disappears on the header in dark mode; its
pill slides on the same spring. The view, the collapsed folders and the folder order persist in
`ui-settings.json` (`sidebar`). The stored order may name projects that
are gone; they are skipped and keep their place should they return.

**Header buttons.** The speech bubble opens a popover
(`sidebar/project_picker.rs`) with a search field and the projects in the
folder order, "No project" last. Typing filters, Up/Down and Enter pick,
Escape closes; the chosen project starts a session. The surface opens with
the same 150ms fade-and-slide gpui-component gives its Select dropdowns;
that motion is crate-private there, so the picker mirrors it. The folder
button adds a project. Both work in either view. A project scope filter
on the inbox was tried and dropped: a filter that stays on hides exactly
the cross-project attention the inbox exists for.

The left column of a row shows the status glyph while the agent is busy or blocked
(shield: approval, alert: failed, spinner: working, lock: elsewhere) and
otherwise the git glyph: pull request open (green), draft (grey), merged
(violet), closed (red), or a plain branch (violet). Clicking a pull request
glyph opens it. The title wraps onto up to two lines and ends in an
ellipsis after that. The subtitle names the project, then the status, or the
branch with its pull request number and what the pull request waits for
(checks failing, changes requested, approved). An unread row shows a dot
before the date.

## Deferred

- Snooze and pinning of sessions.
- Per-session opt-out from automatic settlement (un-settle covers the
  common case).
- Only GitHub pull requests; GitLab and others show the branch alone.
- A branch observed after a run is never replaced; a session that moves to
  a second branch keeps the first.
- The terminal frontend lists sessions as before; it reads the same
  lifecycle data if it wants to.
