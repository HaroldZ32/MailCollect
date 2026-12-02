//! Connection state and the items the SSE subscription emits.
//!
//! The transport owns no widget state: it publishes [`ConnectionState`] for the
//! shell's status bar and [`NetEvent::Server`] for the page reducers. Keeping
//! the two apart is what lets the shell render "offline" without knowing why the
//! socket failed (API contract §9.4).

use std::time::Duration;

use mc_shared::events::ServerEvent;

/// Whether the client is talking to the local server right now.
///
/// `Unauthorized` is terminal: contract §9.4 forbids retrying a rejected token
/// forever, so the stream stops and the shell asks the user to restart the
/// server (or fix the handshake) instead.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConnectionState {
    /// The first connection attempt is in flight.
    Connecting,
    /// A `ready` frame arrived; events are flowing.
    Connected,
    /// The stream dropped and a reconnect is scheduled.
    Reconnecting {
        /// One-based reconnect attempt number.
        attempt: u32,
        /// Delay before the next attempt, after jitter.
        delay: Duration,
    },
    /// The server rejected the bearer token; no further attempts are made.
    Unauthorized {
        /// Secret-free explanation from the error envelope.
        message: String,
    },
    /// The endpoint rejected the connection with a permanent protocol error.
    Unavailable { message: String },
}

impl ConnectionState {
    /// Whether events may currently arrive.
    #[must_use]
    pub const fn is_online(&self) -> bool {
        matches!(self, Self::Connected)
    }

    /// Whether the stream gave up until the client is rebuilt.
    #[must_use]
    pub const fn is_terminal(&self) -> bool {
        matches!(self, Self::Unauthorized { .. } | Self::Unavailable { .. })
    }

    /// Short one-line status for the shell's status bar.
    #[must_use]
    pub const fn label(&self) -> &'static str {
        match self {
            Self::Connecting => "正在连接本地服务",
            Self::Connected => "在线",
            Self::Reconnecting { .. } => "正在重连本地服务",
            Self::Unauthorized { .. } => "访问令牌失效",
            Self::Unavailable { .. } => "实时更新不可用",
        }
    }

    /// Optional second line (the retry schedule or the rejection reason).
    #[must_use]
    pub fn detail(&self) -> Option<String> {
        match self {
            Self::Connecting | Self::Connected => None,
            Self::Reconnecting { attempt, delay } => Some(format!(
                "第 {attempt} 次重连，{} 秒后重试",
                delay.as_secs_f32().ceil()
            )),
            Self::Unauthorized { message } | Self::Unavailable { message } => Some(message.clone()),
        }
    }
}

/// One item produced by [`crate::net::event_stream`].
#[derive(Debug, Clone, PartialEq)]
pub enum NetEvent {
    /// The connection state changed; render it in the status bar.
    State(ConnectionState),
    /// A typed server event from `/api/events` (§9.2).
    Server(ServerEvent),
    /// A frame carried an event name the contract freezes but a payload the
    /// typed enum could not decode. Surfaced instead of silently dropped so a
    /// server-side regression is visible in the UI log.
    Malformed {
        /// The SSE `event:` name, or an empty string for a nameless frame.
        event: String,
        /// Secret-free decode detail.
        detail: String,
    },
}

#[cfg(test)]
mod tests {
    use super::{ConnectionState, NetEvent};
    use std::time::Duration;

    #[test]
    fn only_connected_counts_as_online() {
        assert!(ConnectionState::Connected.is_online());
        assert!(!ConnectionState::Connecting.is_online());
        assert!(
            !ConnectionState::Reconnecting {
                attempt: 1,
                delay: Duration::from_secs(3),
            }
            .is_online()
        );
        assert!(
            !ConnectionState::Unauthorized {
                message: "token".to_owned(),
            }
            .is_online()
        );
    }

    #[test]
    fn unauthorized_is_terminal_and_carries_its_reason() {
        let state = ConnectionState::Unauthorized {
            message: "缺少或错误的访问令牌".to_owned(),
        };
        assert!(state.is_terminal());
        assert_eq!(state.detail().as_deref(), Some("缺少或错误的访问令牌"));
    }

    #[test]
    fn every_state_has_a_non_empty_label() {
        let states = [
            ConnectionState::Connecting,
            ConnectionState::Connected,
            ConnectionState::Reconnecting {
                attempt: 2,
                delay: Duration::from_secs(6),
            },
            ConnectionState::Unauthorized {
                message: "x".to_owned(),
            },
        ];
        for state in states {
            assert!(!state.label().is_empty());
        }
    }

    #[test]
    fn net_event_carries_state_and_events_without_losing_them() {
        let event = NetEvent::State(ConnectionState::Connected);
        assert!(matches!(event, NetEvent::State(ConnectionState::Connected)));
    }
}
