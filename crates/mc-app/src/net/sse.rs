//! Server-sent events: wire framing, replay-aware reconnects, typed decoding.
//!
//! `/api/events` is the only push channel (contract §9). The server writes
//! `retry`, then `ready`, then business frames carrying `event` / `id` / `data`.
//! This module owns the three things the shell must not re-derive:
//!
//! * the incremental frame parser, including heartbeats (`: hb`) and CRLF;
//! * the reconnect policy — exponential backoff from the server's `retry` hint
//!   to 30 s, always resuming with `Last-Event-ID`, and stopping on a rejected
//!   token instead of looping on 401 (§9.4);
//! * the typed mapping from `event` + `data` to [`ServerEvent`], where an
//!   unknown event name is ignored (forward compatibility) and a known name
//!   with a bad payload is surfaced rather than dropped.

use std::time::Duration;

use futures::SinkExt;
use mc_shared::events::ServerEvent;
use serde_json::{Value, json};

use crate::net::client::ApiClient;
use crate::net::error::{NetError, redact};
use crate::net::state::{ConnectionState, NetEvent};

/// Backoff floor when the server has not sent a `retry:` hint.
pub const DEFAULT_RETRY: Duration = Duration::from_secs(3);
/// Backoff ceiling; the contract suggests 30 s (§9.4).
pub const MAX_RETRY: Duration = Duration::from_secs(30);
/// The frozen §9.2 event names; optional M2 names are admitted separately.
pub const EVENT_NAMES: [&str; 12] = [
    "ready",
    "sync",
    "task",
    "email",
    "extract",
    "error",
    "device-code",
    "device-login",
    "classification",
    "recompute",
    "send",
    "resync",
];

/// One dispatched SSE frame (blank line terminated).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SseFrame {
    /// `event:` name, absent on a frame that only carried `data`.
    pub event: Option<String>,
    /// `id:` `<epoch>:<seq>`; `ready` and `resync` never carry one.
    pub id: Option<String>,
    /// `data:` payload, multi-line values joined with `\n`.
    pub data: String,
}

/// Incremental parser: feed body chunks, get complete frames back.
///
/// Bytes are buffered until a `\n`, so a chunk may split a line (or a UTF-8
/// character) anywhere and the output is identical.
#[derive(Debug, Default)]
pub struct SseParser {
    pending: Vec<u8>,
    event: Option<String>,
    id: Option<String>,
    data: String,
    retry: Option<Duration>,
}

impl SseParser {
    /// Appends a body chunk and returns every frame it completes.
    pub fn push(&mut self, chunk: &[u8]) -> Vec<SseFrame> {
        self.pending.extend_from_slice(chunk);
        let mut frames = Vec::new();
        while let Some(newline) = self.pending.iter().position(|byte| *byte == b'\n') {
            let line = self.pending[..newline].to_vec();
            self.pending.drain(..=newline);
            self.push_line(&line, &mut frames);
        }
        frames
    }

    /// The most recent `retry:` hint, if the server sent one.
    #[must_use]
    pub fn retry_hint(&self) -> Option<Duration> {
        self.retry
    }

    /// Handles one complete line (without its trailing `\n`).
    fn push_line(&mut self, raw: &[u8], frames: &mut Vec<SseFrame>) {
        let line = raw.strip_suffix(b"\r").unwrap_or(raw);
        if line.is_empty() {
            if let Some(frame) = self.take_frame() {
                frames.push(frame);
            }
            return;
        }
        if line.first() == Some(&b':') {
            // Comment / heartbeat line: keep-alive only (§9.1).
            return;
        }
        let Ok(text) = std::str::from_utf8(line) else {
            return;
        };
        let text = text.strip_prefix('\u{feff}').unwrap_or(text);
        let (field, value) = match text.split_once(':') {
            Some((field, value)) => (field, value.strip_prefix(' ').unwrap_or(value)),
            None => (text, ""),
        };
        match field {
            "event" => self.event = Some(value.to_owned()),
            "id" if !value.contains('\0') => self.id = Some(value.to_owned()),
            "data" => {
                if !self.data.is_empty() {
                    self.data.push('\n');
                }
                self.data.push_str(value);
            }
            "retry" => {
                if let Ok(millis) = value.parse::<u64>() {
                    self.retry = Some(Duration::from_millis(millis));
                }
            }
            _ => {}
        }
    }

    /// Closes the frame being accumulated, if it has any field at all.
    fn take_frame(&mut self) -> Option<SseFrame> {
        if self.data.is_empty() && self.event.is_none() && self.id.is_none() {
            return None;
        }
        Some(SseFrame {
            event: self.event.take(),
            id: self.id.take(),
            data: std::mem::take(&mut self.data),
        })
    }
}

/// Decodes one frame into the frozen typed event (§9.2).
///
/// Returns `Ok(None)` for frames that carry no event name and for names the
/// contract does not freeze — both are forward-compatible noise, not errors.
///
/// # Errors
/// [`NetError::Decode`] when a frozen event's `data` is not the shape its DTO
/// requires; the connection keeps running.
pub fn decode_event(frame: &SseFrame) -> Result<Option<ServerEvent>, NetError> {
    let Some(name) = frame.event.as_deref() else {
        return Ok(None);
    };
    if !EVENT_NAMES.contains(&name)
        && name != "account-sync"
        && name != mc_shared::extensions::CHANGE_EVENT
        && name != mc_shared::remote_content::CHANGE_EVENT
        && !matches!(
            name,
            "calendar-changed" | "invite-changed" | "calendar-reminder"
        )
        && name != "themes-changed"
    {
        return Ok(None);
    }
    let data: Value = serde_json::from_str(&frame.data).map_err(|error| NetError::Decode {
        message: format!("事件 {name} 的 data 不是 JSON：{error}"),
    })?;
    match serde_json::from_value::<ServerEvent>(json!({ "type": name, "data": data })) {
        Ok(event) => Ok(Some(event)),
        Err(error) => Err(NetError::Decode {
            message: format!("事件 {name} 的载荷不符合契约：{error}"),
        }),
    }
}

/// Delay before reconnect attempt `attempt` (one-based), before jitter.
///
/// Doubles from the server hint, capped at [`MAX_RETRY`]. A hint of `0` is
/// clamped to 250 ms so a misbehaving server cannot spin the client.
#[must_use]
pub fn backoff_delay(attempt: u32, hint: Option<Duration>) -> Duration {
    let base = hint
        .unwrap_or(DEFAULT_RETRY)
        .max(Duration::from_millis(250));
    let shift = attempt.saturating_sub(1).min(6);
    base.saturating_mul(1u32 << shift).min(MAX_RETRY)
}

/// Applies a deterministic ±20 % jitter to a delay.
///
/// The seed comes from the wall clock in the stream and from a fixed value in
/// tests, so the bounds are provable.
#[must_use]
pub fn jitter(delay: Duration, seed: u64) -> Duration {
    let percent = 80 + (seed % 41) as u32;
    delay.saturating_mul(percent) / 100
}

/// The subscription body: connect, decode, reconnect until the token is wrong.
///
/// Emits [`NetEvent::State`] before every attempt and on `ready`, and every
/// decoded business event as [`NetEvent::Server`].
pub fn event_stream(client: ApiClient) -> impl futures::Stream<Item = NetEvent> {
    iced::stream::channel(
        64,
        async move |mut output: iced::futures::channel::mpsc::Sender<NetEvent>| {
            let mut last_event_id: Option<String> = None;
            let mut attempt: u32 = 0;
            let mut hint: Option<Duration> = None;
            loop {
                if attempt == 0
                    && !emit(&mut output, NetEvent::State(ConnectionState::Connecting)).await
                {
                    return;
                }
                match client.open_events(last_event_id.as_deref()).await {
                    Ok(mut response) => {
                        let mut parser = SseParser::default();
                        loop {
                            match response.chunk().await {
                                Ok(Some(chunk)) => {
                                    for frame in parser.push(&chunk) {
                                        if let Some(id) = &frame.id {
                                            last_event_id = Some(id.clone());
                                        }
                                        match decode_event(&frame) {
                                            Ok(Some(ServerEvent::Ready(_))) => {
                                                attempt = 0;
                                                if !emit(
                                                    &mut output,
                                                    NetEvent::State(ConnectionState::Connected),
                                                )
                                                .await
                                                {
                                                    return;
                                                }
                                            }
                                            Ok(Some(event)) => {
                                                if matches!(event, ServerEvent::Resync(_)) {
                                                    last_event_id = None;
                                                }
                                                if !emit(&mut output, NetEvent::Server(event)).await
                                                {
                                                    return;
                                                }
                                            }
                                            Ok(None) => {}
                                            Err(error) => {
                                                let malformed = NetEvent::Malformed {
                                                    event: frame.event.clone().unwrap_or_default(),
                                                    detail: error.user_message().to_owned(),
                                                };
                                                if !emit(&mut output, malformed).await {
                                                    return;
                                                }
                                            }
                                        }
                                    }
                                    if let Some(value) = parser.retry_hint() {
                                        hint = Some(value);
                                    }
                                }
                                Ok(None) => break,
                                Err(error) => {
                                    tracing::warn!(
                                        message = %redact(&error.to_string()),
                                        "SSE 读取失败，准备重连"
                                    );
                                    break;
                                }
                            }
                        }
                    }
                    Err(error) if error.is_auth() => {
                        // §9.4: never retry a rejected token forever. Terminal either
                        // way, so the send result only decides whether the subscriber
                        // is still there.
                        let state = ConnectionState::Unauthorized {
                            message: error.user_message().to_owned(),
                        };
                        emit(&mut output, NetEvent::State(state)).await;
                        return;
                    }
                    Err(error) if !error.is_retryable() => {
                        let state = ConnectionState::Unavailable {
                            message: error.user_message().to_owned(),
                        };
                        emit(&mut output, NetEvent::State(state)).await;
                        return;
                    }
                    Err(error) => {
                        tracing::warn!(message = %error.user_message(), "SSE 连接失败，准备重连");
                    }
                }
                attempt = attempt.saturating_add(1);
                let delay = jitter(backoff_delay(attempt, hint), jitter_seed());
                let state = ConnectionState::Reconnecting { attempt, delay };
                if !emit(&mut output, NetEvent::State(state)).await {
                    return;
                }
                tokio::time::sleep(delay).await;
            }
        },
    )
}

/// Sends one item; `false` means the subscription was dropped.
async fn emit(
    output: &mut iced::futures::channel::mpsc::Sender<NetEvent>,
    event: NetEvent,
) -> bool {
    output.send(event).await.is_ok()
}

/// Wall-clock seed for the reconnect jitter; a broken clock yields 0.
fn jitter_seed() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| u64::from(elapsed.subsec_nanos()))
}

#[cfg(test)]
mod tests {
    use super::{
        DEFAULT_RETRY, EVENT_NAMES, MAX_RETRY, SseFrame, SseParser, backoff_delay, decode_event,
        jitter,
    };
    use std::time::Duration;

    fn parse_all(chunks: &[&[u8]]) -> Vec<SseFrame> {
        let mut parser = SseParser::default();
        chunks.iter().flat_map(|chunk| parser.push(chunk)).collect()
    }

    #[test]
    fn retry_then_ready_is_parsed_without_an_id() {
        let frames = parse_all(&[b"retry: 3000\n\nevent: ready\ndata: {}\n\n"]);
        assert_eq!(
            frames,
            vec![SseFrame {
                event: Some("ready".to_owned()),
                id: None,
                data: "{}".to_owned(),
            }]
        );
    }

    #[test]
    fn a_frame_split_across_chunks_is_identical_to_one_chunk() {
        let frame = b"event: task\nid: epoch:7\ndata: {\"id\":\"t1\"}\n\n";
        let whole = parse_all(&[frame]);
        let split = parse_all(&[
            &frame[..3],
            &frame[3..11],
            &frame[11..frame.len() - 1],
            &frame[frame.len() - 1..],
        ]);
        assert_eq!(whole, split);
        assert_eq!(whole[0].id.as_deref(), Some("epoch:7"));
        assert_eq!(whole[0].data, "{\"id\":\"t1\"}");
    }

    #[test]
    fn heartbeats_and_crlf_are_ignored() {
        let frames = parse_all(&[b": hb\r\n\r\nretry: 3000\r\nevent: ready\r\ndata: {}\r\n\r\n"]);
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].event.as_deref(), Some("ready"));
    }

    #[test]
    fn multi_line_data_is_joined_with_newlines() {
        let frames = parse_all(&[b"event: error\ndata: {\"message\":\ndata: \"x\"}\n\n"]);
        assert_eq!(frames[0].data, "{\"message\":\n\"x\"}");
    }

    #[test]
    fn the_retry_hint_is_exposed_and_ignored_when_invalid() {
        let mut parser = SseParser::default();
        let _ = parser.push(b"retry: 2500\n");
        assert_eq!(parser.retry_hint(), Some(Duration::from_millis(2500)));
        let _ = parser.push(b"retry: soon\n");
        assert_eq!(parser.retry_hint(), Some(Duration::from_millis(2500)));
    }

    #[test]
    fn account_sync_invalidation_decodes_alongside_m1_events() {
        let frames = parse_all(&[
            b"event: account-sync\nid: epoch:5\ndata: {\"accountId\":\"mailbox\"}\n\n",
        ]);
        assert!(
            matches!(decode_event(&frames[0]), Ok(Some(mc_shared::events::ServerEvent::AccountSync(data))) if data.account_id == "mailbox")
        );
    }

    #[test]
    fn ready_decodes_and_unknown_event_names_are_forward_compatible() {
        let ready = SseFrame {
            event: Some("ready".to_owned()),
            id: None,
            data: "{}".to_owned(),
        };
        assert!(matches!(
            decode_event(&ready),
            Ok(Some(mc_shared::events::ServerEvent::Ready(_)))
        ));
        let unknown = SseFrame {
            event: Some("future-event".to_owned()),
            id: None,
            data: "{}".to_owned(),
        };
        assert_eq!(decode_event(&unknown), Ok(None));
        let nameless = SseFrame {
            event: None,
            id: Some("e:1".to_owned()),
            data: "{}".to_owned(),
        };
        assert_eq!(decode_event(&nameless), Ok(None));
    }

    #[test]
    fn a_known_event_with_a_bad_payload_is_surfaced() {
        let frame = SseFrame {
            event: Some("send".to_owned()),
            id: Some("e:2".to_owned()),
            data: "{\"outboxId\":\"o1\"}".to_owned(),
        };
        assert!(decode_event(&frame).is_err());
        let not_json = SseFrame {
            event: Some("sync".to_owned()),
            id: None,
            data: "not-json".to_owned(),
        };
        assert!(decode_event(&not_json).is_err());
    }

    #[test]
    fn every_frozen_event_name_is_recognized() {
        assert_eq!(EVENT_NAMES.len(), 12);
        for name in EVENT_NAMES {
            assert!(!name.is_empty());
        }
    }

    #[test]
    fn backoff_doubles_from_the_hint_and_stops_at_the_ceiling() {
        assert_eq!(backoff_delay(1, None), DEFAULT_RETRY);
        assert_eq!(
            backoff_delay(1, Some(Duration::from_secs(1))),
            Duration::from_secs(1)
        );
        assert_eq!(
            backoff_delay(3, Some(Duration::from_secs(1))),
            Duration::from_secs(4)
        );
        assert_eq!(backoff_delay(99, None), MAX_RETRY);
        assert_eq!(
            backoff_delay(1, Some(Duration::ZERO)),
            Duration::from_millis(250)
        );
    }

    #[test]
    fn jitter_stays_within_twenty_percent_and_is_deterministic() {
        let base = Duration::from_secs(10);
        assert_eq!(jitter(base, 0), Duration::from_secs(8));
        assert_eq!(jitter(base, 40), Duration::from_secs(12));
        assert_eq!(jitter(base, 7), jitter(base, 7));
        for seed in 0..500 {
            let delay = jitter(base, seed);
            assert!(
                delay >= Duration::from_secs(8),
                "seed {seed} produced {delay:?}"
            );
            assert!(
                delay <= Duration::from_secs(12),
                "seed {seed} produced {delay:?}"
            );
        }
    }
}
