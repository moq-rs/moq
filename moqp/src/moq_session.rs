//! The settings of a session. The session itself comes in phase 2.

use std::time::Duration;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Role {
    Client,
    Server,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct MoQSettings {
    pub buffering_thresholds: BufferingThresholds,
    /// Turns optional events on.
    pub events: EventSettings,
    pub setup_timeout: Duration,
    pub unknown_alias_timeout: Duration,
    pub publish_done_stream_count_timeout: Duration,
}

impl Default for MoQSettings {
    fn default() -> Self {
        Self {
            buffering_thresholds: BufferingThresholds::default(),
            events: EventSettings::default(),
            setup_timeout: Duration::from_secs(5),
            unknown_alias_timeout: Duration::from_secs(2),
            publish_done_stream_count_timeout: Duration::from_secs(2),
        }
    }
}

/// Bytes. Starting values, to be measured. Control and request streams are
/// exempt, so they never wait behind data.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct BufferingThresholds {
    /// Accepted from the application but not yet by the transport.
    pub per_stream_send: usize,
    pub per_session_send: usize,
    /// Received but not yet taken by the application.
    pub per_stream_receive: usize,
    pub per_session_receive: usize,
}

impl Default for BufferingThresholds {
    fn default() -> Self {
        Self {
            per_stream_send: 64 << 10,
            per_session_send: 4 << 20,
            per_stream_receive: 256 << 10,
            per_session_receive: 16 << 20,
        }
    }
}

/// Which optional events the session emits. All off by default.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct EventSettings {
    pub stats: bool,
    pub delivery: bool,
    pub frames: bool,
}
