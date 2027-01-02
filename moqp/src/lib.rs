//! The MoQ Transport protocol without any I/O, for drafts 18 and 22.
//!
//! [Media over QUIC Transport][moqt-draft] (MoQT) is a protocol of the IETF to publish and to
//! subscribe to live media, or anything else that comes as a sequence of objects, over QUIC and
//! WebTransport. This crate implements it in the *Sans-IO* style: it has the types, the codec and
//! the state machine of a session, but it opens no socket, reads no clock, spawns no task, and
//! knows no QUIC library. Bytes go in, bytes and events come out.
//!
//! # Which crate to use
//!
//! | Crate | For |
//! | --- | --- |
//! | [`moqt`](https://docs.rs/moqt) | applications that want a connection: an async API over QUIC or WebTransport |
//! | [`moqr`](https://docs.rs/moqr) | relays, and publishers that serve many subscribers themselves: routing, forwarder and cache, as a Sans-IO library |
//! | `moqp`, this one | whoever builds such a layer: another runtime, another transport, a simulation, a test |
//!
//! Whoever uses `moqt` finds this crate there as `moqt::proto`, because the messages are the same.
//!
//! # What is where
//!
//! The root of the crate has the session, and what goes into it and comes out of it. Everything else has
//! a module:
//!
//! | Module | What it has |
//! | --- | --- |
//! | [`message`] | requests, their answers, and the other messages of the protocol |
//! | [`parameter`] | the parameters of the requests, such as the priority |
//! | [`code`] | the error codes |
//! | [`track`] | the names of tracks, and positions in them |
//! | [`object`] | objects, the pieces in which they travel, and who takes them |
//! | [`property`] | the properties of tracks and objects |
//! | [`filter`] | which objects of a track to send, or to pass on |
//! | [`request`] | traits to make requests and to answer them |
//! | [`settings`] | the limits and timeouts of a session |
//! | [`stats`] | what a session reports for statistics |
//! | [`transport`] | what a session and its transport say to each other |
//!
//! # Terms
//!
//! A *track* is a sequence of *objects*, and has a [`FullTrackName`]. Its objects form *groups*, and a
//! subscriber can join at the beginning of each. Within a group, objects belong to *subgroups*. Each
//! subgroup travels on a stream of its own, so that a lost packet holds up only one of them. The
//! [`AbsoluteLocation`] of an object is its group and its number there.
//!
//! A *publisher* sends tracks and a *subscriber* receives them. Each side of a session can be both,
//! whether it is the client or the server. What one of them wants from the other is a *request*:
//! SUBSCRIBE, PUBLISH, FETCH and others. On this side, it has a [`RequestId`] for as long as it is
//! open.
//!
//! # The session
//!
//! [`MoQSession`] is one session with one peer. It implements [`sansio::Protocol`], with one pair of
//! methods for each neighbor:
//!
//! | | In | Out |
//! | --- | --- | --- |
//! | The transport | `handle_read`: [`TransportInput`] | `poll_write`: [`TransportAction`] |
//! | The application, objects | `handle_write`: [`TrackData`] | `poll_read`: [`TrackData`] |
//! | The application, requests and answers | `handle_event`: [`Command`] | `poll_event`: [`Event`] |
//! | The time | `handle_timeout` | `poll_timeout` |
//!
//! Requests and objects go separate ways, so that many objects never hold up a request. Everything is
//! [`Timed`]: whoever calls says what time it is. So a test can let hours pass at once, and what has
//! happened once can be repeated exactly.
//!
//! These types and traits make a session easier to use:
//!
//! - [`MoQSession::at`] gives requests and data as methods, by the traits [`Publisher`],
//!   [`Subscriber`] and [`TrackConsumer`].
//! - [`dispatch`] hands the requests of the peer to a [`Publisher`] and a [`Subscriber`] of the
//!   application.
//! - [`ReplyContext`] admits only an answer that fits its request.
//! - [`ObjectReceiver`] makes whole objects of the pieces that arrive.
//! - [`TrackConsumerFilter`], [`ObjectFilter`] and [`RangeFilters`] choose among them.
//!
//! # Messages and settings
//!
//! Requests, answers, their parameters and the settings of a session may get more fields in later
//! versions, so they cannot be written as struct literals outside of this crate. Begin with `new` or
//! `default`, and set the rest with the methods `with_…`:
//!
//! ```
//! use moqp::message::SubscribeRequest;
//! use moqp::parameter::{GroupOrder, SubscribeParameters};
//! use moqp::track::{FullTrackName, TrackNamespace};
//!
//! let track = FullTrackName::new(TrackNamespace::new(["camera"]), "video");
//! let params = SubscribeParameters::default()
//!     .with_priority(10)
//!     .with_group_order(GroupOrder::NewestFirst);
//! let request = SubscribeRequest::new(track).with_params(params);
//! ```
//!
//! A field that is an `Option` gets its value without the `Some`. All fields are public, to read them,
//! and to change a value that is there already.
//!
//! # Two sessions in memory
//!
//! Here a client subscribes to a track, and the server sends one object. Two sessions are
//! connected directly. A real transport does the same as `transfer`, with a network in between.
//!
//! ```
//! use std::iter::from_fn;
//! use std::time::Instant;
//!
//! use moqp::message::{ControlMessage, Setup, SubscribeOk, SubscribeRequest};
//! use moqp::object::{
//!     BeginSubgroupOptions, DataStreamId, ObjectHeader, ObjectReceiver, ReceivedItem,
//!     SubgroupIdFormat, TrackConsumer,
//! };
//! use moqp::request::{Publisher, ReplyContext};
//! use moqp::settings::MoQSettings;
//! use moqp::track::{FullTrackName, TrackNamespace};
//! use moqp::transport::{StreamId, TransportAction, TransportInput, TransportType};
//! use moqp::{Error, Event, MoQSession, RequestId, Role, Timed, Version};
//! use sansio::Protocol;
//!
//! /// Carries out what one session wants from its transport. A stream has the same number on
//! /// both sides, but its opener calls it `Local`, and the other side `Peer`.
//! fn transfer(from: &mut MoQSession, to: &mut MoQSession, now: Instant) -> Result<(), Error> {
//!     let on_other_side = |stream_id| match stream_id {
//!         StreamId::Local(id) => StreamId::Peer(id),
//!         StreamId::Peer(id) => StreamId::Local(id),
//!         _ => unreachable!("there are only two sides"),
//!     };
//!     while let Some(action) = from.poll_write() {
//!         let input = match action.message {
//!             TransportAction::CreateUniStream { stream_id, .. } => {
//!                 TransportInput::NewUniStream { stream_id: on_other_side(stream_id) }
//!             }
//!             TransportAction::CreateBidiStream { stream_id, .. } => {
//!                 TransportInput::NewBidiStream { stream_id: on_other_side(stream_id) }
//!             }
//!             TransportAction::WriteStreamData { stream_id, data, fin } => {
//!                 TransportInput::StreamData { stream_id: on_other_side(stream_id), data, fin }
//!             }
//!             // Resets, datagrams, priorities and the end of the session.
//!             _ => continue,
//!         };
//!         to.handle_read(Timed::new(now, input))?;
//!     }
//!     Ok(())
//! }
//!
//! fn main() -> Result<(), Box<dyn std::error::Error>> {
//!     let now = Instant::now();
//!     // Both sides have agreed on it, for example by ALPN.
//!     let version = Version::from_alpn("moqt-22").ok_or("an unknown version")?;
//!     let session = |role| {
//!         let (setup, settings) = (Setup::default(), MoQSettings::default());
//!         MoQSession::new(now, version, role, TransportType::WebTransport, setup, settings)
//!     };
//!     let (mut client, mut server) = (session(Role::Client)?, session(Role::Server)?);
//!     for session in [&mut client, &mut server] {
//!         // How many streams the peer allows. Without it, nothing can be sent.
//!         let uni = TransportInput::UniStreamCredit { additional: 100 };
//!         let bidi = TransportInput::BidiStreamCredit { additional: 100 };
//!         session.handle_read(Timed::new(now, uni))?;
//!         session.handle_read(Timed::new(now, bidi))?;
//!     }
//!
//!     // The client asks for a track.
//!     let track = FullTrackName::new(TrackNamespace::new(["clock"]), "date");
//!     let request_id = RequestId::Local(0);
//!     let request = client.at(now).subscribe(request_id, SubscribeRequest::new(track));
//!     request.map_err(|error| error.reason_phrase)?;
//!     transfer(&mut client, &mut server, now)?;
//!
//!     // The server accepts, and sends an object on the stream of a subgroup.
//!     while let Some(event) = server.poll_event() {
//!         let Event::Control { request_id, message: ControlMessage::Subscribe(request) } =
//!             event.message
//!         else {
//!             continue;
//!         };
//!         let accept = ReplyContext::new(request_id, &request).ok(SubscribeOk::default());
//!         server.handle_event(Timed::new(now, accept))?;
//!
//!         let stream = DataStreamId::new(0);
//!         let (subgroup, options) = (SubgroupIdFormat::Zero, BeginSubgroupOptions::default());
//!         let header = ObjectHeader::new(1, 0).with_subgroup(0);
//!         let mut data = server.at(now);
//!         data.begin_subgroup(request_id, stream, 1, subgroup, None, options)?;
//!         data.object(request_id, stream, header, "today".into(), now)?;
//!         data.end_of_subgroup(request_id, stream)?;
//!     }
//!     transfer(&mut server, &mut client, now)?;
//!
//!     // The client puts the object together.
//!     let mut receiver = ObjectReceiver::default();
//!     while let Some(data) = client.poll_read() {
//!         receiver.consume(data.message.request_id, data.message.item)?;
//!     }
//!     let mut objects = from_fn(|| receiver.poll_read()).filter_map(|item| match item {
//!         ReceivedItem::Object(object) => Some(object.payload),
//!         _ => None,
//!     });
//!     assert_eq!(objects.next().ok_or("no object has come")?, "today");
//!     Ok(())
//! }
//! ```
//!
//! # What to rely on
//!
//! - **Nothing that a peer sends can cause a panic or an error.** The session refuses a request, or
//!   closes with the code that the draft names, and the application sees an [`Event`].
//! - **Every buffer has a limit.** [`MoQSettings`](crate::settings::MoQSettings) has them, and says [how much
//!   memory](settings::MoQSettings#memory) a session can need. When one is full, the peer has to wait, or a
//!   request ends. What comes out of a session has its own memory, and never keeps a large buffer of
//!   the transport.
//! - **Every request and every stream ends exactly once,** also when the connection is lost.
//! - **Both drafts look the same.** The [`Version`] is a parameter of the session, and no type depends
//!   on it. What one draft cannot express is an [`Error::NotSupported`].
//!
//! # Conventions
//!
//! Section numbers in this documentation are those of [draft 22][moqt-draft], unless it says
//! otherwise. Names of types come from [moxygen](https://github.com/facebookexperimental/moxygen)
//! first, and then from the draft.
//!
//! Public types can get new fields and variants at any time, so they are `#[non_exhaustive]`: create
//! them with `new` or `default`, and give every `match` a last arm for the rest.
//!
//! The crate writes a few messages for debugging with [`log`](https://docs.rs/log).
//!
//! [`AbsoluteLocation`]: track::AbsoluteLocation
//! [`FullTrackName`]: track::FullTrackName
//! [`MoQSettings`]: settings::MoQSettings
//! [`ObjectFilter`]: filter::ObjectFilter
//! [`ObjectReceiver`]: object::ObjectReceiver
//! [`Publisher`]: request::Publisher
//! [`RangeFilters`]: filter::RangeFilters
//! [`ReplyContext`]: request::ReplyContext
//! [`Subscriber`]: request::Subscriber
//! [`TrackConsumer`]: object::TrackConsumer
//! [`TrackConsumerFilter`]: filter::TrackConsumerFilter
//! [`TransportAction`]: transport::TransportAction
//! [`TransportInput`]: transport::TransportInput
//! [`dispatch`]: request::dispatch
//! [moqt-draft]: https://datatracker.ietf.org/doc/html/draft-ietf-moq-transport-22

#![cfg_attr(docsrs, feature(doc_cfg))]
#![warn(missing_docs)]
#![warn(rustdoc::broken_intra_doc_links, rustdoc::private_intra_doc_links)]
#![warn(rust_2018_idioms)]
#![deny(clippy::disallowed_methods)] // No clock is read here: see clippy.toml.
#![cfg_attr(test, allow(clippy::disallowed_methods))]

pub mod code;
mod codec;
mod compat18;
mod egress_ack_tracker;
mod error;
mod event_queue;
mod event_size;
pub mod filter;
mod framer;
pub mod message;
pub mod object;
pub mod parameter;
mod peer_request_ids;
pub mod property;
mod protocol;
mod publish_error;
pub mod request;
mod session;
mod session_at;
mod setters;
pub mod settings;
pub mod stats;
#[cfg(test)]
mod test;
mod timers;
pub mod track;
pub mod transport;
mod uni_stream_queue;
mod varint;
mod versions;

pub use error::Error;
pub use protocol::{Command, Event, Ready, RequestId, Timed, TrackData};
pub use publish_error::MoQPublishError;
pub use session::{MoQSession, Role};
pub use session_at::SessionAt;
pub use versions::Version;

/// The examples in the README have to work, too.
#[cfg(doctest)]
#[doc = include_str!("../README.md")]
struct ReadmeDoctests;
