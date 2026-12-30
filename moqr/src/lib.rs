//! The relay for Media over QUIC Transport: forwarder, cache and routing.
//!
//! Without I/O, like `moqp`, on which it builds.

#![warn(rust_2018_idioms)]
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
