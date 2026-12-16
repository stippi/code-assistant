//! Common streaming infrastructure for LLM providers
//!
//! This module provides shared abstractions for handling streaming responses
//! from LLM providers, supporting both real HTTP responses and recorded
//! playback with identical processing logic.

use crate::ApiError;
use crate::recording::{APIRecorder, RecordedChunk};
use crate::utils::{RESPONSE_START_TIMEOUT, STREAM_IDLE_TIMEOUT, error_chain};
use anyhow::Result;
use async_trait::async_trait;
use reqwest::Response;
use std::time::{Duration, Instant};
use tracing::{debug, warn};

/// Trait for streaming chunk sources (real HTTP response or recorded playback)
///
/// This abstraction allows providers to use the same streaming processing logic
/// for both live HTTP responses and recorded playback, ensuring identical behavior.
#[async_trait]
pub trait ChunkStream: Send {
    async fn next_chunk(&mut self) -> Result<Option<Vec<u8>>>;
}

/// Real HTTP response chunk stream.
///
/// Bounds how long the stream may stay silent: up to the first chunk by
/// [`RESPONSE_START_TIMEOUT`], between later chunks by [`STREAM_IDLE_TIMEOUT`].
/// Providers send an event right away once a response starts (Anthropic's
/// `message_start`, OpenAI's `response.created` and reasoning items, even
/// those without summary), while a model may legitimately go quiet for minutes
/// in the middle of a response, e.g. while reasoning.
pub struct HttpChunkStream {
    response: Response,
    received_any: bool,
    first_chunk_timeout: Duration,
    idle_timeout: Duration,
}

impl HttpChunkStream {
    pub fn new(response: Response) -> Self {
        Self {
            response,
            received_any: false,
            first_chunk_timeout: RESPONSE_START_TIMEOUT,
            idle_timeout: STREAM_IDLE_TIMEOUT,
        }
    }

    /// Wait up to `timeout` for the first chunk instead of
    /// [`RESPONSE_START_TIMEOUT`], for servers that may take long to start
    /// (e.g. a local server loading the model).
    pub fn with_first_chunk_timeout(mut self, timeout: Duration) -> Self {
        self.first_chunk_timeout = timeout;
        self
    }
}

#[async_trait]
impl ChunkStream for HttpChunkStream {
    async fn next_chunk(&mut self) -> Result<Option<Vec<u8>>> {
        let timeout = if self.received_any {
            self.idle_timeout
        } else {
            self.first_chunk_timeout
        };
        let error = match tokio::time::timeout(timeout, self.response.chunk()).await {
            Ok(Ok(chunk)) => {
                self.received_any = true;
                return Ok(chunk.map(|chunk| chunk.to_vec()));
            }
            Ok(Err(e)) => format!("LLM stream interrupted: {}", error_chain(&e)),
            Err(_) => format!(
                "LLM stream stalled: no data received for {}s",
                timeout.as_secs()
            ),
        };
        if self.received_any {
            // Part of the answer may already be on screen; a retry would
            // repeat it, so this is a plain (non-retryable) error.
            Err(anyhow::anyhow!(error))
        } else {
            // Nothing was processed yet, so retrying is safe.
            Err(ApiError::NetworkError(error).into())
        }
    }
}

/// Decodes a byte stream as UTF-8 across chunk boundaries.
///
/// Network chunks may end in the middle of a multi-byte character (umlauts,
/// emoji); decoding each chunk on its own would fail the whole request. The
/// incomplete tail is kept and completed by the next chunk.
#[derive(Default)]
pub struct Utf8Decoder {
    pending: Vec<u8>,
}

impl Utf8Decoder {
    pub fn decode(&mut self, chunk: &[u8]) -> Result<String> {
        self.pending.extend_from_slice(chunk);
        let valid_up_to = match std::str::from_utf8(&self.pending) {
            Ok(_) => self.pending.len(),
            // `error_len() == None`: the input ends inside a character.
            Err(e) if e.error_len().is_none() => e.valid_up_to(),
            Err(e) => return Err(anyhow::anyhow!("LLM stream is not valid UTF-8: {e}")),
        };
        let rest = self.pending.split_off(valid_up_to);
        let text = String::from_utf8(std::mem::replace(&mut self.pending, rest))?;
        Ok(text)
    }
}

/// The error a streaming callback returns to end the stream early and keep
/// the answer so far, for example when a text tool dialect has seen a
/// complete tool call and wants nothing after it. Every client stops reading
/// on it and returns what streamed until then; [`is_stop_streaming`]
/// recognises it.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{reason}")]
pub struct StopStreaming {
    /// Why the stream ends, for the log.
    pub reason: String,
}

impl StopStreaming {
    pub fn new(reason: impl Into<String>) -> Self {
        Self {
            reason: reason.into(),
        }
    }
}

/// Whether a streaming callback's `error` asks to end the stream: a
/// [`StopStreaming`] anywhere in its chain, or the text a callback returned
/// for it before the type existed ("Tool limit reached", in its message or
/// any cause).
pub fn is_stop_streaming(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        cause.is::<StopStreaming>() || cause.to_string().contains("Tool limit reached")
    })
}

/// Which part of a stream a recorder keeps. Each client keeps what it
/// recorded before, so recordings stay as they were and play back alike.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Recorded {
    /// Every line (SSE `event:` lines included).
    Lines,
    /// Every `data:` line, prefix included.
    DataLines,
    /// The payload of every `data:` line.
    Payloads,
}

/// The lines of a chunk stream, decoded as UTF-8 across chunk boundaries.
/// Yields every non-empty line without its `\n`, the last one also when the
/// stream ends without a line break.
pub(crate) struct LineReader<'a> {
    stream: &'a mut dyn ChunkStream,
    decoder: Utf8Decoder,
    buffer: String,
    ended: bool,
}

impl<'a> LineReader<'a> {
    pub(crate) fn new(stream: &'a mut dyn ChunkStream) -> Self {
        Self {
            stream,
            decoder: Utf8Decoder::default(),
            buffer: String::new(),
            ended: false,
        }
    }

    pub(crate) async fn next_line(&mut self) -> Result<Option<String>> {
        loop {
            if let Some(end) = self.buffer.find('\n') {
                let line: String = self.buffer.drain(..=end).collect();
                let line = &line[..line.len() - 1];
                if !line.is_empty() {
                    return Ok(Some(line.to_string()));
                }
                continue;
            }
            if self.ended {
                let rest = std::mem::take(&mut self.buffer);
                return Ok((!rest.is_empty()).then_some(rest));
            }
            match self.stream.next_chunk().await? {
                Some(chunk) => {
                    let text = self.decoder.decode(&chunk)?;
                    self.buffer.push_str(&text);
                }
                None => self.ended = true,
            }
        }
    }
}

/// The `data:` payloads of a server-sent event stream.
///
/// Accepts `data:` with and without the space after the colon (the SSE spec
/// makes it optional) and CRLF line endings; skips other fields (`event:`,
/// `id:`, comments), empty payloads and the `[DONE]` sentinel that Chat
/// Completions and some proxies send at the end. A payload spread over
/// several `data:` lines is not joined: the providers send one per line.
pub(crate) struct SseReader<'a> {
    lines: LineReader<'a>,
    recorder: Option<(&'a APIRecorder, Recorded)>,
}

impl<'a> SseReader<'a> {
    pub(crate) fn new(stream: &'a mut dyn ChunkStream) -> Self {
        Self {
            lines: LineReader::new(stream),
            recorder: None,
        }
    }

    /// Hand what passes to `recorder`, as `recorded` names.
    pub(crate) fn record(mut self, recorder: Option<&'a APIRecorder>, recorded: Recorded) -> Self {
        self.recorder = recorder.map(|recorder| (recorder, recorded));
        self
    }

    fn tap(&self, recorded: Recorded, text: &str) {
        if let Some((recorder, wanted)) = self.recorder
            && wanted == recorded
            && let Err(e) = recorder.record_chunk(text)
        {
            warn!("Failed to record a stream chunk: {e}");
        }
    }

    pub(crate) async fn next_data(&mut self) -> Result<Option<String>> {
        while let Some(line) = self.lines.next_line().await? {
            self.tap(Recorded::Lines, &line);
            let trimmed = line.strip_suffix('\r').unwrap_or(&line);
            let Some(data) = trimmed.strip_prefix("data:") else {
                if !trimmed.is_empty() {
                    debug!("SSE line without data: {trimmed:?}");
                }
                continue;
            };
            let data = data.strip_prefix(' ').unwrap_or(data);
            self.tap(Recorded::DataLines, &line);
            self.tap(Recorded::Payloads, data);
            let payload = data.trim();
            if payload.is_empty() || payload == "[DONE]" {
                continue;
            }
            return Ok(Some(data.to_string()));
        }
        Ok(None)
    }
}

/// The payloads of a stream, one at a time: SSE data or NDJSON lines.
pub(crate) trait Payloads {
    async fn next_payload(&mut self) -> Result<Option<String>>;
}

impl Payloads for SseReader<'_> {
    async fn next_payload(&mut self) -> Result<Option<String>> {
        self.next_data().await
    }
}

impl Payloads for LineReader<'_> {
    async fn next_payload(&mut self) -> Result<Option<String>> {
        self.next_line().await
    }
}

/// Read the rest of a stream the callback stopped (see [`StopStreaming`]),
/// only for the usage that comes at its end: `take` looks at each payload
/// and says when it has what it wants. Nothing reaches the callback and the
/// content stays as it is. The chunk stream's start and idle bounds still
/// apply; a failure ends the drain without failing the answer, which is
/// complete already.
pub(crate) async fn drain_for_usage(
    payloads: &mut impl Payloads,
    mut take: impl FnMut(&str) -> bool,
) {
    loop {
        match payloads.next_payload().await {
            Ok(Some(payload)) => {
                if take(&payload) {
                    return;
                }
            }
            Ok(None) => return,
            Err(e) => {
                warn!("Stopped reading a stopped stream for its usage: {e:#}");
                return;
            }
        }
    }
}

/// Recorded chunk stream for playback
pub struct PlaybackChunkStream {
    chunks: Vec<RecordedChunk>,
    current_index: usize,
    start_time: Instant,
    fast_mode: bool,
}

impl PlaybackChunkStream {
    pub fn new(chunks: Vec<RecordedChunk>, fast_mode: bool) -> Self {
        Self {
            chunks,
            current_index: 0,
            start_time: Instant::now(),
            fast_mode,
        }
    }
}

#[async_trait]
impl ChunkStream for PlaybackChunkStream {
    async fn next_chunk(&mut self) -> Result<Option<Vec<u8>>> {
        if self.current_index >= self.chunks.len() {
            return Ok(None);
        }

        let chunk = &self.chunks[self.current_index];

        // Handle timing - either fast playback or respect original timing
        if !self.fast_mode {
            let elapsed = self.start_time.elapsed();
            let expected_time = Duration::from_millis(chunk.timestamp_ms);

            if elapsed < expected_time {
                let sleep_duration = expected_time - elapsed;
                tokio::time::sleep(sleep_duration).await;
            }
        } else {
            // Fast playback - small delay to simulate streaming
            tokio::time::sleep(Duration::from_millis(17)).await; // ~60fps
        }

        let line = format!("{}\n", chunk.data);
        self.current_index += 1;

        Ok(Some(line.into_bytes()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[test]
    fn utf8_decoder_joins_characters_split_across_chunks() {
        let bytes = "Grüße 👋".as_bytes();
        // Split inside "ü" (2 bytes) and inside the emoji (4 bytes).
        let (a, rest) = bytes.split_at(3);
        let (b, c) = rest.split_at(rest.len() - 2);

        let mut decoder = Utf8Decoder::default();
        let decoded = [a, b, c]
            .iter()
            .map(|chunk| decoder.decode(chunk).unwrap())
            .collect::<String>();

        assert_eq!(decoded, "Grüße 👋");
        assert_eq!(decoder.decode(b"").unwrap(), "");
    }

    #[test]
    fn stop_streaming_is_recognised_typed_or_by_its_old_text() {
        let typed = anyhow::Error::from(StopStreaming::new("done"));
        assert!(is_stop_streaming(&typed));
        assert!(is_stop_streaming(
            &typed.context("Failed to process streaming chunk")
        ));

        let old = anyhow::anyhow!(
            "Failed to process streaming chunk: IO error: Tool limit reached - no additional \
             text after complete tool block allowed"
        );
        assert!(is_stop_streaming(&old));
        let cause = std::io::Error::new(std::io::ErrorKind::InvalidData, "Tool limit reached");
        assert!(is_stop_streaming(
            &anyhow::Error::from(cause).context("wrapped")
        ));

        assert!(!is_stop_streaming(&anyhow::anyhow!("Stream error")));
    }

    /// A chunk stream handing out `chunks` as they are.
    struct Chunks(std::collections::VecDeque<Vec<u8>>);

    #[async_trait]
    impl ChunkStream for Chunks {
        async fn next_chunk(&mut self) -> Result<Option<Vec<u8>>> {
            Ok(self.0.pop_front())
        }
    }

    fn chunks(parts: &[&[u8]]) -> Chunks {
        Chunks(parts.iter().map(|p| p.to_vec()).collect())
    }

    async fn payloads(stream: &mut Chunks) -> Vec<String> {
        let mut reader = SseReader::new(stream);
        let mut payloads = Vec::new();
        while let Some(data) = reader.next_data().await.unwrap() {
            payloads.push(data);
        }
        payloads
    }

    #[tokio::test]
    async fn sse_reader_yields_data_payloads_in_every_framing() {
        let mut stream = chunks(&[
            b"event: a\ndata: {\"n\":1}\n\ndata:{\"n\":2}\r\n\r\n: comment\n",
            b"data: \n",
            b"data: [DONE]\ndata:[DONE]\ndata: {\"n\":3}",
        ]);
        assert_eq!(
            payloads(&mut stream).await,
            [r#"{"n":1}"#, r#"{"n":2}"#, r#"{"n":3}"#]
        );
    }

    #[tokio::test]
    async fn sse_reader_joins_lines_and_characters_split_across_chunks() {
        let event = "data: {\"text\":\"Grüße\"}\n".as_bytes();
        // Split inside "data", inside "ü", and before the line break.
        let (a, rest) = event.split_at(3);
        let (b, rest) = rest.split_at(14);
        let (c, d) = rest.split_at(rest.len() - 1);
        let mut stream = chunks(&[a, b, c, d]);
        assert_eq!(payloads(&mut stream).await, [r#"{"text":"Grüße"}"#]);

        // A chunk may also start with the rest of a character.
        let (a, b) = "data: ü\n".as_bytes().split_at(7);
        let mut stream = chunks(&[a, b]);
        assert_eq!(payloads(&mut stream).await, ["ü"]);
    }

    /// A chunk stream that breaks after `chunks`.
    struct Breaking(Chunks);

    #[async_trait]
    impl ChunkStream for Breaking {
        async fn next_chunk(&mut self) -> Result<Option<Vec<u8>>> {
            match self.0.next_chunk().await? {
                Some(chunk) => Ok(Some(chunk)),
                None => Err(ApiError::NetworkError("connection reset".into()).into()),
            }
        }
    }

    #[tokio::test]
    async fn draining_takes_what_arrives_and_ends_quietly_on_a_failure() {
        let mut stream = Breaking(chunks(&[b"data: {\"usage\":1}\n"]));
        let mut reader = SseReader::new(&mut stream);
        let mut taken = Vec::new();
        drain_for_usage(&mut reader, |payload| {
            taken.push(payload.to_string());
            false
        })
        .await;
        assert_eq!(taken, [r#"{"usage":1}"#]);

        // It stops as soon as `take` has what it wants.
        let mut stream = chunks(&[b"data: 1\ndata: 2\ndata: 3\n"]);
        let mut reader = SseReader::new(&mut stream);
        let mut taken = Vec::new();
        drain_for_usage(&mut reader, |payload| {
            taken.push(payload.to_string());
            payload == "2"
        })
        .await;
        assert_eq!(taken, ["1", "2"]);
    }

    #[tokio::test]
    async fn sse_reader_records_what_the_client_asks_for() {
        let body: &[u8] = b"event: a\ndata: {}\n\n";
        let dir = tempfile::tempdir().unwrap();
        for (recorded, expected) in [
            (Recorded::Lines, vec!["event: a", "data: {}"]),
            (Recorded::DataLines, vec!["data: {}"]),
            (Recorded::Payloads, vec!["{}"]),
        ] {
            let path = dir.path().join(format!("{recorded:?}.json"));
            let recorder = APIRecorder::new(&path);
            recorder.start_recording(serde_json::json!({})).unwrap();
            let mut stream = chunks(&[body]);
            let mut reader = SseReader::new(&mut stream).record(Some(&recorder), recorded);
            while reader.next_data().await.unwrap().is_some() {}
            recorder.end_recording().unwrap();
            let sessions = crate::recording::PlaybackState::from_file(&path, true).unwrap();
            let session = sessions.next_session().unwrap();
            let data: Vec<&str> = session.chunks.iter().map(|c| c.data.as_str()).collect();
            assert_eq!(data, expected, "{recorded:?}");
        }
    }

    #[test]
    fn utf8_decoder_rejects_invalid_bytes() {
        let mut decoder = Utf8Decoder::default();
        assert!(decoder.decode(&[b'a', 0xff, b'b']).is_err());
    }

    /// Answers one request with the headers (and a first chunk when
    /// `first_chunk`), then keeps the connection open without sending more.
    async fn stalling_server(first_chunk: bool) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 1024];
            let _ = socket.read(&mut buf).await;
            let mut response = b"HTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\n\r\n".to_vec();
            if first_chunk {
                response.extend_from_slice(b"5\r\nhello\r\n");
            }
            socket.write_all(&response).await.unwrap();
            tokio::time::sleep(Duration::from_secs(60)).await;
            drop(socket);
        });
        format!("http://{addr}")
    }

    fn stream(response: Response) -> HttpChunkStream {
        HttpChunkStream {
            idle_timeout: Duration::from_millis(200),
            ..HttpChunkStream::new(response).with_first_chunk_timeout(Duration::from_millis(200))
        }
    }

    #[tokio::test]
    async fn stall_after_first_chunk_is_not_retryable() {
        let url = stalling_server(true).await;
        let mut stream = stream(reqwest::get(url).await.unwrap());

        let first = stream.next_chunk().await.unwrap();
        assert_eq!(first.as_deref(), Some(&b"hello"[..]));

        let error = stream.next_chunk().await.unwrap_err();
        assert!(error.to_string().contains("stalled"), "{error}");
        assert!(error.downcast_ref::<ApiError>().is_none());
    }

    #[tokio::test]
    async fn stall_before_first_chunk_is_retryable() {
        let url = stalling_server(false).await;
        let mut stream = stream(reqwest::get(url).await.unwrap());

        let error = stream.next_chunk().await.unwrap_err();
        assert!(
            matches!(
                error.downcast_ref::<ApiError>(),
                Some(ApiError::NetworkError(_))
            ),
            "{error}"
        );
    }
}
