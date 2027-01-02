//! What all parts of a session have to know: the time, and what was agreed at its start.

use std::time::{Duration, Instant};

use bytes::{Bytes, BytesMut};

use super::Role;
use super::request_stream::MAX_UNWRITTEN_REQUEST_BYTES;
use crate::framer::{Frame, StreamContext, write_frame};
use crate::settings::MoQSettings;
use crate::transport::TransportType;
use crate::{Error, Version};

/// Every part reads it. Only the session itself changes it, and only the time.
#[derive(Debug)]
pub(super) struct Context {
    /// The latest time that we were given.
    now: Instant,
    version: Version,
    role: Role,
    transport_type: TransportType,
    settings: MoQSettings,
    /// Always the constant, but for tests.
    max_unwritten_request_bytes: u64,
}

impl Context {
    pub(super) fn new(
        now: Instant,
        version: Version,
        role: Role,
        transport_type: TransportType,
        settings: MoQSettings,
    ) -> Self {
        Self {
            now,
            version,
            role,
            transport_type,
            settings,
            max_unwritten_request_bytes: MAX_UNWRITTEN_REQUEST_BYTES,
        }
    }

    /// The time never goes back, whatever the host says.
    pub(super) fn advance(&mut self, now: Instant) {
        self.now = self.now.max(now);
    }

    pub(super) fn now(&self) -> Instant {
        self.now
    }

    /// Whether less than `timeout` has passed since then. However long that is, the clock can tell.
    pub(super) fn is_within(&self, timeout: Duration, since: Instant) -> bool {
        self.now.saturating_duration_since(since) < timeout
    }

    pub(super) fn version(&self) -> Version {
        self.version
    }

    pub(super) fn role(&self) -> Role {
        self.role
    }

    pub(super) fn transport_type(&self) -> TransportType {
        self.transport_type
    }

    pub(super) fn settings(&self) -> &MoQSettings {
        &self.settings
    }

    /// Of our messages on one request stream.
    pub(super) fn max_unwritten_request_bytes(&self) -> u64 {
        self.max_unwritten_request_bytes
    }

    #[cfg(test)]
    pub(super) fn set_max_unwritten_request_bytes(&mut self, max: u64) {
        self.max_unwritten_request_bytes = max;
    }

    /// In our version. `context`: where the message goes.
    pub(super) fn encode(&self, context: StreamContext, frame: Frame) -> Result<Bytes, Error> {
        let mut message = BytesMut::new();
        write_frame(&mut message, self.version, context, frame)?;
        Ok(message.freeze())
    }
}
