//! The async API: a session, and handles for everything in it.
//!
//! Each method calls the core directly, under a lock, and wakes the driver. The driver
//! wakes whoever waits for what has come.

mod events;
mod request;
pub(crate) mod state;
mod stream_publisher;
mod subscription_handle;
mod track_publisher;

use std::future::poll_fn;
use std::net::SocketAddr;
use std::pin::pin;
use std::sync::Arc;
use std::task::Poll;
use std::time::{Duration, Instant};

use moqp::{
    Command, ControlMessage, Event, Goaway, MoQSettings, PublishRequest, Role,
    SessionCloseErrorCode, Setup, SubscribeRequest, TransportType, Version,
};

use self::state::{Handle, MoQSessionRef};
use crate::moq_driver::MoQDriver;
use crate::runtime::{Alarm, Runtime};
use crate::transport::{Connection, Transport};
use crate::{Error, MoQUri, TransportError};

pub use self::request::{IncomingRequest, Request};
pub use self::stream_publisher::StreamPublisher;
pub use self::subscription_handle::SubscriptionHandle;
pub use self::track_publisher::TrackPublisher;

/// If a host has several addresses, each but the last one has this much time.
const NEXT_ADDRESS: Duration = Duration::from_secs(5);

/// How a session begins.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct Config {
    /// What our SETUP says. Over QUIC, a client also sends the path and the authority of
    /// its URI, unless they are set here.
    pub setup: Setup,
    pub settings: MoQSettings,
    /// Bytes of one subscription that wait in its `SubscriptionHandle`. When there are
    /// more, they wait in the core, which has limits of its own, and then the peer has to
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
    handle: Handle,
    setup: Arc<Setup>,
    version: Version,
}

/// Fails to compile if a session or a part of it cannot move to another task.
const _: () = {
    const fn assert_send<T: Send + Sync + 'static>() {}
    assert_send::<MoQSession>();
    assert_send::<Request>();
    assert_send::<SubscriptionHandle>();
    assert_send::<TrackPublisher>();
    assert_send::<StreamPublisher>();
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

    /// Connects to the server at `uri`, which begins with `moqt://`. Returns when the
    /// server has sent its SETUP.
    ///
    /// If the host has several addresses, they are tried one after the other.
    pub async fn connect(
        runtime: Arc<dyn Runtime>,
        transport: &dyn Transport,
        uri: &str,
        mut config: Config,
    ) -> Result<Self, Error> {
        let uri: MoQUri = uri.parse()?;
        let setup = &mut config.setup;
        setup.path.get_or_insert_with(|| uri.path().to_owned());
        setup
            .authority
            .get_or_insert_with(|| uri.authority().to_owned());
        // Its mistakes are found before anybody hears of us.
        config.begin(
            runtime.now(),
            Version::ALL[0],
            Role::Client,
            TransportType::Quic,
        )?;

        let addresses = match uri.host().parse() {
            Ok(address) => vec![SocketAddr::new(address, uri.port())],
            Err(_) => {
                let addresses = runtime.resolve_host(uri.host(), uri.port()).await;
                addresses.map_err(TransportError::new)?
            }
        };
        let mut result = Err(TransportError::new("the host has no address").into());
        let last = addresses.len().saturating_sub(1);
        for (index, remote) in addresses.into_iter().enumerate() {
            let connection = match transport.connect(remote, &uri) {
                Ok(connection) => connection,
                Err(error) => {
                    log::debug!("{remote}: {error}");
                    result = Err(error.into());
                    continue;
                }
            };
            let limit = (index < last).then(|| runtime.now() + NEXT_ADDRESS);
            let session = Self::begin(runtime.clone(), connection, Role::Client, config.clone());
            result = before(&*runtime, limit, session).await;
            if !matches!(result, Err(Error::Transport(_))) {
                break;
            }
        }
        result
    }

    /// Takes a connection of `Transport::accept`. Returns when the client has sent its
    /// SETUP.
    pub async fn accept(
        runtime: Arc<dyn Runtime>,
        connection: Box<dyn Connection>,
        config: Config,
    ) -> Result<Self, Error> {
        config.begin(
            runtime.now(),
            Version::ALL[0],
            Role::Server,
            TransportType::Quic,
        )?;
        Self::begin(runtime, connection, Role::Server, config).await
    }

    /// If the future is dropped, the connection ends.
    async fn begin(
        runtime: Arc<dyn Runtime>,
        connection: Box<dyn Connection>,
        role: Role,
        config: Config,
    ) -> Result<Self, Error> {
        let max_items = config.subscription_receive;
        let inner = Arc::new(MoQSessionRef::new(runtime.clone(), max_items));
        let handle = Handle::new(inner.clone());
        runtime.spawn(Box::pin(MoQDriver::new(inner, connection, role, config)));
        let begun = poll_fn(|cx| handle.with(|state| state.poll_begun(cx))).await;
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
    /// wants. If a server does not have them, it uses `close_with`.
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

    /// The next request of the peer. `None`: the session has ended without an error.
    pub async fn next_request(&self) -> Result<Option<Request>, Error> {
        loop {
            let next = poll_fn(|cx| self.handle.with(|state| state.poll_request(cx))).await?;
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
    /// Nobody has to call this. If too many optional events wait, the oldest ones go, and
    /// `Event::Lost` counts them.
    pub async fn next_event(&self) -> Result<Option<Event>, Error> {
        poll_fn(|cx| self.handle.with(|state| state.poll_event(cx))).await
    }

    /// Asks the peer to go, and waits until it has. New requests are refused, and the
    /// session closes when the open ones have ended. If `Goaway::timeout` is over before,
    /// it closes with GOAWAY_TIMEOUT, which is an error here.
    ///
    /// This also goes on if the future is dropped.
    pub async fn goaway(&self, goaway: Goaway) -> Result<(), Error> {
        self.handle
            .with(|state| state.command(Command::Goaway(goaway)))?;
        poll_fn(|cx| self.handle.with(|state| state.poll_over(cx))).await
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
        let _ = poll_fn(|cx| self.handle.with(|state| state.poll_over(cx))).await;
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

/// `deadline`: then the future is dropped.
async fn before<T>(
    runtime: &dyn Runtime,
    deadline: Option<Instant>,
    future: impl Future<Output = Result<T, Error>>,
) -> Result<T, Error> {
    let mut future = pin!(future);
    let mut alarm = Alarm::default();
    poll_fn(|cx| {
        if let Poll::Ready(result) = future.as_mut().poll(cx) {
            return Poll::Ready(result);
        }
        if alarm.poll(runtime, deadline, cx).is_some() {
            let error = TransportError::new("the server does not answer");
            return Poll::Ready(Err(error.into()));
        }
        Poll::Pending
    })
    .await
}
