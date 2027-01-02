//! The async API: a session, and handles for everything in it.
//!
//! Each method calls the core directly, under a lock, and wakes the driver. The driver wakes
//! whoever waits for what has come.

mod core_session;
mod endpoint;
mod fetch_handle;
mod fetch_publisher;
pub(crate) mod handles;
mod namespace_request;
mod publish_namespace_handle;
mod raw;
mod relay;
mod reports;
mod request;
mod request_notices;
mod request_updates;
pub(crate) mod state;
mod stream_publisher;
mod subscribe_namespace_handle;
mod subscribe_tracks_handle;
mod subscription_handle;
mod track;
mod track_publisher;
mod wakes;
mod writers;

use std::marker::PhantomData;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Instant;

use moqp::code::SessionCloseErrorCode;
use moqp::message::{Goaway, Setup};
use moqp::settings::MoQSettings;
use moqp::transport::TransportType;
use moqp::{Command, MoQPublishError, Role, Version};

use self::state::{FrontEnd, Handle, MoQTSessionRef};
use crate::Runtime;
use crate::driver::MoQDriver;
use crate::mode::{self, Endpoint, Mode};
use crate::transport::{Connection, MAX_DATA_STREAMS, Transport};
use crate::{Error, MoQUri};

pub use self::fetch_handle::FetchHandle;
pub use self::fetch_publisher::{FetchPublisher, FetchStreamPublisher};
pub use self::publish_namespace_handle::{PublishNamespaceHandle, PublishedNamespace};
pub use self::relay::SessionOutput;
pub use self::request::{IncomingRequest, Request};
pub use self::request_notices::{RequestNotice, RequestNotices};
pub use self::request_updates::RequestUpdates;
pub use self::stream_publisher::{PayloadPermit, StreamPublisher};
pub use self::subscribe_namespace_handle::{
    NamespaceEvent, NamespacePublishHandle, SubscribeNamespaceHandle,
};
pub use self::subscribe_tracks_handle::{SubscribeTracksHandle, TracksPublishHandle};
pub use self::subscription_handle::SubscriptionHandle;
pub use self::track_publisher::TrackPublisher;

/// How a session begins, and which limits it has.
///
/// # Examples
///
/// ```
/// use std::time::Duration;
///
/// use moqt::Config;
/// use moqt::proto::message::Setup;
/// use moqt::proto::settings::MoQSettings;
///
/// let config = Config::default()
///     .with_setup(Setup::default().with_moqt_implementation("player/1.0"))
///     .with_settings(MoQSettings::default().with_setup_timeout(Duration::from_secs(10)));
/// ```
#[derive(Debug, Clone, Default)]
#[non_exhaustive]
pub struct Config {
    /// What the SETUP of this side says.
    ///
    /// Over native QUIC, a client also sends the path and the authority of its URI, unless they are
    /// set here.
    pub setup: Setup,
    /// The limits and timeouts of the session.
    ///
    /// [`max_unread_streams`](MoQSettings::max_unread_streams) has to be below 1,024, the
    /// unidirectional streams that the peer may have open. If your transport allows fewer, it has to
    /// be below those.
    pub settings: MoQSettings,
}

impl Config {
    /// Creates a configuration from its two main parts.
    pub fn new(setup: Setup, settings: MoQSettings) -> Self {
        Self { setup, settings }
    }

    /// Sets [`setup`](Self::setup).
    #[must_use]
    pub fn with_setup(mut self, setup: Setup) -> Self {
        self.setup = setup;
        self
    }

    /// Sets [`settings`](Self::settings).
    #[must_use]
    pub fn with_settings(mut self, settings: MoQSettings) -> Self {
        self.settings = settings;
        self
    }

    /// Finds mistakes before anybody hears of us.
    fn check(&self, runtime: &Arc<dyn Runtime>, role: Role) -> Result<(), moqp::Error> {
        if self.settings.max_unread_streams >= MAX_DATA_STREAMS as usize {
            let reason = "max_unread_streams has to be below the streams that the peer may open";
            return Err(MoQPublishError::ApiError(reason).into());
        }
        let version = Version::ALL[0];
        let session = self.begin(runtime.now(), version, role, TransportType::Quic);
        session.map(drop)
    }

    pub(crate) fn begin(
        &self,
        now: Instant,
        version: Version,
        role: Role,
        transport_type: TransportType,
    ) -> Result<moqp::MoQSession, moqp::Error> {
        let mut setup = self.setup.clone();
        if transport_type != TransportType::Quic {
            // WebTransport has them in its own request.
            (setup.path, setup.authority) = (None, None);
        }
        moqp::MoQSession::new(now, version, role, transport_type, setup, self.settings)
    }
}

/// One session with one peer.
///
/// There is only this type for clients and servers. It has one of two [modes](crate::mode), and
/// keeps it until it ends. Most programs want an [`Endpoint`], which is the default.
///
/// # `Endpoint`
///
/// Both sides can publish and subscribe. Each request returns a handle:
///
/// | Method | Returns |
/// | --- | --- |
/// | [`subscribe`](Self::subscribe) | [`SubscriptionHandle`], to read a track |
/// | [`publish`](Self::publish) | [`TrackPublisher`], to write a track |
/// | [`fetch`](Self::fetch) | [`FetchHandle`], to read objects of the past |
/// | [`track_status`](Self::track_status) | what the publisher knows of a track |
/// | [`publish_namespace`](Self::publish_namespace) | [`PublishNamespaceHandle`], for as long as we have tracks there |
/// | [`subscribe_namespace`](Self::subscribe_namespace) | [`SubscribeNamespaceHandle`], which reports namespaces |
/// | [`subscribe_tracks`](Self::subscribe_tracks) | [`SubscribeTracksHandle`], for as long as tracks should come |
/// | [`next_request`](Self::next_request) | [`Request`], what the peer wants |
///
/// Such a session can be cloned.
///
/// What nobody has read waits in the session. That has limits, which are in [`MoQSettings`], and
/// then the peer has to wait. Each request has a limit of its own, so that one which nobody reads
/// does not hold up the others.
///
/// # `Relay`
///
/// There are no handles. Everything that the peer sends comes out of [`next`](Self::next), and
/// commands and data go in with [`handle_event`](Self::handle_event) and
/// [`handle_write`](Self::handle_write), as the core takes them. That suits a relay, which has to
/// look at everything anyway and passes it on by the ID of its request.
///
/// What nobody has fetched waits in the core. That has limits, so the peer has to wait then. When
/// the session has ended, `next` still returns what came before the end.
///
/// # Which mode it is
///
/// Where a type is written, `MoQTSession` means `MoQTSession<Endpoint>`. In an expression, Rust
/// does not take the default. So name the mode there, unless something else says which one it is:
///
/// ```no_run
/// # use std::{net::SocketAddr, sync::Arc};
/// # use moqt::{Config, Connection, Error, Runtime, Transport};
/// use moqt::{MoQTSession, mode};
///
/// # async fn run(
/// #     runtime: Arc<dyn Runtime>, transport: &dyn Transport, addr: SocketAddr, uri: &str,
/// #     connection: Box<dyn Connection>,
/// # ) -> Result<(), Error> {
/// # let (r, config, c) = (runtime.clone(), Config::default(), Config::default());
/// let player = MoQTSession::<mode::Endpoint>::connect(r, transport, addr, uri, c).await?;
/// let relay = MoQTSession::<mode::Relay>::accept(runtime, connection, config).await?;
/// # Ok(())
/// # }
/// ```
///
/// # Tasks
///
/// A task in the background moves the messages and keeps the time, also while the application is
/// busy. All handles can go to other tasks, so that each request can have its own.
///
/// # The end
///
/// The session lives as long as there is a clone of it or any other handle. After that, it sends
/// what is left, and closes in the background. Requests that nobody has looked at are refused, and
/// what is still open after ten seconds is cut off. [`close`](Self::close) also waits until the peer
/// has been told, which a program should do before it exits.
///
/// # Cancel safety
///
/// Any future can be dropped at any time, for example in a `select!`. What was dropped before it
/// was ready:
///
/// - **Reading,** such as [`next_request`](Self::next_request), [`next`](Self::next) or
///   [`RequestUpdates::next`]: nothing is lost, and the next call gets it.
/// - **Requests,** such as [`subscribe`](Self::subscribe): the request is cancelled. Only an update
///   goes on, and its answer is lost.
/// - **Writing,** of an object or a piece of it: nothing was written. What was to be written goes
///   with the future, so keep a clone to send it again. What has returned `Ok` is accepted, once.
///   With a [`PayloadPermit`], a piece stays with the caller while it waits.
/// - **Closing,** with [`goaway`](Self::goaway), [`drain`](Self::drain) and [`close`](Self::close):
///   once it was polled, it goes on in the background.
///
/// To end a track or a stream does not wait, so there is no future.
#[derive(Debug)]
pub struct MoQTSession<M: Mode = Endpoint> {
    handle: Handle,
    setup: Arc<Setup>,
    version: Version,
    mode: PhantomData<M>,
}

/// Fails to compile if a session or a part of it cannot move to another task.
const _: () = {
    const fn assert_send<T: Send + Sync + 'static>() {}
    assert_send::<MoQTSession>();
    assert_send::<Request>();
    assert_send::<SubscriptionHandle>();
    assert_send::<TrackPublisher>();
    assert_send::<StreamPublisher>();
    assert_send::<FetchHandle>();
    assert_send::<RequestNotices>();
    assert_send::<RequestUpdates>();
    assert_send::<FetchPublisher>();
    assert_send::<FetchStreamPublisher>();
    assert_send::<PublishNamespaceHandle>();
    assert_send::<PublishedNamespace>();
    assert_send::<SubscribeNamespaceHandle>();
    assert_send::<NamespacePublishHandle>();
    assert_send::<SubscribeTracksHandle>();
    assert_send::<TracksPublishHandle>();
    assert_send::<MoQTSession<mode::Relay>>();
    assert_send::<PayloadPermit<'static>>();
    assert_send::<Error>();
};

/// What is the same in both modes.
type Begun = (Handle, Arc<Setup>, Version);

fn open(
    runtime: &Arc<dyn Runtime>,
    transport: &dyn Transport,
    addr: SocketAddr,
    uri: &str,
    mut config: Config,
) -> Result<(Box<dyn Connection>, Config), Error> {
    let mut uri: MoQUri = uri.parse()?;
    let setup = &mut config.setup;
    setup.path.get_or_insert_with(|| uri.path().to_owned());
    setup
        .authority
        .get_or_insert_with(|| uri.authority().to_owned());
    config.check(runtime, Role::Client)?;

    // What the application has set in the configuration counts more.
    let Setup {
        authority, path, ..
    } = &config.setup;
    uri.ask_for(authority.as_deref(), path.as_deref());
    Ok((transport.connect(addr, &uri)?, config))
}

/// Not generic, so that there is one copy of it in a program. If the future is dropped, the
/// connection ends.
async fn begin(
    runtime: Arc<dyn Runtime>,
    connection: Box<dyn Connection>,
    role: Role,
    config: Config,
    is_raw: bool,
) -> Result<Begun, Error> {
    let front = if is_raw {
        FrontEnd::raw()
    } else {
        FrontEnd::handles()
    };
    let inner = Arc::new(MoQTSessionRef::new(runtime.clone(), front));
    let handle = Handle::new(inner.clone());
    runtime.spawn(Box::pin(MoQDriver::new(inner, connection, role, config)));
    let begun = handle
        .wait(&handle.signals.phase_changed, |state| state.poll_begun())
        .await;
    let (setup, version) = begun?;
    Ok((handle, setup, version))
}

impl<M: Mode> Drop for MoQTSession<M> {
    fn drop(&mut self) {
        self.handle.with(|state| state.drop_session());
    }
}

/// What a session has in any mode.
impl<M: Mode> MoQTSession<M> {
    pub(crate) fn new((handle, setup, version): Begun) -> Self {
        Self {
            handle,
            setup,
            version,
            mode: PhantomData,
        }
    }

    // --- The begin

    /// Connects to a server. Returns when the server has sent its SETUP.
    ///
    /// `addr` is where the packets go. `uri` begins with `moqt://`: the certificate must be for its
    /// host, and its path says what we want there. Looking up the address of the host is up to the
    /// application, because each runtime has its own way.
    ///
    /// The mode is the one of the type: see [above](Self#which-mode-it-is).
    ///
    /// If nobody answers at `addr`, this can take 30 seconds, until the transport gives up. For less,
    /// see [deadlines](crate#deadlines).
    ///
    /// # Errors
    ///
    /// - [`Error::InvalidUri`] if `uri` is not the URI of a MOQT server.
    /// - [`Error::Api`] if `config` has something that a client must not send.
    /// - [`Error::Transport`] if there is no connection.
    /// - [`Error::Closed`] if the two sides cannot agree.
    pub async fn connect(
        runtime: Arc<dyn Runtime>,
        transport: &dyn Transport,
        addr: SocketAddr,
        uri: &str,
        config: Config,
    ) -> Result<Self, Error> {
        let (connection, config) = open(&runtime, transport, addr, uri, config)?;
        Ok(Self::new(
            begin(runtime, connection, Role::Client, config, M::IS_RAW).await?,
        ))
    }

    /// Begins a session on a connection that a client has opened. Returns when the client has sent
    /// its SETUP.
    ///
    /// The connection comes from `Transport::accept`. Call this in a task of its own, so that one
    /// slow client does not hold up the next one. The [crate documentation](crate#a-server) has an
    /// example.
    ///
    /// The mode is the one of the type: see [above](Self#which-mode-it-is).
    ///
    /// # Errors
    ///
    /// - [`Error::Api`] if `config` has something that a server must not send.
    /// - [`Error::Transport`] if the handshake fails.
    /// - [`Error::Closed`] if the two sides cannot agree.
    pub async fn accept(
        runtime: Arc<dyn Runtime>,
        connection: Box<dyn Connection>,
        config: Config,
    ) -> Result<Self, Error> {
        config.check(&runtime, Role::Server)?;
        Ok(Self::new(
            begin(runtime, connection, Role::Server, config, M::IS_RAW).await?,
        ))
    }

    /// Returns the version of the protocol that the two sides have agreed on.
    pub fn version(&self) -> Version {
        self.version
    }

    /// Returns the SETUP of the peer.
    ///
    /// That of a client has the path and the authority that it wants, even if it was WebTransport
    /// that has brought them. A server that does not have them uses
    /// [`close_with`](Self::close_with).
    pub fn peer_setup(&self) -> &Setup {
        &self.setup
    }

    // --- The end

    /// Returns whether the session has ended, for any reason. Nothing more goes in then, but what has
    /// come before the end can still be read.
    pub fn is_closed(&self) -> bool {
        self.handle.with(|state| state.has_ended())
    }

    /// Asks the peer to go, and waits until it has.
    ///
    /// New requests are refused, and the session closes when the open ones have ended. This goes on
    /// even if the future is dropped.
    ///
    /// # Errors
    ///
    /// [`Error::Closed`] with [`GOAWAY_TIMEOUT`](moqp::code::SessionCloseErrorCode::GOAWAY_TIMEOUT)
    /// if requests are still open after [`Goaway::timeout`].
    pub async fn goaway(&self, goaway: Goaway) -> Result<(), Error> {
        self.handle
            .with(|state| state.command(Command::Goaway(goaway)))?;
        self.wait_until_over().await
    }

    /// Waits until all open requests have ended and the peer has received everything, and closes
    /// the session then.
    ///
    /// New requests are refused, ours and those of the peer. The peer is not asked to go, so if it
    /// has requests that do not end, neither does this. It goes on even if the future is dropped.
    pub async fn drain(&self) -> Result<(), Error> {
        self.handle.with(|state| state.command(Command::Drain))?;
        self.wait_until_over().await
    }

    /// Closes the session at once, and waits until the peer has been told. What has not arrived yet
    /// is lost.
    pub async fn close(&self) {
        self.close_with(SessionCloseErrorCode::NO_ERROR, "").await;
    }

    /// Closes the session at once with a code and a reason for the peer, and waits until it has
    /// been told.
    ///
    /// It waits until the code has been sent, and not for an answer. With the transports of this
    /// crate, that takes a second at most, even if the peer is gone.
    pub async fn close_with(&self, code: SessionCloseErrorCode, reason: impl Into<String>) {
        let reason = reason.into();
        // An error: it has ended already. A client may be gone before it has the code.
        let _ = self
            .handle
            .with(|state| state.command(Command::Close { code, reason }));
        let _ = self.wait_until_over().await;
    }

    async fn wait_until_over(&self) -> Result<(), Error> {
        let phase_changed = &self.handle.signals.phase_changed;
        self.handle
            .wait(phase_changed, |state| state.poll_over())
            .await
    }
}
