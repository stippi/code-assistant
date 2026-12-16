# Browser tools

The agent drives a real Chromium through the browser tools in
`crates/code_assistant_core/src/tools/impls/browser/`, on top of the
`web` crate (`chromiumoxide`, i.e. the Chrome DevTools Protocol — not
Playwright). Their shape follows the computer-use style browser tools models
are trained on: read the page as an accessibility tree, act on elements by
`ref_N` or on screenshot coordinates, and look only when needed.

The history and the login design are in `docs/browser-agency-plan.md`.

## Tools

| Tool | Does | Read-only |
|---|---|---|
| `browser_navigate` | load a URL, or `back`/`forward`; opens the browser | yes |
| `browser_read_page` | accessibility tree, `- role "name" [ref_N] state` | yes |
| `browser_find` | tree lines matching a query (max 20) | yes |
| `browser_get_page_text` | main/article text, else the body | yes |
| `browser_computer` | click/type/key/scroll/hover/drag/wait, screenshot, zoom, record | no |
| `browser_form_input` | set a select, checkbox or field by ref | no |
| `browser_javascript` | run JS with REPL semantics | no |
| `browser_read_console_messages` | console, exceptions, browser log | yes |
| `browser_read_network_requests` | requests, or one response body | yes |
| `browser_resize_window` | viewport presets, phone emulation, color scheme | no |
| `browser_tabs_context` / `_create` / `_select` / `_close` | tabs | context only |
| `browser_batch` | several of the above in one call | no |
| `browser_close` | close a profile's browser | no |
| `browser_login` | human-in-the-loop login on a persistent profile | yes |
| `browser_profiles` | persistent profiles and their last login | yes |

Every tool takes an optional `profile` (default: a throwaway browser) and,
where it acts on a page, an optional `tab_id` (default: the active tab).
Together the definitions are about 12.8k characters (~3.3k tokens).

## Concepts

- **Refs.** `browser_read_page`/`browser_find` give each element a `ref_N`,
  mapped to its DOM backend node id (`web::ax_tree::RefMap`). A ref stays the
  same across reads of one document and goes stale on navigation; using a stale
  ref is a clear error asking to read the page again.
- **Coordinate frame.** `browser_computer` coordinates are pixels of the most
  recent screenshot, which reports its size. A screenshot taken with `scale`
  (or shrunk to fit the 1568 px image limit) changes the frame; `zoom` does
  not. The headless viewport is 1280×800 at device scale 1.
- **Observe on demand.** Actions return one line plus notes, no screenshot.
  Notes cover what happened around the action: dialogs answered, tabs the page
  opened, a navigation it caused.
- **Dialogs.** `alert`/`beforeunload` are accepted, `confirm`/`prompt`
  dismissed unless `browser_computer` gets `accept_dialogs: true`. An open
  dialog freezes the renderer, so it is never left open.
- **Timeouts.** Each verb is bounded (15 s, navigation 30 s;
  `web::BrowserTimeouts`); chromiumoxide's own timeout does not hold on a
  stuck renderer. A navigation whose `load` never fires is shown as far as it
  got, with a note. Calls to the browser itself are bounded too: listing
  tabs and closing a tab within 15 s, opening a tab within 30 s. Waiting
  for the browser handle counts against the limit, so a stuck call cannot
  block the calls behind it.
- **Stuck browsers.** A heartbeat asks every browser for its version every
  10 s. A browser that misses two in a row, or whose connection is gone
  (it crashed or exited), counts as unresponsive. When listing the tabs at
  the start of a call times out, the browser is asked right away instead of
  waiting for the next heartbeat. The next browser call closes an
  unresponsive browser and forgets it: a call that opens a browser starts a
  new one and says so ahead of its output, any other call fails, saying
  that the browser was closed. Its tabs are gone, but a persistent profile
  keeps what it saved on disk.
- **Tabs.** Pages the site opens (`target=_blank`, `window.open`) are adopted
  as tabs without becoming active; Chrome's initial blank tab is ignored.
  Closing the last tab closes the browser.
- **Console and network** are collected per tab in the background (last 500
  each), so they can be read after the fact.
- **Real time.** The page keeps running between calls, also while the model
  thinks. Timing-sensitive input goes in one `browser_batch`, whose steps run
  back to back (`key_down w`, `record`, `key_up w`).
- **Recording.** `browser_computer` `record` films `duration` seconds (max 5)
  and returns one contact sheet: `frames` cells (default 9, 3×3) evenly spread
  from start to end, left to right, top to bottom, each labelled `#n +0.25s`.
  The sheet starts from a screenshot of the page as the recording begins;
  after that, frames come from a CDP screencast (`Page.startScreencast`),
  which only sends a frame when the page repaints. A cell shows the last
  frame painted by its moment. Cells that look like the one before are listed
  as unchanged in the text and dimmed in the sheet. The sheet stays within the
  1568 px edge limit; `scale` shrinks its cells. It does not change the
  coordinate frame.
- **Window size for recordings.** A screencast frame shows the browser
  window, not the emulated viewport, and `--window-size` sets the outer size
  (headless Chrome reserves part of it for browser UI; its default window is
  800×600). So `record` first fits the window contents to the viewport with
  `Browser.setContentsSize`, which needs **Chrome 140 or newer**; frames are
  still cut to the viewport, and any from before the fit are dropped.

## Engine (`web` crate)

- `BrowserSession` — one launched browser and its tabs.
- `Tab` (`tab.rs`) — one page and its state: refs, screenshot frame, dialogs,
  console/network log (`page_log.rs`), and every page verb.
- `recording.rs` — contact sheets: which frame each cell shows, layout, and
  a built-in 5×7 bitmap font for the labels (pure, unit-tested).
- `ax_tree.rs` — the accessibility tree, read through a raw CDP command with
  lenient structs, and its rendering (pure, unit-tested).

## `web_fetch` and `web_search`

These tools (group `web`, see `docs/builtin-tool-toggles.md`) are not
browser tools and work with the `browser` group off.

- `web_fetch` renders the page in Chrome: `web::fetch_page` opens a
  throwaway headless `BrowserSession` of its own for each call — not the
  agent's browser, so no shared cookies or profile and nothing in the browser
  panel — loads the URL in its tab, reads the HTML of the first
  `main, article, #content, .content` element (else the body), closes the
  browser, and converts the HTML to Markdown (`fetch.rs`). The tab's limits
  apply (navigation 30 s, reading 15 s) and dialogs are answered, so a page
  that never loads or hangs ends in an error naming the step that timed out.
- `web_search` starts no browser: `web::SearchClient` sends one HTTP request
  to DuckDuckGo's HTML result page (30 s timeout) and parses it
  (`search.rs`). DuckDuckGo's bot check is reported as `SearchBlocked`.
