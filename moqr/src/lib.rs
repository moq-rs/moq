//! The relay for Media over QUIC Transport: forwarder, cache and routing.
//!
//! Without I/O, like `moqp`, on which it builds.

#![warn(rust_2018_idioms)]
#![deny(clippy::disallowed_methods)] // No clock is read here: see clippy.toml.
#![cfg_attr(test, allow(clippy::disallowed_methods))]

mod location_ranges;
mod moq_cache;
mod moq_relay;
mod moq_subscription_forwarder;
#[cfg(test)]
mod test;
mod timers;

pub use moq_cache::{CacheSettings, CachedObject, MoQCache};
pub use moq_relay::{MoQRelay, RelayAction, RelaySettings, SessionId, SessionMessage};
pub use moq_subscription_forwarder::{
    ForwarderAt, ForwarderEvent, ForwarderSettings, MoQSubscriptionForwarder, SubscriberId,
};
