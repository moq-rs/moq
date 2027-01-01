//! The async API: a session, and handles for everything in it.
//!
//! Each method calls the core directly, under a lock, and wakes the driver. The driver wakes
//! whoever waits for what has come.

mod core_session;
mod events;
mod fetch_handle;
mod fetch_publisher;
pub(crate) mod handles;
mod namespace_request;
mod publish_namespace_handle;
mod raw;
mod relay_session;
mod reports;
mod request;
pub(crate) mod state;
mod stream_publisher;
mod subscribe_namespace_handle;
mod subscribe_tracks_handle;
mod subscription_handle;
mod track_publisher;
mod wakes;
mod writers;

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Instant;

use moqp::{
    Command, ControlMessage, Event, Fetch, Goaway, MoQSettings, PublishNamespace, PublishRequest,
    RequestId, ResetStreamErrorCode, Role, SessionCloseErrorCode, Setup, SubscribeNamespace,
    SubscribeRequest, SubscribeTracks, TrackStatus, TrackStatusOk, TransportType, Version,
};

use self::state::{Handle, MoQSessionRef};
use crate::Runtime;
use crate::driver::MoQDriver;
use crate::transport::{Connection, Transport};
use crate::{Error, MoQUri};

pub use self::fetch_handle::FetchHandle;
pub use self::fetch_publisher::{FetchPublisher, FetchStreamPublisher};
pub use self::publish_namespace_handle::{PublishNamespaceHandle, PublishedNamespace};
pub use self::relay_session::{MoQRelaySession, SessionOutput};
pub use self::request::{IncomingRequest, Request};
pub use self::stream_publisher::StreamPublisher;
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
///
/// let mut config = Config::default();
/// config.settings.setup_timeout = Duration::from_secs(10);
/// config.setup.moqt_implementation = Some("player/1.0".into());
/// ```
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct Config {
    /// What the SETUP of this side says.
    ///
    /// Over native QUIC, a client also sends the path and the authority of its URI, unless they are
    /// set here.
    pub setup: Setup,
    /// The limits and timeouts of the session.
    pub settings: MoQSettings,
    /// How many bytes may wait in the handle of a subscription or a FETCH. The default is 256 KiB.
    ///
    /// What does not fit there waits in the core, which has limits of its own in
    /// [`settings`](Self::settings), and then the peer has to wait. When the session ends, the
    /// handles get everything that the core still has.
    pub subscription_receive: usize,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            setup: Setup::default(),
            settings: MoQSettings::default(),
            subscription_receive: 256 << 10,
        }
    }
}

impl Config {
    /// Creates a configuration from its two main parts.
    pub fn new(setup: Setup, settings: MoQSettings) -> Self {
        Self {
            setup,
            settings,
            ..Self::default()
        }
    }

    /// Finds mistakes before anybody hears of us.
    fn check(&self, runtime: &Arc<dyn Runtime>, role: Role) -> Result<(), moqp::Error> {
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
/// There is only this type for clients and servers, and both sides can publish and subscribe. Each
/// request returns a handle:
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
/// # Tasks
///
/// A task in the background moves the messages and keeps the time, also while the application is
/// busy. A session can be cloned, and all handles can go to other tasks, so that each request can
/// have its own.
///
/// # The end
///
/// The session lives as long as there is a clone of it or any other handle. After that, it sends
/// what is left, and closes in the background. [`close`](Self::close) also waits until the peer has
/// been told, which a program should do before it exits.
///
/// # Cancel safety
///
/// Any future can be dropped at any time, for example in a `select!`. What was dropped before it
/// was ready:
///
/// - **Reading,** such as [`next_request`](Self::next_request): nothing is lost, and the next call
///   gets it.
/// - **Requests,** such as [`subscribe`](Self::subscribe): the request is cancelled. Only an update
///   goes on, and its answer is lost.
/// - **Writing,** of an object or a piece of it: nothing was written. What was to be written goes
///   with the future, so keep a clone to send it again. What has returned `Ok` is accepted, once.
/// - **Closing,** with [`goaway`](Self::goaway), [`drain`](Self::drain) and [`close`](Self::close):
///   once it was polled, it goes on in the background.
///
/// To end a track or a stream does not wait, so there is no future.
#[derive(Debug)]
pub struct MoQSession {
    pub(crate) handle: Handle,
    pub(crate) setup: Arc<Setup>,
    pub(crate) version: Version,
}

/// Fails to compile if a session or a part of it cannot move to another task.
const _: () = {
    const fn assert_send<T: Send + Sync + 'static>() {}
    assert_send::<MoQSession>();
    assert_send::<Request>();
    assert_send::<SubscriptionHandle>();
    assert_send::<TrackPublisher>();
    assert_send::<StreamPublisher>();
    assert_send::<FetchHandle>();
    assert_send::<FetchPublisher>();
    assert_send::<FetchStreamPublisher>();
    assert_send::<PublishNamespaceHandle>();
    assert_send::<PublishedNamespace>();
    assert_send::<SubscribeNamespaceHandle>();
    assert_send::<NamespacePublishHandle>();
    assert_send::<SubscribeTracksHandle>();
    assert_send::<TracksPublishHandle>();
    assert_send::<MoQRelaySession>();
    assert_send::<Error>();
};

impl Clone for MoQSession {
    fn clone(&self) -> Self {
        self.handle.handles(|handles, _| handles.add_session());
        Self {
            handle: self.handle.clone(),
            setup: self.setup.clone(),
            version: self.version,
        }
    }
}

impl Drop for MoQSession {
    fn drop(&mut self) {
        self.handle.with(|state| state.drop_session());
    }
}

impl MoQSession {
    // --- The begin

    /// Connects to a server. Returns when the server has sent its SETUP.
    ///
    /// `addr` is where the packets go. `uri` begins with `moqt://`: the certificate must be for its
    /// host, and its path says what we want there. Looking up the address of the host is up to the
    /// application, because each runtime has its own way.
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
        let (connection, config) = Self::open(&runtime, transport, addr, uri, config)?;
        Self::begin(runtime, connection, Role::Client, config, false).await
    }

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

    /// Begins a session on a connection that a client has opened. Returns when the client has sent
    /// its SETUP.
    ///
    /// The connection comes from `Transport::accept`. Call this in a task of its own, so that one
    /// slow client does not hold up the next one. The [crate documentation](crate#a-server) has an
    /// example.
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
        Self::begin(runtime, connection, Role::Server, config, false).await
    }

    /// `is_raw`: for a `MoQRelaySession`. If the future is dropped, the connection ends.
    async fn begin(
        runtime: Arc<dyn Runtime>,
        connection: Box<dyn Connection>,
        role: Role,
        config: Config,
        is_raw: bool,
    ) -> Result<Self, Error> {
        let max_items = config.subscription_receive;
        let inner = Arc::new(MoQSessionRef::new(runtime.clone(), max_items));
        if is_raw {
            inner.with(|state| state.set_raw());
        }
        let handle = Handle::new(inner.clone());
        runtime.spawn(Box::pin(MoQDriver::new(inner, connection, role, config)));
        let begun = handle
            .wait(&handle.signals.phase_changed, |state| state.poll_begun())
            .await;
        let (setup, version) = begun?;
        Ok(Self {
            handle,
            setup,
            version,
        })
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

    // --- Requests

    /// Asks for the objects of a track, and waits until the publisher has accepted.
    ///
    /// # Errors
    ///
    /// [`Error::Request`] if the publisher refuses.
    pub async fn subscribe(&self, request: SubscribeRequest) -> Result<SubscriptionHandle, Error> {
        let message = ControlMessage::Subscribe(request);
        let request_id = self
            .handle
            .handles(|handles, core| handles.request(core, message))?;
        let mut subscription = SubscriptionHandle::new(self.handle.clone(), request_id);
        subscription.wait_for_ok().await?;
        Ok(subscription)
    }

    /// Offers a track, and waits until the subscriber has accepted.
    ///
    /// # Errors
    ///
    /// [`Error::Request`] if the subscriber refuses.
    pub async fn publish(&self, request: PublishRequest) -> Result<TrackPublisher, Error> {
        let message = ControlMessage::Publish(request);
        let request_id = self
            .handle
            .handles(|handles, core| handles.request(core, message))?;
        let mut publisher = TrackPublisher::new(self.handle.clone(), request_id);
        publisher.wait_for_ok().await?;
        Ok(publisher)
    }

    /// Asks for objects that are already published.
    ///
    /// This does not wait for the publisher: [`FetchHandle::fetch_ok`] does, and
    /// [`FetchHandle::next`] returns the objects.
    ///
    /// To get the objects from before a new subscription, set
    /// [`fill`](moqp::SubscribeParameters::fill) in the parameters of
    /// [`subscribe`](Self::subscribe) instead. That leaves no gap between the past and the present.
    pub fn fetch(&self, fetch: Fetch) -> Result<FetchHandle, Error> {
        let message = ControlMessage::Fetch(fetch);
        let request_id = self
            .handle
            .handles(|handles, core| handles.request(core, message))?;
        Ok(FetchHandle::new(self.handle.clone(), request_id))
    }

    /// Asks what the publisher knows of a track, without subscribing.
    ///
    /// # Errors
    ///
    /// [`Error::Request`] if the publisher refuses, for example because it does not have the track.
    pub async fn track_status(&self, track_status: TrackStatus) -> Result<TrackStatusOk, Error> {
        struct Waiting<'a>(&'a Handle, RequestId);
        impl Drop for Waiting<'_> {
            fn drop(&mut self) {
                let request_id = self.1;
                let code = Some(ResetStreamErrorCode::CANCELLED);
                let cancel = Command::Cancel { request_id, code };
                self.0
                    .handles(|handles, core| handles.drop_track(core, request_id, Some(cancel)));
            }
        }
        let message = ControlMessage::TrackStatus(track_status);
        let request_id = self
            .handle
            .handles(|handles, core| handles.request(core, message))?;
        let _waiting = Waiting(&self.handle, request_id);
        match subscription_handle::answer(&self.handle, request_id).await? {
            ControlMessage::TrackStatusOk(ok) => Ok(ok),
            _ => Ok(TrackStatusOk::default()), // The core gives no other answer.
        }
    }

    /// Tells the peer that we have tracks in a namespace, and waits until it has accepted.
    ///
    /// # Errors
    ///
    /// [`Error::Request`] if the peer refuses.
    pub async fn publish_namespace(
        &self,
        publish_namespace: PublishNamespace,
    ) -> Result<PublishNamespaceHandle, Error> {
        let message = ControlMessage::PublishNamespace(publish_namespace);
        let request_id = self
            .handle
            .handles(|handles, core| handles.request(core, message))?;
        let mut namespace = PublishNamespaceHandle::new(self.handle.clone(), request_id);
        namespace.wait_for_ok().await?;
        Ok(namespace)
    }

    /// Asks which namespaces there are below a prefix, now and later, and waits until the publisher
    /// has accepted.
    ///
    /// The prefix must not overlap with that of another such request that is open.
    ///
    /// # Errors
    ///
    /// [`Error::Request`] if the publisher refuses.
    pub async fn subscribe_namespace(
        &self,
        subscribe_namespace: SubscribeNamespace,
    ) -> Result<SubscribeNamespaceHandle, Error> {
        let message = ControlMessage::SubscribeNamespace(subscribe_namespace);
        let request_id = self
            .handle
            .handles(|handles, core| handles.request(core, message))?;
        let mut subscription = SubscribeNamespaceHandle::new(self.handle.clone(), request_id);
        subscription.wait_for_ok().await?;
        Ok(subscription)
    }

    /// Asks for every track below a prefix, now and later, and waits until the publisher has
    /// accepted.
    ///
    /// Each track comes as a [`Request::Publish`] out of [`next_request`](Self::next_request),
    /// maybe even before this returns. The prefix must not overlap with that of another such
    /// request that is open.
    ///
    /// # Errors
    ///
    /// [`Error::Request`] if the publisher refuses.
    pub async fn subscribe_tracks(
        &self,
        subscribe_tracks: SubscribeTracks,
    ) -> Result<SubscribeTracksHandle, Error> {
        let message = ControlMessage::SubscribeTracks(subscribe_tracks);
        let request_id = self
            .handle
            .handles(|handles, core| handles.request(core, message))?;
        let mut subscription = SubscribeTracksHandle::new(self.handle.clone(), request_id);
        subscription.wait_for_ok().await?;
        Ok(subscription)
    }

    /// Waits for the next request of the peer. Returns `None` when the session has ended without an
    /// error.
    ///
    /// An application that serves nothing need not call this. The requests then wait without an
    /// answer.
    pub async fn next_request(&self) -> Result<Option<Request>, Error> {
        loop {
            let next = self
                .handle
                .wait(&self.handle.signals.request_received, |state| {
                    let (handles, core) = state.handles();
                    handles.poll_request(core)
                })
                .await?;
            let Some((request_id, message)) = next else {
                return Ok(None);
            };
            if let Some(request) = Request::new(&self.handle, request_id, message) {
                return Ok(Some(request));
            }
        }
    }

    // --- The whole session

    /// Waits for the next event that concerns the whole session. Returns `None` when the session
    /// has ended without an error.
    ///
    /// These are [`Event::Goaway`] and the optional events that [`Config::settings`] turns on.
    ///
    /// Two messages about a single request come here as well, so that whoever reads a track does
    /// not have to stop for them. They are an [`Event::Control`] with the `request_id` of the
    /// handle:
    ///
    /// - `PublishStateNotify`: a publisher has changed our subscription.
    /// - `Goaway`: we should make this request again somewhere else, and drop the handle.
    ///
    /// Nobody has to call this. If too many optional events wait, the oldest ones are thrown away,
    /// and [`Event::Lost`] counts them.
    pub async fn next_event(&self) -> Result<Option<Event>, Error> {
        self.handle
            .wait(&self.handle.signals.event_received, |state| {
                let (handles, core) = state.handles();
                handles.poll_event(core)
            })
            .await
    }

    /// Asks the peer to go, and waits until it has.
    ///
    /// New requests are refused, and the session closes when the open ones have ended. This goes on
    /// even if the future is dropped.
    ///
    /// # Errors
    ///
    /// [`Error::Closed`] with [`GOAWAY_TIMEOUT`](moqp::SessionCloseErrorCode::GOAWAY_TIMEOUT) if
    /// requests are still open after [`Goaway::timeout`].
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

    /// Does something with the session of the core, at the time that it gets as well. It
    /// is for what has no method here.
    ///
    /// A request that is made there needs a `RequestId::Local` below 2^63, and its events
    /// come from `next_event`. Its data has nowhere to go, so a subscription that is made
    /// there is cancelled when the first data comes. Do not poll the core: what comes out
    /// then is missing here. Nothing else happens in this session meanwhile, so do not
    /// wait in there, and do not use a handle of this session.
    pub fn with<T>(
        &self,
        action: impl FnOnce(&mut moqp::MoQSession, Instant) -> T,
    ) -> Result<T, Error> {
        self.handle
            .with(|state| state.call(|core, now| Ok(action(core, now))))
    }
}
