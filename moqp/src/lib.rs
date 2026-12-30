//! The Sans-IO implementation of the MoQ Transport protocol, drafts 18 and 22.
//!
//! It has the types, the codec, the session and the traits. It implements
//! `sansio::Protocol`, reads no clock and knows no QUIC library. Applications that want
//! a connection use `moqt`, the async layer, which has this crate as `moqt::proto`.
//!
//! Section numbers in the documentation are those of draft 22, unless they say
//! otherwise. Both drafts are in `docs/rfc`.

#![warn(rust_2018_idioms)]
#![deny(clippy::disallowed_methods)] // No clock is read here: see clippy.toml.
#![cfg_attr(test, allow(clippy::disallowed_methods))]

mod codec;
mod compat18;
mod consumers;
mod delivery_timer;
mod egress_ack_tracker;
mod error;
mod event_queue;
mod filters;
mod framer;
mod known_namespaces;
mod location;
mod object_receiver;
mod peer_request_ids;
mod protocol;
mod publish_error;
mod publisher;
mod range_filters;
mod reply_context;
mod session;
mod session_at;
mod stats;
mod subscriber;
#[cfg(test)]
mod test;
mod timers;
mod track_properties;
mod types;
mod uni_stream_queue;
mod varint;
mod versions;

pub use consumers::{BeginSubgroupOptions, TrackConsumer, TrackItem};
pub use delivery_timer::DeliveryTimeouts;
pub use error::Error;
pub use filters::{ObjectFilter, TrackConsumerFilter};
pub use known_namespaces::KnownNamespaces;
pub use location::{SubscribeRange, to_fetch_range, to_subscribe_range};
pub use object_receiver::{ObjectOrigin, ObjectReceiver, ReceivedItem, ReceivedObject};
pub use protocol::{
    Command, Direction, Event, FlowControlState, RankInRequest, SendPriority, StreamId, Timed,
    TrackData, TransportAction, TransportInput,
};
pub use publish_error::MoQPublishError;
pub use publisher::{
    FetchResult, Publisher, SubscribeNamespaceResult, SubscribeResult, SubscribeTracksResult,
    TrackStatusResult,
};
pub use range_filters::{RangeFilter, RangeFilterType, RangeFilters};
pub use reply_context::{ReplyContext, RequestMessage};
pub use session::{
    BufferingThresholds, EventSettings, MoQSession, MoQSettings, Role, TransportType,
};
pub use session_at::SessionAt;
pub use stats::MoQStatsEvent;
pub use subscriber::{PublishNamespaceResult, PublishResult, Subscriber, dispatch};
pub use track_properties::{
    Extensions, Properties, PropertyValue, TrackProperties, encode_properties, property,
};
pub use types::*;
pub use versions::Version;

/// The examples in the README have to work, too.
#[cfg(doctest)]
#[doc = include_str!("../README.md")]
struct ReadmeDoctests;
