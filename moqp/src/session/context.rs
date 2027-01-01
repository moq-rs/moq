//! What all parts of a session have to know: the time, and what was agreed at its start.

use std::time::{Duration, Instant};

use bytes::{Bytes, BytesMut};

use super::{MoQSettings, Role, TransportType};
use crate::framer::{Frame, StreamContext, write_frame};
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

    /// In our version. `context`: where the message goes.
    pub(super) fn encode(&self, context: StreamContext, frame: Frame) -> Result<Bytes, Error> {
        let mut message = BytesMut::new();
        write_frame(&mut message, self.version, context, frame)?;
        Ok(message.freeze())
    }
}
