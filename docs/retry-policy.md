# Retrying failed requests

A failed LLM request is sent again under one policy, `llm::RetryPolicy`,
stored in `<config_dir>/retry.json` and edited under *Settings → General →
Failed requests*:

```json
{
  "max_retries": 5,
  "max_delay_secs": 300
}
```

- `max_retries` bounds the retries of one request; after the last one the
  session fails and shows the error.
- `max_delay_secs` bounds the wait before a retry, also when the provider asks
  for a longer one (`retry-after`, rate limit reset headers). Below one second
  it counts as one, so retries never follow each other back to back.

Missing fields take the defaults shown above. A changed policy applies to the
next request a session starts: clients and the agent's hooks are created per
run.

## Two places retry

- **The LLM clients** (`llm::utils::handle_retryable_error`) retry what fails
  before an answer streams: rate limits (wait taken from the provider's
  headers, else a minute, doubled per retry), transient authentication
  errors, overloaded, unreachable or failing servers (one second, doubled per
  retry). The factory hands each client the policy
  (`LLMProvider::set_retry_policy`); only Ollama, which runs locally, does not
  retry. When a client gives up on an error it could have retried, it marks
  it `llm::retry::RetriesExhausted`. An error a provider streams after the
  response started (an `error` event or an `{"error": ...}` chunk) counts
  like the HTTP error of the same kind (`utils::stream_error`): a numeric
  code like that status, a named type or code like in the Responses table
  (`responses::error::response_error`), a bare message as a server error.
- **The WebSocket Responses client** follows the same policy. An error frame
  counts like the HTTP status it carries (a 429 waits as long as the frame
  names, from its `retry-after` header or "try again in …"), the error code
  is classified like in the HTTP client (`responses::error::response_error`),
  and a closed, failed or silent connection counts as a network error. Every
  retry opens a new connection. Three reasons to start over are not the
  provider failing and a new connection resolves them: the server no longer
  knows the previous response the input chains to
  (`previous_response_not_found`), events of an abandoned response are still
  arriving, or the connection limit is reached. The first of these in a
  request reconnects at once and sends the full input without counting as a
  retry; a second one counts like a broken connection.
- **The agent loop** (`code_assistant_core::plugins::DefaultRecovery`) retries
  what the clients do not: a broken or stalled stream and an empty answer
  (`agent_core::types::EmptyResponse`). When the connection breaks or goes
  silent after part of an answer was streamed, the clients do not send the
  request again themselves, since the answer would stream a second time into
  the same view. The HTTP clients' chunk stream turns such a break into a
  plain error; a client that sees a transient provider error after output
  (`utils::retry_unless_streamed`) marks it `llm::retry::FailedAfterOutput`.
  Either way the agent loop discards the partial output and retries. It starts at two seconds, doubling.
  An error marked `RetriesExhausted` is not retried again here, so the retries
  of the two places never multiply.

While waiting, the session shows `RateLimited` (countdown) or `Retrying`
(reason and `attempt/max`).

## Empty answers

An answer without any content is a failed request
(`agent_core::types::EmptyResponse`): otherwise nothing would be recorded,
the history would still end in the user's message or the tool results, and
the session would show *Resume* without an error. The agent loop retries it
under the policy and fails visibly when the retries run out. An empty answer
at the output limit is the exception, see below.

## Answers cut off at a limit

Every client reports why an answer ended (`LLMResponse::stop_reason`,
`llm::StopReason`), mapped from the provider's own field:

| `StopReason` | Anthropic `stop_reason` | Gemini `finishReason` | Chat Completions `finish_reason` | Responses | Ollama `done_reason` |
|---|---|---|---|---|---|
| `Finished` | `end_turn`, `stop_sequence` | `STOP` | `stop` | `status: completed` | `stop` |
| `ToolUse` | `tool_use` | – | `tool_calls`, `function_call` | – | – |
| `OutputLimit` | `max_tokens` | `MAX_TOKENS` | `length` | `incomplete`, `max_output_tokens` | `length` |
| `ContextWindow` | `model_context_window_exceeded` | – | – | – | – |
| `Refused` | `refusal` | `SAFETY`, `RECITATION`, `BLOCKLIST`, `PROHIBITED_CONTENT`, `SPII`, `IMAGE_*`, `MODEL_ARMOR`, … | `content_filter` | `incomplete`, `content_filter` | – |
| `Other(word)` | anything else (`pause_turn`) | anything else (`OTHER`, `MALFORMED_FUNCTION_CALL`, …) | anything else | other incomplete reasons | anything else |

`StoppedByCallback` replaces the provider's reason when the streaming
callback ended the stream (a text dialect after a complete tool block).
`None` means the provider did not say. `Refused` only reaches the caller
with a partial answer; without one the client fails with `ProviderRefusal`.
The stop reason is not persisted: nothing needs it after a reload, and
requests are built from the messages alone.

A cut answer keeps what was streamed. The Responses API may end with
`response.incomplete` while a message or function call is still open: the
client keeps the partial item the event lists in its output, else the text
or arguments streamed so far, and never an item twice. Arguments that do not
parse stay text (`Value::String`); they go back as that text where an API
takes arguments as text (Responses, Chat Completions) and as an empty object
where the input must be one (Anthropic, Gemini, Ollama), since a session can
switch models (`llm::tool_arguments_text`, `llm::tool_input_object`).

`OutputLimit` and `ContextWindow` mean the answer was cut off
(`StopReason::is_cut_off`). The agent loop then:

- **does not run a tool call the answer ends with**
  (`runtime/output_limit.rs`). Its input may be partial, and a client may
  even hand over the input the call started with (Anthropic keeps `{}` when
  the partial JSON does not parse), so complete-looking input proves
  nothing. The call is recorded as not run, with a result that tells the
  model it was cut off and to send a shorter call; complete calls earlier in
  the answer run as usual, and every call keeps its result. In the text
  dialects the call is the last tool block of the last text block when
  nothing but whitespace follows it: a caret block without its closing
  fence (which the parser takes as complete) is not run; an unclosed XML
  block was already a parse error, which now names the limit.
- **ends the turn with a notice when the answer is text**: the answer is
  kept, and `AgentUiEvent::AnswerCutOff` (`UiEvent::AnswerCutOff`) tells the
  user why it stops mid-sentence. GPUI shows it in the banner once the run
  has ended (the session stays idle), the terminal UI in its error strip,
  and an ACP prompt ends with `StopReason::MaxTokens`. Nothing continues
  automatically; the user can ask the model to go on. A sub-agent adds the
  same note to the answer it returns to its parent.
- **fails an answer without text or tool call** (all output went into
  reasoning) with `agent_core::types::NoAnswerWithinLimit` instead of
  retrying it as an empty answer: the same request would end the same way.
  The message suggests a lower effort or a higher output limit (a `config`
  entry for the model, see `docs/model-configuration.md`).

There is no bound on how often a model may run into the limit with the same
oversized call: each round records the call as not run and asks again, like
any other failing tool call. The user stops such a loop.
