//! The async layer of MoQ Transport (MOQT), drafts 18 and 22, for clients, servers and relays.
//!
//! MOQT publishes and subscribes to live media, or to any other data, over QUIC and WebTransport.
//! The protocol itself is in the crate [`moqp`](proto), without I/O. This crate connects it with
//!
//! - an async [`Runtime`], like `tokio` or `smol`, for tasks, timers and sockets;
//! - a [`Transport`], which opens and accepts a [`Connection`] for each session.
//!
//! On top of them is a [`MoQTSession`]: one session with one peer, for clients and servers alike. A
//! task in the background moves its messages and keeps its time, so an application only awaits what
//! it wants.
//!
//! # Terms
//!
//! A *track* has a name in a *namespace*, and consists of *groups*, where a subscriber can begin. A
//! group has *objects*, for example the frames of a video. Its objects are in *subgroups*, and each
//! of them is one stream. Every request, like a SUBSCRIBE, has its own answer and its own end.
//!
//! # A client that subscribes
//!
//! It asks a relay, or a server, for a track, and reads the objects until the track ends:
//!
//! ```no_run
//! use std::net::SocketAddr;
//! use std::sync::Arc;
//!
//! use moqt::proto::message::SubscribeRequest;
//! use moqt::proto::object::ReceivedItem;
//! use moqt::proto::track::{FullTrackName, TrackNamespace};
//! use moqt::{Config, Error, MoQTSession, Runtime, Transport};
//!
//! async fn watch(
//!     runtime: Arc<dyn Runtime>,
//!     transport: &dyn Transport,
//!     addr: SocketAddr,
//! ) -> Result<(), Error> {
//!     let uri = "moqt://relay.example.com:4433/live";
//!     let session = MoQTSession::connect(runtime, transport, addr, uri, Config::default()).await?;
//!
//!     let track = FullTrackName::new(TrackNamespace::new(["clock"]), "date");
//!     let mut subscription = session.subscribe(SubscribeRequest::new(track)).await?;
//!     while let Some(item) = subscription.next_object().await? {
//!         if let ReceivedItem::Object(object) = item {
//!             println!("group {}: {} bytes", object.header.group, object.payload.len());
//!         }
//!     }
//!
//!     session.close().await;
//!     Ok(())
//! }
//! ```
//!
//! `runtime` is for example `Arc::new(TokioRuntime)`. How to make `transport` is in the
//! documentation of its module. The [README](https://github.com/moq-rs/moq/tree/master/moqt) has a
//! complete program.
//!
//! # A client that publishes
//!
//! A client can also have the tracks. It tells the relay its namespace, and then the relay comes with
//! a SUBSCRIBE as soon as somebody wants a track of it. This one publishes the track that the client
//! above reads:
//!
//! ```no_run
//! use std::net::SocketAddr;
//! use std::sync::Arc;
//!
//! use moqt::proto::code::{PublishDoneStatusCode, RequestErrorCode};
//! use moqt::proto::message::{PublishDone, PublishNamespace, RequestError, SubscribeOk};
//! use moqt::proto::object::{BeginSubgroupOptions, ObjectHeader, SubgroupIdFormat};
//! use moqt::proto::track::{FullTrackName, TrackNamespace};
//! use moqt::{Config, Error, MoQTSession, Request, Runtime, TrackPublisher, Transport};
//!
//! async fn publish(
//!     runtime: Arc<dyn Runtime>,
//!     transport: &dyn Transport,
//!     addr: SocketAddr,
//! ) -> Result<(), Error> {
//!     let uri = "moqt://relay.example.com:4433/live";
//!     let config = Config::default();
//!     let session = MoQTSession::connect(runtime.clone(), transport, addr, uri, config).await?;
//!
//!     let clock = TrackNamespace::new(["clock"]);
//!     let date = FullTrackName::new(clock.clone(), "date");
//!     // Keep it: the namespace is withdrawn when it is dropped.
//!     let _namespace = session.publish_namespace(PublishNamespace::new(clock)).await?;
//!
//!     while let Some(request) = session.next_request().await? {
//!         match request {
//!             Request::Subscribe(request) if request.full_track_name == date => {
//!                 let track = request.accept(SubscribeOk::default())?;
//!                 // The next request does not wait for the end of this track.
//!                 runtime.spawn(Box::pin(async {
//!                     if let Err(error) = send(track).await {
//!                         eprintln!("a track has ended: {error}");
//!                     }
//!                 }));
//!             }
//!             other => other.reject(RequestError::new(RequestErrorCode::DOES_NOT_EXIST, ""))?,
//!         }
//!     }
//!     Ok(())
//! }
//!
//! /// Ten groups with one object each, and then the track ends.
//! async fn send(mut track: TrackPublisher) -> Result<(), Error> {
//!     for group in 0..10 {
//!         let (subgroup, options) = (SubgroupIdFormat::Zero, BeginSubgroupOptions::default());
//!         let mut stream = track.begin_subgroup(group, subgroup, None, options).await?;
//!         let header = ObjectHeader::new(group, 0).with_subgroup(0);
//!         stream.object(header, format!("number {group}").into()).await?;
//!         stream.end_of_subgroup()?;
//!     }
//!     track.publish_done(PublishDone::new(PublishDoneStatusCode::TRACK_ENDED, ""))
//! }
//! ```
//!
//! [`MoQTSession::publish`] offers a single track without waiting for a SUBSCRIBE. The peer can turn
//! its `forward` off and on again, and a relay does so while nobody subscribes. In the meantime,
//! [`begin_subgroup`](TrackPublisher::begin_subgroup) is an error.
//! [`publish_ok`](TrackPublisher::publish_ok) and [`take_updates`](TrackPublisher::take_updates) say
//! what the peer wants.
//!
//! # A server
//!
//! Each connection has a session of its own, and any number of them run at once. How many clients
//! may be connected is up to the transport.
//!
//! ```no_run
//! use std::sync::Arc;
//!
//! use moqt::proto::code::{PublishDoneStatusCode, RequestErrorCode};
//! use moqt::proto::message::{PublishDone, RequestError, SubscribeOk};
//! use moqt::proto::object::{BeginSubgroupOptions, ObjectHeader, SubgroupIdFormat};
//! use moqt::{Config, Error, MoQTSession, Request, Runtime, TrackPublisher, Transport};
//!
//! async fn serve(runtime: Arc<dyn Runtime>, transport: &dyn Transport) {
//!     while let Some(connection) = transport.accept().await {
//!         let session = MoQTSession::accept(runtime.clone(), connection, Config::default());
//!         // The next client does not wait for this one, not even for its handshake.
//!         runtime.spawn(Box::pin(async {
//!             if let Err(error) = serve_session(session.await).await {
//!                 eprintln!("a session has ended: {error}");
//!             }
//!         }));
//!     }
//! }
//!
//! async fn serve_session(session: Result<MoQTSession, Error>) -> Result<(), Error> {
//!     let session = session?;
//!     while let Some(request) = session.next_request().await? {
//!         match request {
//!             // A real server gives each track a task of its own.
//!             Request::Subscribe(request) => {
//!                 publish(request.accept(SubscribeOk::default())?).await?;
//!             }
//!             other => other.reject(RequestError::new(RequestErrorCode::NOT_SUPPORTED, ""))?,
//!         }
//!     }
//!     Ok(())
//! }
//!
//! /// One group with one object, and then the track ends.
//! async fn publish(mut track: TrackPublisher) -> Result<(), Error> {
//!     let (subgroup, options) = (SubgroupIdFormat::Zero, BeginSubgroupOptions::default());
//!     let mut stream = track.begin_subgroup(0, subgroup, None, options).await?;
//!     let header = ObjectHeader::new(0, 0).with_subgroup(0);
//!     stream.object(header, "hello".into()).await?;
//!     stream.end_of_subgroup()?;
//!     track.publish_done(PublishDone::new(PublishDoneStatusCode::TRACK_ENDED, ""))
//! }
//! ```
//!
//! [`TrackPublisher`] has more about how to send objects.
//!
//! # Features
//!
//! All features only add something, so any of them work together. Every runtime works with every
//! transport.
//!
//! | Feature | Default | What it adds |
//! | --- | --- | --- |
//! | `runtime-tokio` | yes | [`TokioRuntime`] |
//! | `runtime-smol` | | [`SmolRuntime`] |
//! | `transport-quinn` | yes | QUIC on `quinn`, in [`transport::quic::quinn`] |
//! | `web-transport-quinn` | yes | WebTransport on `quinn`, in [`transport::web_transport::quinn`]. Includes `transport-quinn` |
//! | `transport-quiche` | | QUIC on Cloudflare's `quiche`, in [`transport::quic::quiche`] |
//! | `web-transport-quiche` | | WebTransport on `quiche`, in [`transport::web_transport::quiche`]. Includes `transport-quiche` |
//!
//! The two on `quiche` build BoringSSL, which needs a C++ compiler and `cmake`.
//!
//! For another runtime, implement [`Runtime`], which is the trait of `quinn`. For another
//! transport, see [`transport`].
//!
//! # Tasks and cancellation
//!
//! A session and its handles can go to other tasks, so that each track, and even each stream, can
//! have its own.
//!
//! Any future can be dropped, for example in a `select!`. Nothing that has come from the peer is
//! lost then. A write that was dropped before it was ready has written nothing, and one that has
//! returned `Ok` is accepted. [`MoQTSession`] has the rules for the rest.
//!
//! Handles end what they stand for when they are dropped:
//!
//! | Handle | Dropped |
//! | --- | --- |
//! | [`MoQTSession`] | The session goes on as long as another handle is there, and then closes |
//! | [`MoQTSession<Relay>`](mode::Relay) | The session closes |
//! | [`Request`], [`IncomingRequest`] | The request is refused |
//! | [`SubscriptionHandle`], [`FetchHandle`] | The request is cancelled |
//! | [`TrackPublisher`] | The track ends with an error. `publish_done` ends it in good order |
//! | [`StreamPublisher`] | The stream is reset. `end_of_subgroup` ends it in good order |
//! | [`FetchPublisher`] | The FETCH ends with an error, unless its answer and its stream have begun |
//! | [`FetchStreamPublisher`] | The stream is reset. `end_of_fetch` ends it in good order |
//! | [`PublishNamespaceHandle`] | The namespace is withdrawn |
//! | [`SubscribeNamespaceHandle`], [`SubscribeTracksHandle`] | The request is cancelled. Tracks that have come go on |
//! | [`PublishedNamespace`], [`NamespacePublishHandle`], [`TracksPublishHandle`] | The request ends with an error. `finish` ends it in good order |
//!
//! # Deadlines
//!
//! No method takes a time limit, because every runtime has a way to set one. What a limit means
//! follows from the rule above: the future is dropped. So a [`connect`](MoQTSession::connect) that
//! takes too long ends its connection, and a request is cancelled.
//!
//! ```no_run
//! # use std::{net::SocketAddr, sync::Arc, time::Duration};
//! # use moqt::{Config, Error, MoQTSession, Runtime, Transport};
//! use tokio::time::timeout;
//!
//! /// `None`: the relay does not answer, so try another one.
//! async fn try_relay(
//!     runtime: Arc<dyn Runtime>,
//!     transport: &dyn Transport,
//!     addr: SocketAddr,
//!     uri: &str,
//! ) -> Option<Result<MoQTSession, Error>> {
//!     let session = MoQTSession::connect(runtime, transport, addr, uri, Config::default());
//!     timeout(Duration::from_secs(3), session).await.ok()
//! }
//!
//! /// Lets the open requests end if they do so soon, and closes in any case.
//! async fn leave(session: MoQTSession) {
//!     if timeout(Duration::from_secs(5), session.drain()).await.is_err() {
//!         session.close().await;
//!     }
//! }
//! ```
//!
//! | Without a limit of your own | How long it can take |
//! | --- | --- |
//! | [`connect`](MoQTSession::connect), [`accept`](MoQTSession::accept) | 30 seconds for QUIC by default, then 10 for WebTransport if it is used, and then 5 for the SETUPs, which is [`setup_timeout`](proto::settings::MoQSettings::setup_timeout) |
//! | an answer, like the one of [`subscribe`](MoQTSession::subscribe) | as long as the peer wants. For a track that nobody publishes yet, `rendezvous_timeout` in the request says how long a relay may wait |
//! | [`drain`](MoQTSession::drain) | until the last request has ended, which can be never |
//! | [`goaway`](MoQTSession::goaway) | the same, or [`Goaway::timeout`](proto::message::Goaway::timeout) if it is set |
//! | [`close`](MoQTSession::close) | a second. Call it before the program exits, or the peer waits until its own timeout |
//!
//! # Flow control and memory
//!
//! Writing waits until there is room, and whoever does not read slows down only the publisher of
//! that track. All that waits in a session has a limit: see [`Config`] and
//! [`MoQSettings`](proto::settings::MoQSettings).
//!
//! # A relay
//!
//! A session in the mode [`Relay`](mode::Relay) has no handles. It passes on everything as it comes,
//! for a relay that has its own way to keep requests apart, like the one of the crate
//! [`moqr`](https://docs.rs/moqr).
//!
//! # Logging
//!
//! This crate uses [`log`](https://docs.rs/log). There it says why a connection has got no session,
//! and why single streams have failed.

#![cfg_attr(docsrs, feature(doc_cfg))]
#![warn(rust_2018_idioms)]
#![warn(missing_docs)]
#![warn(rustdoc::broken_intra_doc_links, rustdoc::private_intra_doc_links)]
// The links to what a feature adds are broken without it. docs.rs has all of them.
#![cfg_attr(
    not(all(
        feature = "runtime-tokio",
        feature = "runtime-smol",
        feature = "web-transport-quinn",
        feature = "web-transport-quiche"
    )),
    allow(rustdoc::broken_intra_doc_links)
)]

mod driver;
mod error;
pub mod mode;
mod session;
#[cfg(any(test, doctest))]
mod test;
pub mod transport;
mod uri;

pub use moqp as proto;

pub use error::{Error, TransportError};
pub use session::{
    Config, FetchHandle, FetchPublisher, FetchStreamPublisher, IncomingRequest, MoQTSession,
    NamespaceEvent, NamespacePublishHandle, PayloadPermit, PublishNamespaceHandle,
    PublishedNamespace, Request, RequestNotice, RequestNotices, RequestUpdates, SessionOutput,
    StreamPublisher, SubscribeNamespaceHandle, SubscribeTracksHandle, SubscriptionHandle,
    TrackPublisher, TracksPublishHandle,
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
#[cfg(all(doctest, feature = "runtime-tokio", feature = "transport-quinn"))]
#[doc = include_str!("../README.md")]
struct ReadmeDoctests;
