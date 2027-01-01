//! A session for a relay, which wants everything in one place.

use std::net::SocketAddr;
use std::sync::Arc;

use moqp::{Command, Event, Goaway, Role, SessionCloseErrorCode, Setup, TrackData, Version};

use super::{Config, MoQSession};
use crate::{Connection, Error, Runtime, Transport};

/// What comes out of a [`MoQRelaySession`].
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub enum SessionOutput {
    /// An event, but never [`Event::Closed`]: [`MoQRelaySession::next`] has other ways to say that.
    Event(Event),
    /// A piece of a track.
    Data(TrackData),
    /// There may be room again, after [`MoQRelaySession::handle_write`] has refused to begin a
    /// stream.
    HasRoom,
}

/// One session with one peer, without handles for its requests.
///
/// Everything that the peer sends comes out of [`next`](Self::next), and commands and data go in as
/// the core takes them. That suits a relay, which has to look at everything anyway and passes it on
/// by the ID of its request.
///
/// What nobody has fetched waits in the core. That has limits, so the peer has to wait then. When
/// the session has ended, `next` still returns what came before the end.
///
/// Dropping it closes the session in the background.
#[derive(Debug)]
pub struct MoQRelaySession {
    pub(crate) session: MoQSession,
}

impl MoQRelaySession {
    /// Connects to a server, as [`MoQSession::connect`] does.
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

    /// Begins a session on a connection that a client has opened, as [`MoQSession::accept`] does.
    pub async fn accept(
        runtime: Arc<dyn Runtime>,
        connection: Box<dyn Connection>,
        config: Config,
    ) -> Result<Self, Error> {
        config.check(&runtime, Role::Server)?;
        let session = MoQSession::begin(runtime, connection, Role::Server, config, true).await?;
        Ok(Self { session })
    }

    /// Returns the version of the protocol that the two sides have agreed on.
    pub fn version(&self) -> Version {
        self.session.version()
    }

    /// Returns the SETUP of the peer, as [`MoQSession::peer_setup`] does.
    pub fn peer_setup(&self) -> &Setup {
        self.session.peer_setup()
    }

    /// Waits for what comes next. Returns `None` when the session has ended without an error.
    ///
    /// Only one task may call this.
    pub async fn next(&self) -> Result<Option<SessionOutput>, Error> {
        let handle = &self.session.handle;
        let event_received = &handle.signals.event_received;
        handle
            .wait(event_received, |state| {
                let (raw, core) = state.raw();
                raw.poll_output(core)
            })
            .await
    }

    /// Returns what comes next if it is there already.
    pub fn try_next(&self) -> Option<SessionOutput> {
        self.session.handle.raw(|raw, core| raw.take_output(core))
    }

    /// Takes requests, answers and the rest of the control plane. The IDs of new requests are up to
    /// the caller.
    ///
    /// # Errors
    ///
    /// [`Closed`](moqp::Error::Closed) if the session has ended. `next` says why.
    pub fn handle_event(&self, command: Command) -> Result<(), moqp::Error> {
        let result = self.session.handle.with(|state| state.command(command));
        result.map_err(to_core_error)
    }

    /// Takes objects.
    ///
    /// # Errors
    ///
    /// [`TooFarBehind`](moqp::MoQPublishError::TooFarBehind) if there is no room. The item has to
    /// come again then: when the stream is unblocked, as [`Event::FlowControl`] says, or after
    /// [`SessionOutput::HasRoom`] if it was to begin a stream.
    pub fn handle_write(&self, data: TrackData) -> Result<(), moqp::Error> {
        let result = self
            .session
            .handle
            .raw(|raw, core| raw.write(core, data.request_id, data.item));
        result.map_err(to_core_error)
    }

    /// Asks the peer to go, as [`MoQSession::goaway`] does.
    pub async fn goaway(&self, goaway: Goaway) -> Result<(), Error> {
        self.session.goaway(goaway).await
    }

    /// Closes the session, as [`MoQSession::close`] does.
    pub async fn close(&self) {
        self.session.close().await;
    }

    /// Closes the session with a code and a reason, as [`MoQSession::close_with`] does.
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
