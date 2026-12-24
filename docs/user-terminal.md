# The user's terminal

Next to a session, the right panel has a **Terminal** view: a shell in the
session's project directory that the *user* types into. The agent cannot
type there, but it sees what happens and can hand the user commands to run.

## What the agent sees

- **Commands the user runs on their own** are collected and reach the agent
  with the next message of the session (the user's own message, or any
  notification that starts a turn), as an injected `<user-terminal>` block:
  each command line with its exit code, duration, working directory and
  output (cut to its start and end). They never start a turn themselves.
  The transcript does not show the block (`crate::injection`).
- **Suggested commands**: the `suggest_command` tool shows a card with the
  command, why, and a *Run in terminal* button. The button opens the
  terminal and runs the command there (typed over whatever is at the
  prompt; bracketed paste keeps a multi-line command one command line).
  Nothing runs without the click. When it finishes, the agent gets a notification that starts a turn like a monitor
  event (queued while a turn runs):

  ```
  [terminal] cargo publish --dry-run
  The user ran the command you suggested in their terminal.

  $ cargo publish --dry-run
  (exit code 0, 12s, in /path/to/project)
  <output>
  ```

  The first command that finishes after the insertion counts as the
  suggestion's result; an edited command is reported as such. The card
  shows the exit code once it ran.
- The panel's header says whether the agent sees the commands; the user can
  switch it off for the commands they run on their own (suggested commands
  still report back).
- Full-screen programs (editors, pagers) are reported without output.

`suggest_command` is registered only where a human can click the card (the
GPUI frontend, like `ask_question`).

## How commands are recognized

The shell starts with integration hooks that print invisible markers around
every command, the ones other terminals use (FinalTerm's OSC 133, VS Code's
OSC 633): prompt start, the command line, output start, exit code, working
directory. The user's own configuration loads as usual; the hooks are added
after it:

- **zsh**: `ZDOTDIR` points at wrapper dotfiles that source the user's own
  (`.zshenv`, `.zprofile`, `.zshrc`, `.zlogin`) and give `ZDOTDIR` back at
  the end.
- **bash**: `--rcfile` names a file that reads the login files bash would,
  then installs a `PROMPT_COMMAND` and a `DEBUG` trap.
- Other shells start without hooks: the terminal works, but commands are not
  reported.

The shell is the user's login shell (`$SHELL`) unless *Settings → General →
Terminal shell* names another (`<config_dir>/terminal.json`,
`UserTerminalConfig`); it applies to terminals started afterwards.

`session::user_terminal::integration` reads the markers from the raw output
(`MarkerScanner`, sequences may be split across chunks) and turns them into
finished commands (`CommandTracker`); the output is cleaned for the model
(escape sequences removed, progress bars reduced to their last state).

## Architecture

- **Core** (`code_assistant_core::session::user_terminal`): one
  `UserTerminal` per session, kept by the `SessionManager` and closed when
  the session is deleted. It runs the shell on a `PtySession` (which no
  longer answers cursor queries itself here — the emulator does — and can be
  resized). Every output chunk goes to a replay buffer, to the connected
  frontend, and through the scanner.
- **Service**: `SessionService::open_user_terminal` (start or reconnect;
  returns a `UserTerminalConnection` with the replay, a channel of updates,
  and a handle for input and resizes that bypasses the command queue for
  latency), `run_suggested_command`, `set_user_terminal_sharing`,
  `close_user_terminal`. Finished suggestions are published as
  `UiEvent::SuggestedCommandFinished` and delivered with
  `inject_notification`.
- **GPUI** (`main_screen/right_panel/user_terminal.rs`): an alacritty
  emulator in "remote" mode (`terminal::TerminalBuilder::new_remote`): it is
  fed the raw output and sends keys, its replies to the shell's queries and
  size changes to a `terminal::RemotePty`. Special keys are mapped in
  `terminal::keys`; typed text and what an input method composes (dead keys,
  Option characters) come through the platform text input
  (`EntityInputHandler`). The app's global Escape and Shift/Alt-Enter
  bindings are claimed by the terminal while it is focused. Dragging selects
  text (double click: words, triple click: lines, Shift-click extends), using
  the emulator's own selection (`Terminal::start_selection`); the app's Copy
  action (⌘C, Ctrl-C elsewhere) copies it, and without a selection passes the
  key on, so Ctrl-C still interrupts. Typing clears the selection. Terminals
  stay connected while the app runs, across session switches.
- The `suggest_command` card (`tool_cards/suggest_command_card.rs`) sends a
  `RunInTerminalRequest` on an app-wide bus (`shared::run_in_terminal`) that
  the main screen turns into opening the panel and inserting the command.

Terminals are not persisted: they end with the app.
