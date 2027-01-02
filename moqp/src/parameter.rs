//! What a request says about how it should be served.
//!
//! Each request with parameters has a type for them here, such as [`SubscribeParameters`] for a
//! [`SubscribeRequest`](crate::message::SubscribeRequest). `None` means that a parameter is absent, so
//! the default of the draft applies. In a [`RequestUpdateParameters`], it means that nothing changes.
//!
//! Filters are parameters, too: see [`filter`](crate::filter).

use std::time::Duration;

use bytes::Bytes;

use crate::filter::{LocationFilter, RangeFilter};
use crate::setters::setters;
use crate::track::TrackNamespace;

/// Which groups of a track go first: GROUP_ORDER (section 9.20.8).
///
/// It decides which group is sent first when there is a choice, and the order of the groups in the
/// response to a FETCH.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum GroupOrder {
    /// Ascending Group IDs. The default.
    #[default]
    OldestFirst,
    /// Descending Group IDs, so that a subscriber catches up with the live edge first.
    NewestFirst,
}

/// An authorization token: AUTHORIZATION_TOKEN (section 8.9).
///
/// A token travels by value, or is registered once under an alias, to be used again by that alias.
/// An alias works only if the peer allows it with [`Setup::max_auth_token_cache_size`](crate::message::Setup::max_auth_token_cache_size). This crate
/// does not offer that itself yet, so all tokens that the application receives are
/// [`UseValue`](Self::UseValue).
///
/// The session hands tokens on as they are. What they mean, and whether they are valid, is up to
/// the application.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum AuthToken {
    /// Forgets a token that was registered.
    Delete {
        /// The alias of the token.
        alias: u64,
    },
    /// Uses a token and registers it, so that later requests can name it by its alias.
    Register {
        /// The alias for the token. It must not be in use.
        alias: u64,
        /// The type of the token, from the registry of the draft. 0 is for types that both sides
        /// have agreed on elsewhere.
        token_type: u64,
        /// The token itself.
        token_value: Bytes,
    },
    /// Uses a token that was registered before.
    UseAlias {
        /// The alias of the token.
        alias: u64,
    },
    /// Uses a token once, without registering it.
    UseValue {
        /// The type of the token, as in [`Register`](Self::Register).
        token_type: u64,
        /// The token itself.
        token_value: Bytes,
    },
}

/// The parameters of a [`SubscribeRequest`](crate::message::SubscribeRequest) (section 9.6).
///
/// `None` leaves a parameter out, so the default of the draft applies.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct SubscribeParameters {
    /// Which part of the track to send. Without it, no object is left out because of its location.
    pub filter: Option<LocationFilter>,
    /// Whether objects are sent at all. `Some(false)` sets the subscription up in a paused state.
    /// The default is `true`.
    pub forward: Option<bool>,
    /// The priority among all requests of this session. Smaller numbers go first. The default is
    /// 128.
    pub priority: Option<u8>,
    /// Which groups go first. Without it, the publisher's preference counts.
    pub group_order: Option<GroupOrder>,
    /// How long an object is worth sending after it has arrived. See
    /// [`DeliveryTimeouts`](crate::object::DeliveryTimeouts).
    pub object_delivery_timeout: Option<Duration>,
    /// How long a subgroup is worth sending after it is complete. See
    /// [`DeliveryTimeouts`](crate::object::DeliveryTimeouts).
    pub subgroup_delivery_timeout: Option<Duration>,
    /// How long a relay may wait for a publisher of the track. By default it does not wait.
    pub rendezvous_timeout: Option<Duration>,
    /// Asks for objects that are already published as well. They come on a stream of their own.
    pub fill: Option<FillParameters>,
    /// Asks the publisher to begin a new group soon: the largest known Group ID plus 1, or 0 if
    /// none is known. A track without [`DYNAMIC_GROUPS`](crate::property::DYNAMIC_GROUPS) ignores
    /// it.
    pub new_group_request: Option<u64>,
    /// Whether SUBSCRIBE_OK should carry the properties of the track. The default is `true`. Draft
    /// 18 does not have this parameter.
    ///
    /// A publisher does not have to look at it. It always gives the real properties, and its
    /// session leaves them out if they are not wanted.
    pub include_properties: Option<bool>,
    /// Which objects to send, by their numbers and properties. Draft 22 only. See
    /// [`RangeFilters`](crate::filter::RangeFilters).
    pub range_filters: Vec<RangeFilter>,
    /// Tokens that authorize this request.
    pub auth_tokens: Vec<AuthToken>,
}

/// The parameters of a [`PublishRequest`](crate::message::PublishRequest) (section 9.8).
///
/// The publisher proposes them, and the subscriber may choose others in its [`PublishOk`](crate::message::PublishOk). Draft 18
/// has only `forward` and `auth_tokens`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct PublishParameters {
    /// Which part of the track the publisher is going to send.
    pub filter: Option<LocationFilter>,
    /// Whether objects are sent before the subscriber has answered. The default is `true`.
    pub forward: Option<bool>,
    /// The priority among all requests of this session. Smaller numbers go first. The default is
    /// 128.
    pub priority: Option<u8>,
    /// Which groups go first.
    pub group_order: Option<GroupOrder>,
    /// How long an object is worth sending after it has arrived. See
    /// [`DeliveryTimeouts`](crate::object::DeliveryTimeouts).
    pub object_delivery_timeout: Option<Duration>,
    /// How long a subgroup is worth sending after it is complete. See
    /// [`DeliveryTimeouts`](crate::object::DeliveryTimeouts).
    pub subgroup_delivery_timeout: Option<Duration>,
    /// Tokens that authorize this request.
    pub auth_tokens: Vec<AuthToken>,
}

/// How the subscriber wants a track that was offered with PUBLISH.
///
/// `None` agrees with what the publisher has proposed. Draft 18 sends these parameters in
/// PUBLISH_OK. Draft 22 has no room for them there, so the session sends a REQUEST_UPDATE of its
/// own.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct PublishOkParameters {
    /// Which part of the track to send.
    pub filter: Option<LocationFilter>,
    /// Whether objects are sent at all.
    pub forward: Option<bool>,
    /// The priority among all requests of this session. Smaller numbers go first.
    pub priority: Option<u8>,
    /// Which groups go first.
    pub group_order: Option<GroupOrder>,
    /// How long an object is worth sending after it has arrived. See
    /// [`DeliveryTimeouts`](crate::object::DeliveryTimeouts).
    pub object_delivery_timeout: Option<Duration>,
    /// How long a subgroup is worth sending after it is complete. See
    /// [`DeliveryTimeouts`](crate::object::DeliveryTimeouts).
    pub subgroup_delivery_timeout: Option<Duration>,
    /// Asks for a new group soon, as in [`SubscribeParameters::new_group_request`].
    pub new_group_request: Option<u64>,
}

/// The parameters of a [`Fetch`](crate::message::Fetch) (section 9.11).
///
/// `None` leaves a parameter out, so the default of the draft applies.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct FetchParameters {
    /// Which part of the track to fetch. An open end means the Largest Object.
    pub filter: Option<LocationFilter>,
    /// The priority among all requests of this session. Smaller numbers go first. The default is
    /// 128.
    pub priority: Option<u8>,
    /// The order of the groups in the response.
    pub group_order: Option<GroupOrder>,
    /// How long a relay may wait for objects that it does not have yet. It reports those that did
    /// not come in time as [`EndOfTimedOutRange`](crate::object::TrackItem::EndOfTimedOutRange). With 0, it
    /// sends only what it has.
    pub fill_timeout: Option<Duration>,
    /// Whether FETCH_OK should carry the properties of the track, as in
    /// [`SubscribeParameters::include_properties`].
    pub include_properties: Option<bool>,
    /// Which objects to send, by their numbers and properties. Draft 22 only.
    pub range_filters: Vec<RangeFilter>,
    /// Tokens that authorize this request.
    pub auth_tokens: Vec<AuthToken>,
}

/// The parameters of a [`TrackStatus`](crate::message::TrackStatus) (section 9.13).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct TrackStatusParameters {
    /// Whether the answer should carry the properties of the track, as in
    /// [`SubscribeParameters::include_properties`].
    pub include_properties: Option<bool>,
    /// Tokens that authorize this request.
    pub auth_tokens: Vec<AuthToken>,
}

/// The parameters of a [`SubscribeTracks`](crate::message::SubscribeTracks) (section 9.18).
///
/// The drafts are not clear about whether some of them may be there. The session accepts those from
/// the peer, but it returns an error if the application wants to send one. They are marked below as
/// *receive only*.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct SubscribeTracksParameters {
    /// Whether the tracks that match send objects at once. The default is `true`.
    pub forward: Option<bool>,
    /// Which groups go first. Receive only at draft 18.
    pub group_order: Option<GroupOrder>,
    /// Whether each PUBLISH should carry the properties of its track, as in
    /// [`SubscribeParameters::include_properties`].
    pub include_properties: Option<bool>,
    /// Which tracks and which of their objects to send. Only here,
    /// [`TrackProperty`](crate::filter::RangeFilterType::TrackProperty) filters are allowed. Draft 22 only.
    pub range_filters: Vec<RangeFilter>,
    /// Tokens that authorize this request. They do not go on to the tracks.
    pub auth_tokens: Vec<AuthToken>,
    /// Receive only. Which part of each track to send.
    pub filter: Option<LocationFilter>,
    /// Receive only. The priority of each track.
    pub priority: Option<u8>,
    /// Receive only. The object delivery timeout of each track.
    pub object_delivery_timeout: Option<Duration>,
    /// Receive only. The subgroup delivery timeout of each track.
    pub subgroup_delivery_timeout: Option<Duration>,
    /// Receive only. How long to wait for a publisher.
    pub rendezvous_timeout: Option<Duration>,
    /// Receive only. Asks for objects that are already published.
    pub fill: Option<FillParameters>,
    /// Receive only. Asks for a new group.
    pub new_group_request: Option<u64>,
}

/// The parameters of a [`RequestUpdate`](crate::message::RequestUpdate) (section 9.5).
///
/// `None` means that nothing changes. Which parameters may be there depends on the request that is
/// updated: most are for subscriptions, and `track_namespace_prefix` is for SUBSCRIBE_NAMESPACE and
/// SUBSCRIBE_TRACKS.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct RequestUpdateParameters {
    /// A new Location Filter. For a relative one, the Largest Object at the time of the update
    /// counts.
    pub filter: Option<LocationFilter>,
    /// Pauses the subscription with `Some(false)`, and resumes it with `Some(true)`.
    pub forward: Option<bool>,
    /// The new priority of a subscription or a FETCH. Smaller numbers go first.
    pub priority: Option<u8>,
    /// A new object delivery timeout.
    pub object_delivery_timeout: Option<Duration>,
    /// A new subgroup delivery timeout.
    pub subgroup_delivery_timeout: Option<Duration>,
    /// Asks for a fill: objects that are already published, on a stream of their own.
    pub fill: Option<FillParameters>,
    /// Asks for a new group soon, as in [`SubscribeParameters::new_group_request`]. It is an error
    /// if the track does not have [`DYNAMIC_GROUPS`](crate::property::DYNAMIC_GROUPS).
    pub new_group_request: Option<u64>,
    /// The new prefix of a SUBSCRIBE_NAMESPACE or a SUBSCRIBE_TRACKS.
    pub track_namespace_prefix: Option<TrackNamespace>,
    /// New Range Filters. They replace all old ones of the same type;
    /// [`RangeFilter::remove`](crate::filter::RangeFilter::remove) takes a type away. Draft 22 only.
    pub range_filters: Vec<RangeFilter>,
    /// Tokens that authorize the request from now on.
    pub auth_tokens: Vec<AuthToken>,
}

/// Asks for a fill: FILL_PARAMETERS (sections 3.4 and 9.20.15).
///
/// A fill brings objects that were published before the subscription, on a stream of their own. So
/// a subscriber gets the past and the present with a single request. What is `None` is as in the
/// subscription.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct FillParameters {
    /// Which part of the track to fill in. An open end means the Largest Object.
    pub filter: Option<LocationFilter>,
    /// The priority of the fill. Smaller numbers go first.
    pub priority: Option<u8>,
    /// The order of the groups in the fill.
    pub group_order: Option<GroupOrder>,
    /// How long a relay may wait for missing objects, as in [`FetchParameters::fill_timeout`].
    pub fill_timeout: Option<Duration>,
    /// Range Filters for the fill. Without any, those of the subscription apply. Draft 22 only.
    pub range_filters: Vec<RangeFilter>,
}

// What a type cannot do without is in `new` alone, and what only the peer can send has no method.
setters! {
    SubscribeParameters {
        with_filter(filter: LocationFilter),
        with_forward(forward: bool),
        with_priority(priority: u8),
        with_group_order(group_order: GroupOrder),
        with_object_delivery_timeout(object_delivery_timeout: Duration),
        with_subgroup_delivery_timeout(subgroup_delivery_timeout: Duration),
        with_rendezvous_timeout(rendezvous_timeout: Duration),
        with_fill(fill: FillParameters),
        with_new_group_request(new_group_request: u64),
        with_include_properties(include_properties: bool),
        with_range_filters(range_filters: Vec<RangeFilter>),
        with_auth_tokens(auth_tokens: Vec<AuthToken>),
    }
    PublishParameters {
        with_filter(filter: LocationFilter),
        with_forward(forward: bool),
        with_priority(priority: u8),
        with_group_order(group_order: GroupOrder),
        with_object_delivery_timeout(object_delivery_timeout: Duration),
        with_subgroup_delivery_timeout(subgroup_delivery_timeout: Duration),
        with_auth_tokens(auth_tokens: Vec<AuthToken>),
    }
    PublishOkParameters {
        with_filter(filter: LocationFilter),
        with_forward(forward: bool),
        with_priority(priority: u8),
        with_group_order(group_order: GroupOrder),
        with_object_delivery_timeout(object_delivery_timeout: Duration),
        with_subgroup_delivery_timeout(subgroup_delivery_timeout: Duration),
        with_new_group_request(new_group_request: u64),
    }
    FetchParameters {
        with_filter(filter: LocationFilter),
        with_priority(priority: u8),
        with_group_order(group_order: GroupOrder),
        with_fill_timeout(fill_timeout: Duration),
        with_include_properties(include_properties: bool),
        with_range_filters(range_filters: Vec<RangeFilter>),
        with_auth_tokens(auth_tokens: Vec<AuthToken>),
    }
    TrackStatusParameters {
        with_include_properties(include_properties: bool),
        with_auth_tokens(auth_tokens: Vec<AuthToken>),
    }
    SubscribeTracksParameters {
        with_forward(forward: bool),
        with_group_order(group_order: GroupOrder),
        with_include_properties(include_properties: bool),
        with_range_filters(range_filters: Vec<RangeFilter>),
        with_auth_tokens(auth_tokens: Vec<AuthToken>),
    }
    RequestUpdateParameters {
        with_filter(filter: LocationFilter),
        with_forward(forward: bool),
        with_priority(priority: u8),
        with_object_delivery_timeout(object_delivery_timeout: Duration),
        with_subgroup_delivery_timeout(subgroup_delivery_timeout: Duration),
        with_fill(fill: FillParameters),
        with_new_group_request(new_group_request: u64),
        with_track_namespace_prefix(track_namespace_prefix: TrackNamespace),
        with_range_filters(range_filters: Vec<RangeFilter>),
        with_auth_tokens(auth_tokens: Vec<AuthToken>),
    }
    FillParameters {
        with_filter(filter: LocationFilter),
        with_priority(priority: u8),
        with_group_order(group_order: GroupOrder),
        with_fill_timeout(fill_timeout: Duration),
        with_range_filters(range_filters: Vec<RangeFilter>),
    }
}
