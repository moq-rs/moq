//! A session for a relay, which wants everything in one place.

use std::net::SocketAddr;
use std::sync::Arc;

use moqp::{Command, Event, Goaway, Role, SessionCloseErrorCode, Setup, TrackData, Version};

use super::{Config, MoQSession};
use crate::{Connection, Error, Runtime, Transport};

/// What a [`MoQRelaySession`] has to say.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub enum SessionOutput {
    /// Never `Event::Closed`: `next` has other ways to say that.
    Event(Event),
    Data(TrackData),
    /// `handle_write` has refused to begin a stream, because too much was waiting. There may be
    /// room now.
    HasRoom,
}

/// One session with one peer, without handles for its requests: all that the peer sends comes
/// from `next`, and commands and data go in as `moqp` takes them. A relay has to look at
/// everything anyway, and passes it on by the ID of its request.
///
/// What nobody has fetched waits in the core, which has limits, so the peer has to wait then. When
/// the session has ended, `next` still has what came before that.
///
/// When it is dropped, the session closes in the background.
#[derive(Debug)]
pub struct MoQRelaySession {
    pub(crate) session: MoQSession,
}

impl MoQRelaySession {
    /// Like [`MoQSession::connect`].
    pub async fn connect(
        runtime: Arc<dyn Runtime>,
        transport: &dyn Transport,
        addr: SocketAddr,
        uri: &str,
        config: Config,
    ) -> Result<Self, Error> {
        let (connection, config) = MoQSession::open(&runtime, transport, addr, uri, config)?;
        let session = MoQSession::begin(runtime, connection, Role::Client, config, true).await?;
        Ok(Self { session })
    }

    /// Like [`MoQSession::accept`].
    pub async fn accept(
        runtime: Arc<dyn Runtime>,
        connection: Box<dyn Connection>,
        config: Config,
    ) -> Result<Self, Error> {
        config.check(&runtime, Role::Server)?;
        let session = MoQSession::begin(runtime, connection, Role::Server, config, true).await?;
        Ok(Self { session })
    }

    pub fn version(&self) -> Version {
        self.session.version()
    }

    /// See [`MoQSession::peer_setup`].
    pub fn peer_setup(&self) -> &Setup {
        self.session.peer_setup()
    }

    /// Waits for what comes next. `None`: the session has ended without an error. Only one task
    /// may call this.
    pub async fn next(&self) -> Result<Option<SessionOutput>, Error> {
        let handle = &self.session.handle;
        let event_received = &handle.shared.event_received;
        handle
            .wait(event_received, |state| state.poll_output())
            .await
    }

    /// The same, if it is there already.
    pub fn try_next(&self) -> Option<SessionOutput> {
        self.session.handle.with(|state| state.take_output())
    }

    /// Requests, answers and the rest of the control plane. The IDs of new requests are up to
    /// the caller. `Error::Closed`: the session has ended.
    pub fn handle_event(&self, command: Command) -> Result<(), moqp::Error> {
        let result = self.session.handle.with(|state| state.command(command));
        result.map_err(to_core_error)
    }

    /// Objects. After `TooFarBehind`, the item has to come again: when the stream is unblocked
    /// (`Event::FlowControl`), or after `SessionOutput::HasRoom` if it was to begin a stream.
    pub fn handle_write(&self, data: TrackData) -> Result<(), moqp::Error> {
        let result = self.session.handle.with(|state| state.write_raw(data));
        result.map_err(to_core_error)
    }

    /// See [`MoQSession::goaway`].
    pub async fn goaway(&self, goaway: Goaway) -> Result<(), Error> {
        self.session.goaway(goaway).await
    }

    /// See [`MoQSession::close`].
    pub async fn close(&self) {
        self.session.close().await;
    }

    /// See [`MoQSession::close_with`].
    pub async fn close_with(&self, code: SessionCloseErrorCode, reason: impl Into<String>) {
        self.session.close_with(code, reason).await;
    }
}

/// Why the session has ended, `next` tells.
fn to_core_error(error: Error) -> moqp::Error {
    match error {
        Error::Api(error) => error,
        _ => moqp::Error::Closed,
    }
}
