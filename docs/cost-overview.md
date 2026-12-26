# Cost overview: token usage and what it cost

*Settings → Costs* shows the tokens the conversations' LLM requests (and
voice mode) used in a day, week or month of local time, or what they cost:
the total, a stacked bar per hour (day) or day (week, month), and a table of
the conversations that contributed, sortable by tokens, cost or title.
Clicking a row opens the conversation.

A cost exists only for requests that have one, either reported by the
provider's API or computed from prices the user configured for the model.
Totals say what they cover, e.g. `$0.25 reported · $1.00 from configured
prices · 50% of tokens without cost`.

## The view

- **Tokens | Cost**, next to Day / Week / Month, switches what everything
  counts. *Tokens*: the bars, the headline total and the default order are
  tokens. *Cost*: the bars show the cost per hour or day, the headline total
  is the known cost, and the table is ordered by cost, with the rows that
  have no cost at all last (showing `—`) whichever way it is sorted. The
  note on the share of tokens without a cost stays, so a partial total is
  not taken for the whole; configured costs keep their `*`, totals missing
  some cost their `+`.
- **Stacked bars** by kind of token: input, output, cache read, cache write,
  each in its own theme chart color (`chart_1`…`chart_4`, which the light
  and dark themes both define). In cost mode a part is the configured cost
  of that kind, as computed from the stored prices; reported costs carry no
  split by kind and are a part of their own (*Reported*, `chart_5`), as the
  tooltip says. A bar's tooltip lists each shown part's value.
- **Legend filters**: clicking a kind in the legend under the chart leaves
  it out of the bars, the totals, the table's token and cost columns and
  the shares (its own column shows `—`); one kind always stays on.
  Reported costs cannot be split and stay whole.
- The mode and the kinds shown are kept while the app runs: the section
  lives as long as the settings screen. They are not written to disk (the
  UI-state store holds per-session state only).
- Amounts are US dollars; the symbol and the format live in one place,
  `costs_section::format_cost` (`CURRENCY_SYMBOL`).

Code: `crates/code_assistant_core/src/usage/` (recording, index, report),
`SessionService::cost_report` and `record_voice_usage`
(`session/service/costs.rs`), configured prices in
`llm::capabilities::pricing` and `ModelConfig::pricing`, the section in
`crates/ui_gpui/src/settings_screen/costs_section.rs`.

## What is recorded

Every answer an LLM client gets on behalf of a session is recorded with the
time it arrived, the source, the model key, the four token counts the
provider reported (uncached input, output, cache reads, cache writes) and a
cost if there is one:

| Source | What | Where it is metered |
|--------|------|---------------------|
| `agent` | The session's agent, with its compaction, `/new` and `/handoff` summaries and idle handoffs | `SessionManager::start_reserved_agent_for_session` wraps the run's client |
| `sub_agent` | Sub-agents the agent started, foreground or background | `DefaultSubAgentRunner::build_agent`; counted for the parent session |
| `reviewer` | The auto-mode reviewer judging the session's tool calls, with its own model | `LlmToolCallReviewer` |
| `voice` | Voice mode's realtime model, which belongs to no session | `VoiceAgent` on `response.done` |

All frontends start runs through the manager, so GPUI, the terminal UI and
ACP are covered alike. Answers without usage (a stream cut off, a cancelled
request) are not recorded; the provider may still have billed them.

Voice mode reads `response.usage` of every `response.done` event
(`llm::realtime::RealtimeUsage`; its `input_tokens` include the cached
ones, text and audio together). It shows as a row named *Voice*, which
opens nothing. The realtime API reports no cost, so voice counts with tokens
unless its model (`<provider>/<model>` of `voice.json`) has configured
prices.

## Where the cost comes from

Per request, in this order:

1. **Reported** — the cost the provider's API returned with the usage,
   parsed into `llm::Usage::cost`. Of the supported providers only
   OpenRouter sends one: `usage.cost` on every Chat Completions and
   Responses answer (streamed in the last chunk), in OpenRouter credits,
   which are US dollars. No request field is needed for it. Anthropic,
   OpenAI, Vertex, AI Core, Ollama and the realtime API report tokens only.
2. **Configured** — computed when the request is recorded from the model's
   `pricing` in `model-selection.json` (see below), and stored with the
   prices used, so later price changes do not rewrite history. The UI marks
   these costs with `*`.
3. **None** — tokens only; the cost cell shows `—`, and a total that is
   missing some shows `+` and the share of tokens without a cost.

There are no built-in prices: list prices change, and proxies, contracts
and regional endpoints bill differently.

## Configured prices

A model's entry in `model-selection.json` may carry a `pricing` block, in
US dollars per million tokens:

```json
{
  "models": [
    {
      "provider": "anthropic-main",
      "id": "claude-sonnet-5-5",
      "pricing": { "input": 3, "output": 15, "cache_read": 0.3, "cache_write": 3.75 }
    },
    {
      "provider": "openai-chatgpt",
      "id": "gpt-6.1-sol",
      "pricing": {
        "input": 2, "output": 10, "cache_read": 0.2,
        "long_prompt": { "above_tokens": 272000, "input": 4, "output": 15, "cache_read": 0.4 }
      }
    }
  ]
}
```

- `input` and `output` are required; `cache_read` and `cache_write` default
  to the input price.
- `long_prompt` (optional) applies to a request whose prompt (input plus
  cache reads and writes) is longer than `above_tokens`, as some models
  charge.
- `ConfigurationSystem::model_pricing(key)` finds the entry by key or name.
  An entry imported from an old `models.json` keeps its `pricing`. The
  ledger rereads the configuration at most every 30 s.
- A reported cost always wins over configured prices.

## Where it lives

```
sessions/
  usage-index.json                 aggregate index (a cache)
  usage-voice.jsonl                voice mode, one line per response
  <project-slug>/<date>-<NNN>/
    usage.jsonl                    one line per request
    usage.lock                     serializes the backfill across processes
```

The usage files are append-only, one JSON object per line:

```json
{"t":"request","at":1766570400123,"source":"agent","model":"anthropic-main/claude-sonnet-5-5",
 "input":1200,"output":800,"cache_read":95000,"cache_write":3000,"cost":0.0549,
 "cost_source":"configured","price":{"input":3.0,"output":15.0,"cache_read":0.3,"cache_write":3.75}}
{"t":"request","at":1766570460000,"source":"sub_agent","model":"openrouter/some-model",
 "input":5000,"output":300,"cache_read":0,"cache_write":0,"cost":0.0021,"cost_source":"reported"}
{"t":"backfilled","at":1766570500000}
```

- The [`UsageMeter`] wrapping a client hands each answer's usage to the
  [`UsageLedger`] and returns at once; a writer thread prices it (if
  needed) and appends the line, so streaming never waits for the disk.
- A line is appended in one write and every line ends with a newline; a
  last line without one was cut off by a crash and is dropped when reading.
  Lines that do not parse (a newer version's) are skipped.
- A sub-agent transcript's ID (`<parent>/sub-agents/<n>`) records into the
  parent's file. A session whose folder is gone is not written again.

## The index and queries

`UsageLedger::report(period, tz)` (through `SessionService::cost_report`,
off the async workers) first brings `usage-index.json` up to date:

- Per session, and for voice mode, it keeps the usage summed per quarter
  hour (UTC), model, source and cost source (configured costs also per
  kind of token), with the size and modification
  time of the usage file it was read from. Every time zone's offset is a
  multiple of 15 minutes, so a slot never spans two local hours or days.
- A query stats each usage file and re-reads only those whose stamp
  changed; then it sums the slots of the period in the local time zone. A
  missing or unreadable index is rebuilt from the usage files.
- Titles and projects come from `metadata.json`. A deleted conversation's
  usage goes with its folder: the next query drops it from the index, and
  the periods it was in show less from then on.

## Backfill

Assistant messages have carried their usage in the journal for long, so
the overview covers older conversations too. The first time the index meets
a session whose `usage.jsonl` has no `backfilled` line, it reads the journal
(tool results stay unread) and its sub-agent transcripts, and appends their
assistant messages' usage as records marked `backfilled`, with the cost the
message's usage holds if the provider reported one, else priced at the
model's configured prices at that time (marked configured), else tokens
only; then the `backfilled` marker. Messages from the first live record on
are left out, so nothing counts twice; the marker makes it happen once, and
`usage.lock` keeps two processes from doing it at the same time.

What the backfill cannot know: which model answered when the session
switched models (it takes the current one), auto-mode reviews, and usage of
sub-agents that kept no transcript. The first query after an update reads
every journal once, which can take seconds for a large archive; the section
shows "Reading usage…" meanwhile.

## Open ends

- Server-side tool fees (web search per call) and long-lived cache storage
  are not in the token counts.
- Voice mode's audio tokens are priced differently from text by OpenAI;
  configured prices apply one rate to both.
- Export (CSV), budgets and per-project totals.

[`UsageMeter`]: ../crates/code_assistant_core/src/usage/ledger.rs
[`UsageLedger`]: ../crates/code_assistant_core/src/usage/ledger.rs
