//! A relay for MoQ Transport (MOQT), drafts 18 and 22, as a Sans-IO library.
//!
//! A relay stands between publishers and subscribers. It takes each track once from its publisher
//! and gives it to many subscribers, each with its own filter, priority and pace. This crate has
//!
//! - [`MoQRelay`], the whole relay: it finds the publisher of a track, joins subscriptions, passes
//!   on objects, and answers requests for the past;
//! - [`MoQForwarder`], which gives one track to many subscribers. It also works without a relay,
//!   for a publisher that serves its subscribers itself;
//! - [`MoQCache`], which keeps the objects of the relay.
//!
//! Nothing here has sockets or tasks, or reads a clock. The sessions come from [`moqp`], or from
//! [`moqt`](https://docs.rs/moqt) as `MoQTSession<Relay>`.
//!
//! # How to drive the relay
//!
//! The program has the sessions, and the relay gives each of them a [`SessionId`]. It takes what the
//! sessions have to say, and tells them what to do next:
//!
//! | When | Call |
//! | --- | --- |
//! | a session begins | [`add_session`](MoQRelay::add_session), which returns its ID |
//! | a session has an event | [`handle_event`](sansio::Protocol::handle_event) |
//! | a session has data of a track | [`handle_read`](sansio::Protocol::handle_read) |
//! | a session has room for more streams | [`session_ready`](MoQRelay::session_ready) |
//! | the time of [`poll_timeout`](sansio::Protocol::poll_timeout) has come | [`handle_timeout`](sansio::Protocol::handle_timeout) |
//! | after any of these | [`flush`](MoQRelay::flush), which passes on commands and data, until it returns `false` |
//! | a session has ended | [`remove_session`](MoQRelay::remove_session) |
//!
//! Most of these are the methods of [`sansio::Protocol`], with the ID of the session in front of
//! each message.
//!
//! # Example
//!
//! A publisher has the namespace `live`, and somebody else subscribes to a track in it. So the
//! relay accepts the namespace, and asks the publisher for the track:
//!
//! ```
//! use std::time::Instant;
//!
//! use moqp::message::{ControlMessage, PublishNamespace, SubscribeRequest};
//! use moqp::track::{FullTrackName, TrackNamespace};
//! use moqp::{Command, Event, RequestId, Timed};
//! use moqr::{MoQRelay, RelayAction, RelaySettings, SessionMessage};
//! use sansio::Protocol;
//!
//! fn main() -> Result<(), moqp::Error> {
//!     let now = Instant::now();
//!     let mut relay = MoQRelay::new(now, RelaySettings::default());
//!     let publisher = relay.add_session();
//!     let subscriber = relay.add_session();
//!
//!     // What the two sessions have received.
//!     let live = TrackNamespace::new(["live"]);
//!     let track = FullTrackName::new(live.clone(), "video");
//!     let requests = [
//!         (publisher, ControlMessage::PublishNamespace(PublishNamespace::new(live))),
//!         (subscriber, ControlMessage::Subscribe(SubscribeRequest::new(track))),
//!     ];
//!     for (session, message) in requests {
//!         let event = Event::Control { request_id: RequestId::Peer(0), message };
//!         relay.handle_event(Timed::new(now, SessionMessage::new(session, event)))?;
//!     }
//!
//!     // What they have to do now. A real program calls `handle_event` or `handle_write` of the
//!     // session here, and returns its error.
//!     let mut commands = Vec::new();
//!     while relay.flush(now, 100, |session, action| {
//!         if let RelayAction::Command(Command::Control { message, .. }) = action.message {
//!             commands.push((session, message));
//!         }
//!         Ok(())
//!     }) {
//!         // There may be more. A program with threads lets others have the relay here.
//!     }
//!     assert!(matches!(
//!         &commands[..],
//!         [
//!             (first, ControlMessage::PublishNamespaceOk(_)),
//!             (second, ControlMessage::Subscribe(_)),
//!         ] if *first == publisher && *second == publisher
//!     ));
//!     Ok(())
//! }
//! ```
//!
//! MoQ X Apps provides [a loop for real
//! sessions](https://github.com/moq-rs/moq/tree/master/moqx/src/relay.rs), with one
//! task for each of them.
//!
//! # Who may do what
//!
//! The relay itself has two rules: [`allowed_namespace_prefix`](RelaySettings::allowed_namespace_prefix)
//! for what may be published here, and [`publisher_policy`](RelaySettings::publisher_policy) for who
//! has a track that two sessions publish.
//!
//! Everything else is up to the program, which sees each request before the relay does. If a request
//! is not allowed, the program answers it itself and does not pass it on. Its peer may still cancel
//! it. The relay ignores that, as it does not know the request.
//!
//! ```
//! use moqp::code::RequestErrorCode;
//! use moqp::message::{ControlMessage, RequestError};
//! use moqp::parameter::AuthToken;
//! use moqp::{Command, Event};
//!
//! /// To publish needs a token. Returns the answer if the relay must not get this event. It goes
//! /// to `handle_event` of the session.
//! fn refuse(event: &Event, is_valid: impl Fn(&AuthToken) -> bool) -> Option<Command> {
//!     let Event::Control { request_id, message } = event else {
//!         return None;
//!     };
//!     let tokens = match message {
//!         ControlMessage::Publish(request) => &request.params.auth_tokens,
//!         ControlMessage::PublishNamespace(request) => &request.auth_tokens,
//!         _ => return None,
//!     };
//!     if tokens.iter().any(is_valid) {
//!         return None;
//!     }
//!     let error = RequestError::new(RequestErrorCode::UNAUTHORIZED, "no valid token");
//!     Some(Command::Control { request_id: *request_id, message: error.into() })
//! }
//! ```
//!
//! [`ControlMessage::is_request`](moqp::message::ControlMessage::is_request) tells requests from
//! everything else.
//!
//! # What to rely on
//!
//! - **Many subscribers cost the publisher nothing.** For each track there is one subscription to
//!   one publisher, whichever drafts the peers speak.
//! - **A slow subscriber holds up nobody.** When too much waits for it, it loses its oldest
//!   streams.
//! - **All memory has a limit**, in [`RelaySettings`], [`CacheSettings`] and [`ForwarderSettings`].
//! - **A publisher can be replaced.** If it goes away, another one of the same track takes over.
//! - **No track is taken away**, with [`PublisherPolicy::FirstWins`]. By default, a new publisher
//!   replaces the old one.

#![cfg_attr(docsrs, feature(doc_cfg))]
#![warn(rust_2018_idioms)]
#![warn(missing_docs)]
#![warn(rustdoc::broken_intra_doc_links, rustdoc::private_intra_doc_links)]
#![deny(clippy::disallowed_methods)] // No clock is read here: see clippy.toml.
#![cfg_attr(test, allow(clippy::disallowed_methods))]

mod cache;
mod forwarder;
mod item_queue;
mod location_ranges;
mod relay;
#[cfg(test)]
mod test;
mod timers;

pub use cache::{CacheSettings, CachedObject, MoQCache};
pub use forwarder::{
    ForwarderAt, ForwarderBacklog, ForwarderEvent, ForwarderSettings, MoQForwarder, SubscriberId,
};
pub use relay::{
    MoQRelay, PublisherPolicy, RelayAction, RelayBacklog, RelaySettings, SessionId, SessionMessage,
};

/// The examples in the README have to work, too.
#[cfg(doctest)]
#[doc = include_str!("../README.md")]
struct ReadmeDoctests;
