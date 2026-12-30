//! The async layer of MoQ Transport, drafts 18 and 22.
//!
//! The protocol itself is in [`moqp`](proto), without I/O. This crate connects it with two
//! things, each behind a trait:
//!
//! - a [`Runtime`] for tasks, timers and sockets. With the feature `runtime-tokio`, there is
//!   `TokioRuntime`, and with `runtime-smol`, there is `SmolRuntime`. Trait and
//!   implementations are those of [`quinn`], whose sockets send and receive many packets
//!   with one system call where the system can do that;
//! - a [`Transport`], which makes a [`Connection`] for each session. With the feature
//!   `transport-quinn`, there is `QuinnTransport` in `transport::quic::quinn`, for QUIC. With
//!   `transport-quiche`, there is `QuicheTransport` in `transport::quic::quiche`, for QUIC as well.
//!   For WebTransport, there are `QuinnWebTransport` in `transport::web_transport::quinn` with
//!   the feature `web-transport-quinn`, and `QuicheWebTransport` in
//!   `transport::web_transport::quiche` with `web-transport-quiche`.
//!
//! A [`MoQSession`] is one session with one peer, for clients and servers alike. A task in the
//! background moves its messages and keeps its time. The session and the handles that it gives
//! out can go to other tasks, and any future can be dropped without losing anything.
//!
//! # A subscriber
//!
//! ```rust,no_run
//! use std::net::SocketAddr;
//! use std::sync::Arc;
//!
//! use moqt::proto::{FullTrackName, SubscribeRequest, TrackItem, TrackNamespace};
//! use moqt::{Config, Error, MoQSession, Runtime, Transport};
//!
//! async fn watch(
//!     runtime: Arc<dyn Runtime>,
//!     transport: &dyn Transport,
//!     addr: SocketAddr,
//! ) -> Result<(), Error> {
//!     let uri = "moqt://relay.example.com:4433/live";
//!     let config = Config::default();
//!     let session = MoQSession::connect(runtime, transport, addr, uri, config).await?;
//!     let track = FullTrackName::new(TrackNamespace::new(["clock"]), "date");
//!     let mut subscription = session.subscribe(SubscribeRequest::new(track)).await?;
//!     while let Some(item) = subscription.next().await? {
//!         if let TrackItem::ObjectPayload { payload, .. } = item {
//!             println!("{} bytes", payload.len());
//!         }
//!     }
//!     session.close().await;
//!     Ok(())
//! }
//! ```
//!
//! # A server
//!
//! Each connection has a session of its own, and any number of them run at once. How many
//! clients may be connected is up to the transport.
//!
//! ```rust,no_run
//! use std::sync::Arc;
//!
//! use moqt::proto::{RequestError, RequestErrorCode, SubscribeOk};
//! use moqt::{Config, Error, MoQSession, Request, Runtime, TrackPublisher, Transport};
//!
//! async fn serve(runtime: Arc<dyn Runtime>, transport: &dyn Transport) {
//!     while let Some(connection) = transport.accept().await {
//!         let session = MoQSession::accept(runtime.clone(), connection, Config::default());
//!         // The next client does not wait for this one, not even for its handshake.
//!         runtime.spawn(Box::pin(async {
//!             if let Err(error) = serve_session(session.await).await {
//!                 eprintln!("a session has ended: {error}");
//!             }
//!         }));
//!     }
//! }
//!
//! async fn serve_session(session: Result<MoQSession, Error>) -> Result<(), Error> {
//!     let session = session?;
//!     while let Some(request) = session.next_request().await? {
//!         match request {
//!             // A real server gives each track a task of its own.
//!             Request::Subscribe(request) => publish(request.accept(SubscribeOk::default())?).await?,
//!             other => other.reject(RequestError::new(RequestErrorCode::NOT_SUPPORTED, ""))?,
//!         }
//!     }
//!     Ok(())
//! }
//! # async fn publish(_: TrackPublisher) -> Result<(), Error> { Ok(()) }
//! ```
//!
//! # A relay
//!
//! A [`MoQRelaySession`] has no handles. It passes on everything as it comes, for a relay that
//! has its own way to keep requests apart, like the one of the crate `moqr`.
//!
//! # What a handle does when it is dropped
//!
//! | Handle | Dropped |
//! | --- | --- |
//! | [`MoQSession`] | The session goes on as long as another handle is there |
//! | [`MoQRelaySession`] | The session closes |
//! | [`Request`], [`IncomingRequest`] | The request is refused |
//! | [`SubscriptionHandle`], [`FetchHandle`] | The request is cancelled |
//! | [`TrackPublisher`] | The track ends with an error. `publish_done` ends it in good order |
//! | [`StreamPublisher`] | The stream is reset. `end_of_subgroup` ends it in good order |
//! | [`FetchPublisher`] | The FETCH ends with an error, unless its answer and its stream have begun |
//! | [`FetchStreamPublisher`] | The stream is reset. `end_of_fetch` ends it in good order |
//! | [`PublishNamespaceHandle`] | The namespace is withdrawn |
//! | [`SubscribeNamespaceHandle`], [`SubscribeTracksHandle`] | The request is cancelled. Tracks that have come go on |
//! | [`PublishedNamespace`], [`NamespacePublishHandle`], [`TracksPublishHandle`] | The request ends with an error. `finish` ends it in good order |

#![warn(rust_2018_idioms)]

mod driver;
mod error;
mod session;
#[cfg(test)]
mod test;
pub mod transport;
mod uri;

pub use moqp as proto;

pub use error::{Error, TransportError};
pub use session::{
    Config, FetchHandle, FetchPublisher, FetchStreamPublisher, IncomingRequest, MoQRelaySession,
    MoQSession, NamespaceEvent, NamespacePublishHandle, PublishNamespaceHandle, PublishedNamespace,
    Request, SessionOutput, StreamPublisher, SubscribeNamespaceHandle, SubscribeTracksHandle,
    SubscriptionHandle, TrackPublisher, TracksPublishHandle,
};
pub use transport::{Connected, Connection, Transport};
pub use uri::MoQUri;

// The async runtime is the one of `quinn`. For another one, implement `Runtime`. `udp` has
// the types of its sockets.
#[cfg(feature = "runtime-smol")]
pub use quinn::SmolRuntime;
#[cfg(feature = "runtime-tokio")]
pub use quinn::TokioRuntime;
pub use quinn::{AsyncTimer, AsyncUdpSocket, Runtime, UdpPoller, default_runtime, udp};

/// The examples in the README have to work, too.
#[cfg(doctest)]
#[doc = include_str!("../README.md")]
struct ReadmeDoctests;
