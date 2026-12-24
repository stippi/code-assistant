# Cost overview: token usage and what it cost

*Settings → Costs* shows what the conversations' LLM requests used and cost
in a day, week or month of local time: the total, a bar per hour (day) or
day (week, month), and a table of the conversations that contributed,
sortable by cost, tokens or title. Clicking a row opens the conversation.

Code: `crates/code_assistant_core/src/usage/` (recording, index, report),
`SessionService::cost_report` (`session/service/costs.rs`), prices in
`llm::capabilities::pricing` and `catalog.json`, the section in
`crates/ui_gpui/src/settings_screen/costs_section.rs`.

## What is recorded

Every answer an LLM client gets on behalf of a session is recorded with the
time it arrived, the source, the model key and the four token counts the
provider reported (uncached input, output, cache reads, cache writes):

| Source | What | Where it is metered |
|--------|------|---------------------|
| `agent` | The session's agent, with its compaction, `/new` and `/handoff` summaries and idle handoffs | `SessionManager::start_reserved_agent_for_session` wraps the run's client |
| `sub_agent` | Sub-agents the agent started, foreground or background | `DefaultSubAgentRunner::build_agent`; counted for the parent session |
| `reviewer` | The auto-mode reviewer judging the session's tool calls, with its own model | `LlmToolCallReviewer` |

All frontends start runs through the manager, so GPUI, the terminal UI and
ACP are covered alike. Answers without usage (a stream cut off, a cancelled
request) are not recorded; the provider may still have billed them.

Not recorded yet: voice mode (the realtime API reports usage per response,
but audio tokens have prices of their own), and anything outside a session.

## Where it lives

```
sessions/
  usage-index.json                 aggregate index (a cache)
  <project-slug>/<date>-<NNN>/
    usage.jsonl                    one line per request
    usage.lock                     serializes the backfill across processes
```

`usage.jsonl` is append-only, one JSON object per line:

```json
{"t":"request","at":1766570400123,"source":"agent","model":"anthropic/claude-opus-5",
 "input":1200,"output":800,"cache_read":95000,"cache_write":3000,
 "cost":0.0961,"price":{"input":5.0,"output":25.0,"cache_read":0.5,"cache_write":6.25}}
{"t":"backfilled","at":1766570500000}
```

- The [`UsageMeter`] wrapping a client hands each answer's usage to the
  [`UsageLedger`] and returns at once; a writer thread prices it and appends
  the line, so streaming never waits for the disk.
- The cost is computed when the request is recorded and stored with the
  price it used: later price changes do not rewrite history.
- A line is appended in one write and the file ends every line with a
  newline; a last line without one was cut off by a crash and is dropped
  when reading. Lines that do not parse (a newer version's) are skipped.
- A sub-agent transcript's ID (`<parent>/sub-agents/<n>`) records into the
  parent's file. A session whose folder is gone is not written again.

## The index and queries

`UsageLedger::report(period, tz)` (through `SessionService::cost_report`,
off the async workers) first brings `usage-index.json` up to date:

- Per session it keeps the usage summed per quarter hour (UTC), model,
  source and whether it is estimated, with the size and modification time
  of the `usage.jsonl` it was read from. Every time zone's offset is a
  multiple of 15 minutes, so a slot never spans two local hours or days.
- A query stats each session's usage file and re-reads only those whose
  stamp changed; then it sums the slots of the period in the local time
  zone. A missing or unreadable index is rebuilt from the usage files.
- Titles and projects come from `metadata.json`. A session deleted since
  stays in the index, marked deleted, so the past months keep their cost
  (until the index itself is rebuilt).

## Backfill

Assistant messages have carried their usage in the journal for long, so
the overview covers older conversations too. The first time the index meets
a session whose `usage.jsonl` has no `backfilled` line, it reads the journal
(tool results stay unread) and its sub-agent transcripts, and appends their
assistant messages' usage as records marked `estimated` (priced at the
current prices, with the session's current model), followed by the
`backfilled` marker. Messages from the first live record on are left out,
so nothing counts twice; the marker makes it happen once, and `usage.lock`
keeps two processes from doing it at the same time.

What the backfill cannot know: which model answered when the session
switched models (it takes the current one), auto-mode reviews, and usage of
sub-agents that kept no transcript. The first query after an update reads
every journal once, which can take seconds for a large archive; the section
shows "Reading usage…" meanwhile.

## Prices

USD per million tokens, from the providers' pricing pages, for the standard
tier (no batch or priority discounts, global routing):

```json
"pricing": { "input": 2, "output": 10, "cache_read": 0.1, "cache_write": 2.5,
             "long_prompt": { "above_tokens": 272000, "input": 4, "output": 15, "cache_read": 0.2 } }
```

- `cache_read` and `cache_write` default to the input price (providers that
  do not discount or surcharge them). Anthropic's cache writes are priced at
  the 5-minute rate, which the app uses.
- `long_prompt` applies to a request whose prompt (input plus cache reads
  and writes) is longer than `above_tokens`, as some models charge.
- `ConfigurationSystem::model_pricing(key)`: the selection entry's
  `pricing` in `model-selection.json`, else the catalog entry for the model
  ID or its `behaves_like`; a model no longer offered is looked up by the ID
  in its key. The ledger rereads the configuration at most every 30 s.
- Models without a price (local models, models the catalog has no checked
  prices for) are recorded with tokens only and show `—`; a total with some
  unpriced requests shows a `+`.

Prices are approximate: proxies, contracts, regional endpoints and data
residency bill differently. Set `pricing` on the model in
`model-selection.json` when yours do.

## Open ends

- Voice mode's realtime usage, and an "app" bucket for requests outside a
  session.
- Server-side tool fees (web search per call) and long-lived cache storage
  are not in the token counts.
- Export (CSV), budgets and per-project totals.

[`UsageMeter`]: ../crates/code_assistant_core/src/usage/ledger.rs
[`UsageLedger`]: ../crates/code_assistant_core/src/usage/ledger.rs
