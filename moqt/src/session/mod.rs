//! The async API: a session, and handles for everything in it.
//!
//! Each method calls the core directly, under a lock, and wakes the driver. The driver
//! wakes whoever waits for what has come.

mod events;
mod fetch_handle;
mod fetch_publisher;
mod namespace_request;
mod publish_namespace_handle;
mod relay_session;
mod reports;
mod request;
pub(crate) mod state;
mod stream_publisher;
mod subscribe_namespace_handle;
mod subscribe_tracks_handle;
mod subscription_handle;
mod track_publisher;

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Instant;

use moqp::{
    Command, ControlMessage, Event, Fetch, Goaway, MoQSettings, PublishNamespace, PublishRequest,
    RequestId, ResetStreamErrorCode, Role, SessionCloseErrorCode, Setup, SubscribeNamespace,
    SubscribeRequest, SubscribeTracks, TrackStatus, TrackStatusOk, TransportType, Version,
};

use self::state::{Handle, MoQSessionRef, State};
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

/// How a session begins.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct Config {
    /// What our SETUP says. Over QUIC, a client also sends the path and the authority of
    /// its URI, unless they are set here.
    pub setup: Setup,
    pub settings: MoQSettings,
    /// Bytes of one subscription that wait in its `SubscriptionHandle`, or of a FETCH in its
    /// `FetchHandle`. When there are more, they wait in the core, which has limits of its own, and then the peer has to
    /// wait. When the session ends, everything that the core has comes at once.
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

/// One session with one peer. It can publish and subscribe, whoever has connected.
///
/// A task in the background moves the messages and keeps the time, also while the
/// application is busy. Everything here can be cloned or sent to other tasks, so that
/// each request can have its own.
///
/// The session lives as long as there is a clone of this or any other handle. After that,
/// it sends what is left, and closes in the background. `close` also waits until the peer
/// has been told, which a program should do before it ends.
///
/// Futures can be dropped at any time. Nothing is lost then, and nothing sent twice.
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
        self.handle.with(|state| state.sessions += 1);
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

    /// Connects to the server at `addr`. Returns when the server has sent its SETUP.
    ///
    /// `uri` begins with `moqt://`. Its host is the one that the certificate must be for,
    /// and its path is what we want there. Looking up the address is up to the
    /// application, as each runtime has its own way.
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

    /// Takes a connection of `Transport::accept`. Returns when the client has sent its
    /// SETUP.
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
            .wait(&handle.shared.phase_changed, |state| state.poll_begun())
            .await;
        let (setup, version) = begun?;
        Ok(Self {
            handle,
            setup,
            version,
        })
    }

    /// The version of MOQT that the two sides have agreed on.
    pub fn version(&self) -> Version {
        self.version
    }

    /// The SETUP of the peer. That of a client has the path and the authority that it
    /// wants, also if it was WebTransport that has brought them. If a server does not have them, it uses `close_with`.
    pub fn peer_setup(&self) -> &Setup {
        &self.setup
    }

    // --- Requests

    /// Returns when the publisher has accepted. If the future is dropped, the request is
    /// cancelled.
    pub async fn subscribe(&self, request: SubscribeRequest) -> Result<SubscriptionHandle, Error> {
        let message = ControlMessage::Subscribe(request);
        let request_id = self.handle.with(|state| state.request(message))?;
        let mut subscription = SubscriptionHandle::new(self.handle.clone(), request_id);
        subscription.wait_for_ok().await?;
        Ok(subscription)
    }

    /// Offers a track. Returns when the subscriber has accepted. If the future is
    /// dropped, the request is cancelled.
    pub async fn publish(&self, request: PublishRequest) -> Result<TrackPublisher, Error> {
        let message = ControlMessage::Publish(request);
        let request_id = self.handle.with(|state| state.request(message))?;
        let mut publisher = TrackPublisher::new(self.handle.clone(), request_id);
        publisher.wait_for_ok().await?;
        Ok(publisher)
    }

    /// Asks for objects that were published already. This does not wait for the publisher:
    /// `FetchHandle::fetch_ok` does, and `FetchHandle::next` has the objects.
    ///
    /// For those before a new subscription, use `fill` in the parameters of `subscribe`. It
    /// leaves no gap between the two.
    pub fn fetch(&self, fetch: Fetch) -> Result<FetchHandle, Error> {
        let message = ControlMessage::Fetch(fetch);
        let request_id = self.handle.with(|state| state.request(message))?;
        Ok(FetchHandle::new(self.handle.clone(), request_id))
    }

    /// Asks how far a track is, without subscribing. If the future is dropped, the request is
    /// cancelled.
    pub async fn track_status(&self, track_status: TrackStatus) -> Result<TrackStatusOk, Error> {
        struct Waiting<'a>(&'a Handle, RequestId);
        impl Drop for Waiting<'_> {
            fn drop(&mut self) {
                let request_id = self.1;
                let code = Some(ResetStreamErrorCode::CANCELLED);
                let cancel = Command::Cancel { request_id, code };
                self.0
                    .with(|state| state.drop_track(request_id, Some(cancel)));
            }
        }
        let message = ControlMessage::TrackStatus(track_status);
        let request_id = self.handle.with(|state| state.request(message))?;
        let _waiting = Waiting(&self.handle, request_id);
        match subscription_handle::answer(&self.handle, request_id).await? {
            ControlMessage::TrackStatusOk(ok) => Ok(ok),
            _ => Ok(TrackStatusOk::default()), // The core gives no other answer.
        }
    }

    /// Tells the peer that we have tracks in a namespace. Returns when it has accepted. If the
    /// future is dropped, the request is cancelled.
    pub async fn publish_namespace(
        &self,
        publish_namespace: PublishNamespace,
    ) -> Result<PublishNamespaceHandle, Error> {
        let message = ControlMessage::PublishNamespace(publish_namespace);
        let request_id = self.handle.with(|state| state.request(message))?;
        let mut namespace = PublishNamespaceHandle::new(self.handle.clone(), request_id);
        namespace.wait_for_ok().await?;
        Ok(namespace)
    }

    /// Asks which namespaces there are, also from now on. Returns when the publisher has
    /// accepted. If the future is dropped, the request is cancelled.
    ///
    /// The prefix must not overlap with that of another one that is open.
    pub async fn subscribe_namespace(
        &self,
        subscribe_namespace: SubscribeNamespace,
    ) -> Result<SubscribeNamespaceHandle, Error> {
        let message = ControlMessage::SubscribeNamespace(subscribe_namespace);
        let request_id = self.handle.with(|state| state.request(message))?;
        let mut subscription = SubscribeNamespaceHandle::new(self.handle.clone(), request_id);
        subscription.wait_for_ok().await?;
        Ok(subscription)
    }

    /// Asks for every track in some namespaces, also from now on. Returns when the publisher has
    /// accepted. If the future is dropped, the request is cancelled.
    ///
    /// Each track comes as a `Request::Publish` of `next_request`. It may be there before this
    /// returns. The prefix must not overlap with that of another one that is open.
    pub async fn subscribe_tracks(
        &self,
        subscribe_tracks: SubscribeTracks,
    ) -> Result<SubscribeTracksHandle, Error> {
        let message = ControlMessage::SubscribeTracks(subscribe_tracks);
        let request_id = self.handle.with(|state| state.request(message))?;
        let mut subscription = SubscribeTracksHandle::new(self.handle.clone(), request_id);
        subscription.wait_for_ok().await?;
        Ok(subscription)
    }

    /// The next request of the peer. `None`: the session has ended without an error.
    pub async fn next_request(&self) -> Result<Option<Request>, Error> {
        loop {
            let next = self
                .handle
                .wait(&self.handle.shared.request_received, State::poll_request)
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

    /// What concerns the whole session: `Event::Goaway`, and the optional events that
    /// `Config::settings` turns on. `None`: the session has ended without an error.
    ///
    /// Two messages about a single request come here as well, so that whoever reads a track
    /// does not have to stop for them. They are `Event::Control` with the `request_id` of the
    /// handle: `PublishStateNotify` says that a publisher has changed our subscription, and
    /// `Goaway` that we should make this request again, somewhere else, and drop the handle.
    ///
    /// Nobody has to call this. If too many optional events wait, the oldest ones go, and
    /// `Event::Lost` counts them.
    pub async fn next_event(&self) -> Result<Option<Event>, Error> {
        self.handle
            .wait(&self.handle.shared.event_received, State::poll_event)
            .await
    }

    /// Asks the peer to go, and waits until it has. New requests are refused, and the
    /// session closes when the open ones have ended. If `Goaway::timeout` is over before,
    /// it closes with GOAWAY_TIMEOUT, which is an error here.
    ///
    /// This also goes on if the future is dropped.
    pub async fn goaway(&self, goaway: Goaway) -> Result<(), Error> {
        self.handle
            .with(|state| state.command(Command::Goaway(goaway)))?;
        self.wait_until_over().await
    }

    /// Makes no new requests and refuses those of the peer, and waits until the open ones have ended
    /// and the peer has everything. Then the session closes. The peer is not asked to go, so if it
    /// has requests that do not end, neither does this.
    ///
    /// This also goes on if the future is dropped.
    pub async fn drain(&self) -> Result<(), Error> {
        self.handle.with(|state| state.command(Command::Drain))?;
        self.wait_until_over().await
    }

    /// Ends the session at once, and waits until the peer has been told. What has not
    /// arrived yet is lost.
    pub async fn close(&self) {
        self.close_with(SessionCloseErrorCode::NO_ERROR, "").await;
    }

    /// The same, with a reason for the peer.
    pub async fn close_with(&self, code: SessionCloseErrorCode, reason: impl Into<String>) {
        let reason = reason.into();
        // An error: it has ended already. A client may be gone before it has the code.
        let _ = self
            .handle
            .with(|state| state.command(Command::Close { code, reason }));
        let _ = self.wait_until_over().await;
    }

    async fn wait_until_over(&self) -> Result<(), Error> {
        let phase_changed = &self.handle.shared.phase_changed;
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
