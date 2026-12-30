//! A relay for MoQ Transport (MOQT), drafts 18 and 22, as a Sans-IO library.
//!
//! A relay stands between publishers and subscribers. It takes each track once from its publisher
//! and gives it to many subscribers, each with its own filter, priority and pace. This crate has
//!
//! - [`MoQRelay`], the whole relay: it finds the publisher of a track, joins subscriptions, passes
//!   on objects, and answers requests for the past;
//! - [`MoQSubscriptionForwarder`], which gives one track to many subscribers. It also works without
//!   a relay, for a publisher that serves its subscribers itself;
//! - [`MoQCache`], which keeps the objects of the relay.
//!
//! Nothing here has sockets or tasks, or reads a clock. The sessions come from [`moqp`], or from
//! [`moqt`](https://docs.rs/moqt) as `MoQRelaySession`.
//!
//! # How to drive the relay
//!
//! The program has the sessions, and gives each of them a [`SessionId`]. The relay takes what the
//! sessions have to say, and tells them what to do next:
//!
//! | When | Call |
//! | --- | --- |
//! | a session begins | [`add_session`](MoQRelay::add_session) |
//! | a session has an event | [`handle_event`](sansio::Protocol::handle_event) |
//! | a session has data of a track | [`handle_read`](sansio::Protocol::handle_read) |
//! | a session has room for more streams | [`session_ready`](MoQRelay::session_ready) |
//! | the time of [`poll_timeout`](sansio::Protocol::poll_timeout) has come | [`handle_timeout`](sansio::Protocol::handle_timeout) |
//! | after any of these | [`flush`](MoQRelay::flush), which passes on commands and data |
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
//! use moqp::{
//!     Command, ControlMessage, Event, FullTrackName, PublishNamespace, RequestId,
//!     SubscribeRequest, Timed, TrackNamespace,
//! };
//! use moqr::{MoQRelay, RelayAction, RelaySettings, SessionId, SessionMessage};
//! use sansio::Protocol;
//!
//! fn main() -> Result<(), moqp::Error> {
//!     let now = Instant::now();
//!     let mut relay = MoQRelay::new(now, RelaySettings::default());
//!     let (publisher, subscriber) = (SessionId::new(1), SessionId::new(2));
//!     relay.add_session(publisher);
//!     relay.add_session(subscriber);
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
//!     relay.flush(now, |session, action| {
//!         if let RelayAction::Command(Command::Control { message, .. }) = action.message {
//!             commands.push((session, message));
//!         }
//!         Ok(())
//!     });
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
//! The examples of the repository have [a loop for real
//! sessions](https://github.com/moq-rs/moq/tree/master/examples/examples/util/relay.rs), with one
//! task for each of them.
//!
//! # What to rely on
//!
//! - **Many subscribers cost the publisher nothing.** For each track there is one subscription to
//!   one publisher, whichever drafts the peers speak.
//! - **A slow subscriber holds up nobody.** When too much waits for it, it loses its oldest
//!   streams.
//! - **All memory has a limit**, in [`RelaySettings`], [`CacheSettings`] and [`ForwarderSettings`].
//! - **A publisher can be replaced.** If it goes away, another one of the same track takes over.
//! - **Who may do what is up to the program.** It can look at each request before the relay gets
//!   it, and answer it itself. The relay only knows
//!   [`allowed_namespace_prefix`](RelaySettings::allowed_namespace_prefix).

#![cfg_attr(docsrs, feature(doc_cfg))]
#![warn(rust_2018_idioms)]
#![warn(missing_docs)]
#![warn(rustdoc::broken_intra_doc_links, rustdoc::private_intra_doc_links)]
#![deny(clippy::disallowed_methods)] // No clock is read here: see clippy.toml.
#![cfg_attr(test, allow(clippy::disallowed_methods))]

mod cache;
mod location_ranges;
mod relay;
mod subscription_forwarder;
#[cfg(test)]
mod test;
mod timers;

pub use cache::{CacheSettings, CachedObject, MoQCache};
pub use relay::{MoQRelay, RelayAction, RelaySettings, SessionId, SessionMessage};
pub use subscription_forwarder::{
    ForwarderAt, ForwarderEvent, ForwarderSettings, MoQSubscriptionForwarder, SubscriberId,
};

/// The examples in the README have to work, too.
#[cfg(doctest)]
#[doc = include_str!("../README.md")]
struct ReadmeDoctests;
