//! Ordered server-sent events with an in-process replay window.

use std::{collections::VecDeque, convert::Infallible, sync::Arc, time::Duration};

use axum::response::sse::{Event, KeepAlive, Sse};
use futures::{Stream, StreamExt, stream};
use mc_shared::events::{ReadyEventData, ResyncEventData, ResyncReason, ServerEvent};
use serde_json::Value;
use tokio::sync::{
    broadcast::{Receiver, error::RecvError},
    watch,
};
use uuid::Uuid;

use crate::state::{EventBus, EventEnvelope};

struct EventStream {
    bus: EventBus,
    receiver: Receiver<Arc<EventEnvelope>>,
    shutdown: watch::Receiver<bool>,
    pending: VecDeque<Arc<EventEnvelope>>,
    last_id: u64,
}

impl EventStream {
    async fn next(mut self) -> Option<(Result<Event, Infallible>, Self)> {
        loop {
            if *self.shutdown.borrow() {
                return None;
            }
            let replay = !self.pending.is_empty();
            let incoming = match self.pending.pop_front() {
                Some(event) => Ok(event),
                None => tokio::select! {
                    _ = self.shutdown.changed() => return None,
                    incoming = self.receiver.recv() => incoming,
                },
            };
            match incoming {
                Ok(event) if event.id() <= self.last_id => continue,
                Ok(event) => {
                    self.last_id = event.id();
                    let id = format!("{}:{}", self.bus.epoch(), self.last_id);
                    let payload = match event.event() {
                        ServerEvent::Email(email) if replay && email.notify == Some(true) => {
                            let mut email = email.clone();
                            email.notify = Some(false);
                            frame(&ServerEvent::Email(email))
                        }
                        event => frame(event),
                    };
                    return Some((Ok(payload.id(id)), self));
                }
                Err(RecvError::Closed) => return None,
                Err(RecvError::Lagged(_)) => {
                    let history = self.bus.replay_since(self.last_id);
                    if history
                        .first()
                        .is_some_and(|event| event.id() > self.last_id + 1)
                    {
                        self.last_id = history.last().map_or(self.last_id, |event| event.id());
                        return Some((Ok(resync(ResyncReason::Gap)), self));
                    }
                    self.pending.extend(history);
                }
            }
        }
    }
}

pub fn connect(
    bus: EventBus,
    shutdown: watch::Receiver<bool>,
    last_id: Option<&str>,
) -> Sse<impl Stream<Item = Result<Event, Infallible>> + use<>> {
    // Subscribe before the snapshot so there is no gap between replay and live delivery.
    let receiver = bus.subscribe();
    let history = bus.replay_since(0);
    let head = history.last().map_or(0, |event| event.id());
    let oldest = history.first().map_or(0, |event| event.id());
    let position = resume_position(last_id, bus.epoch(), oldest, head);
    let last_id = position
        .as_ref()
        .ok()
        .and_then(|value| *value)
        .unwrap_or(head);
    let connection = EventStream {
        bus,
        receiver,
        shutdown,
        pending: history
            .into_iter()
            .filter(|event| event.id() > last_id)
            .collect(),
        last_id,
    };
    let first = [
        Some(Event::default().retry(Duration::from_secs(3))),
        Some(frame(&ServerEvent::Ready(ReadyEventData {}))),
        position.err().map(resync),
    ];
    let body = stream::iter(first.into_iter().flatten().map(Ok))
        .chain(stream::unfold(connection, EventStream::next));
    Sse::new(body).keep_alive(
        KeepAlive::new()
            .interval(Duration::from_secs(15))
            .text("hb"),
    )
}

fn resume_position(
    value: Option<&str>,
    epoch: Uuid,
    oldest: u64,
    head: u64,
) -> Result<Option<u64>, ResyncReason> {
    let Some(value) = value.filter(|value| !value.is_empty()) else {
        return Ok(None);
    };
    let (old_epoch, seq) = value.split_once(':').ok_or(ResyncReason::Invalid)?;
    let old_epoch = Uuid::parse_str(old_epoch).map_err(|_| ResyncReason::Invalid)?;
    if seq.is_empty() || !seq.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(ResyncReason::Invalid);
    }
    let seq = seq.parse::<u64>().map_err(|_| ResyncReason::Invalid)?;
    match seq {
        0 => Ok(None),
        _ if old_epoch != epoch => Err(ResyncReason::Epoch),
        _ if seq > head => Err(ResyncReason::Invalid),
        _ if seq < oldest => Err(ResyncReason::Gap),
        _ => Ok(Some(seq)),
    }
}

fn resync(reason: ResyncReason) -> Event {
    frame(&ServerEvent::Resync(ResyncEventData { reason }))
}

fn frame(event: &ServerEvent) -> Event {
    let serialized = serde_json::to_value(event);
    let data = match serialized {
        Ok(Value::Object(mut envelope)) => envelope.remove("data").unwrap_or(Value::Null),
        _ => {
            tracing::error!(event = event.event_name(), "could not serialize SSE event");
            return Event::default()
                .event("error")
                .data(r#"{"message":"事件编码失败"}"#);
        }
    };
    Event::default()
        .event(event.event_name())
        .data(data.to_string())
}
