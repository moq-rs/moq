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
#![allow(dead_code)] // Until the session uses the whole codec: FETCH and fills.

mod compat18;
mod egress_ack_tracker;
mod error;
mod event_queue;
mod moq_codec;
mod moq_consumers;
mod moq_delivery_timer;
mod moq_framer;
mod moq_location;
mod moq_publish_error;
mod moq_session;
mod moq_track_properties;
mod moq_types;
mod moq_varint;
mod moq_versions;
mod peer_request_ids;
mod protocol;
mod publisher;
mod reply_context;
mod stats;
mod subscriber;
#[cfg(test)]
mod test;
mod timers;
mod uni_stream_queue;

pub use error::Error;
pub use moq_consumers::{BeginSubgroupOptions, TrackConsumer, TrackItem};
pub use moq_location::{SubscribeRange, to_subscribe_range};
pub use moq_publish_error::MoQPublishError;
pub use moq_session::{
    BufferingThresholds, EventSettings, MoQSession, MoQSettings, Role, TransportType,
};
pub use moq_track_properties::{
    Extensions, Properties, PropertyValue, TrackProperties, encode_properties, property,
};
pub use moq_types::*;
pub use moq_versions::Version;
pub use protocol::{
    Command, Direction, Event, FlowControlState, RankInRequest, SendPriority, StreamId, Timed,
    TrackData, TransportAction, TransportInput,
};
pub use publisher::{
    FetchResult, Publisher, SubscribeNamespaceResult, SubscribeResult, SubscribeTracksResult,
    TrackStatusResult,
};
pub use reply_context::{ReplyContext, RequestMessage};
pub use stats::MoQStatsEvent;
pub use subscriber::{PublishNamespaceResult, PublishResult, Subscriber, dispatch};
