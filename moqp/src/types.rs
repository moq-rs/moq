//! The messages of the protocol, as an application sees them.
//!
//! They are the same for both drafts. What one draft cannot express is refused with
//! [`Error::NotSupported`](crate::Error::NotSupported), or left out where the documentation says
//! so. The codec turns them into bytes, and knows about Request IDs, Track Aliases and deltas, none
//! of which show up here.

use std::time::Duration;

use bytes::Bytes;

use crate::setters::setters;
use crate::{Extensions, RangeFilter};

/// Names a request, such as a subscription or a FETCH, between the session and the application.
///
/// This is not the Request ID on the wire, which only the session knows. The application chooses
/// the number of each request that it makes, and the session numbers those of the peer. The two
/// kinds never collide.
///
/// # Examples
///
/// ```
/// use moqp::RequestId;
///
/// let ours = RequestId::Local(7);
/// let theirs = RequestId::Peer(7);
/// assert_ne!(ours, theirs);
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[non_exhaustive]
pub enum RequestId {
    /// A request that this side makes. The application picks the number, which must not be in use.
    Local(u64),
    /// A request that the peer has made. The session counts them, starting at 0.
    Peer(u64),
}

/// Names one data stream of a request: a subgroup, a fill, or the response to a FETCH.
///
/// Whoever sends the stream chooses the number, and it has to be unique within its request. For a
/// stream that arrives, the session chooses it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[non_exhaustive]
pub struct DataStreamId(pub u64);

impl DataStreamId {
    /// Creates an ID from its number.
    pub const fn new(id: u64) -> Self {
        Self(id)
    }
}

/// The position of an object in its track: a Group ID and an Object ID (section 8.2).
///
/// Locations are ordered by group first, and by object within a group.
///
/// # Examples
///
/// ```
/// use moqp::AbsoluteLocation;
///
/// assert!(AbsoluteLocation::new(1, 99) < AbsoluteLocation::new(2, 0));
/// ```
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[non_exhaustive]
pub struct AbsoluteLocation {
    /// The Group ID.
    pub group: u64,
    /// The Object ID within the group.
    pub object: u64,
}

impl AbsoluteLocation {
    /// The first location of all, object 0 of group 0.
    pub const MIN: Self = Self::new(0, 0);

    /// Creates a location from a Group ID and an Object ID.
    pub const fn new(group: u64, object: u64) -> Self {
        Self { group, object }
    }
}

/// Selects a range of a track by location: LOCATION_FILTER (sections 3.3.1 and 9.20.9).
///
/// Several forms are relative to the *Largest Object*, the last one that is published when the
/// filter takes effect. [`to_subscribe_range`](crate::to_subscribe_range) and
/// [`to_fetch_range`](crate::to_fetch_range) turn a filter into the range that it stands for.
///
/// Draft 18 can express most forms. For one that it cannot, the request fails with
/// [`Error::NotSupported`](crate::Error::NotSupported).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum LocationFilter {
    /// No filter: the whole track.
    None,
    /// Starts so many groups before the *next* group, and has no end.
    ///
    /// 0 starts with the next group, 1 with the current one, and 2 with the one before that.
    RelativeStart(u64),
    /// Starts at this location, and has no end.
    AbsoluteStart(AbsoluteLocation),
    /// Starts at a location, and goes on through the last object of a group.
    AbsoluteStartGroupEnd {
        /// The first location, inclusive.
        start: AbsoluteLocation,
        /// The last group, with all of its objects.
        end_group: u64,
    },
    /// Goes from one location to another.
    AbsoluteRange {
        /// The first location, inclusive.
        start: AbsoluteLocation,
        /// The last location, inclusive.
        end: AbsoluteLocation,
    },
    /// Starts right after the Largest Object, and has no end: only what is new.
    NextObject,
}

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

/// The namespace of a track: a sequence of fields (section 8.7).
///
/// A valid namespace has at most 32 fields, none of them empty, and 4,096 bytes in all. The session
/// checks this when it sends one, and refuses it with an error.
///
/// # Examples
///
/// ```
/// use moqp::TrackNamespace;
///
/// let namespace = TrackNamespace::new(["example.com", "meeting", "alice"]);
/// let prefix = TrackNamespace::new(["example.com", "meeting"]);
///
/// assert!(namespace.starts_with(&prefix));
/// let suffix = namespace.strip_prefix(&prefix).unwrap();
/// assert_eq!(suffix, TrackNamespace::new(["alice"]));
/// assert_eq!(prefix.join(&suffix), namespace);
/// ```
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[non_exhaustive]
pub struct TrackNamespace(pub Vec<Bytes>);

impl TrackNamespace {
    /// Creates a namespace from its fields.
    pub fn new(fields: impl IntoIterator<Item = impl Into<Bytes>>) -> Self {
        Self(fields.into_iter().map(Into::into).collect())
    }

    /// Returns `true` if the namespace matches the prefix, field by field (section 2.4.2).
    pub fn starts_with(&self, prefix: &Self) -> bool {
        self.0.starts_with(&prefix.0)
    }

    /// Returns the fields that follow the prefix, as NAMESPACE carries them.
    ///
    /// Returns `None` if the namespace does not start with the prefix.
    pub fn strip_prefix(&self, prefix: &Self) -> Option<Self> {
        let suffix = self.0.strip_prefix(&prefix.0[..])?;
        Some(Self(suffix.to_vec()))
    }

    /// Puts a prefix, which is `self`, and the suffix behind it together to a whole namespace.
    pub fn join(&self, suffix: &Self) -> Self {
        Self(self.0.iter().chain(&suffix.0).cloned().collect())
    }
}

/// The full name of a track: its namespace and its name (section 2.4.1).
///
/// Both together may have at most 4,096 bytes.
///
/// # Examples
///
/// ```
/// use moqp::{FullTrackName, TrackNamespace};
///
/// let namespace = TrackNamespace::new(["example.com", "meeting"]);
/// let track = FullTrackName::new(namespace, "audio");
/// assert_eq!(track.track_name, "audio");
/// ```
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[non_exhaustive]
pub struct FullTrackName {
    /// The namespace that the track belongs to.
    pub track_namespace: TrackNamespace,
    /// The name within the namespace. It is a sequence of bytes, and need not be text.
    pub track_name: Bytes,
}

impl FullTrackName {
    /// Creates a name from its two parts.
    pub fn new(track_namespace: TrackNamespace, track_name: impl Into<Bytes>) -> Self {
        Self {
            track_namespace,
            track_name: track_name.into(),
        }
    }
}

/// An authorization token: AUTHORIZATION_TOKEN (section 8.9).
///
/// A token travels by value, or is registered once under an alias, to be used again by that alias.
/// An alias works only if the peer allows it with [`Setup::max_auth_token_cache_size`]. This crate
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

// The parameters of each message. `None` means that the parameter is absent, so
// the default of the draft applies. In an update it means "unchanged".

/// The parameters of a [`SubscribeRequest`] (section 9.6).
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
    /// [`DeliveryTimeouts`](crate::DeliveryTimeouts).
    pub object_delivery_timeout: Option<Duration>,
    /// How long a subgroup is worth sending after it is complete. See
    /// [`DeliveryTimeouts`](crate::DeliveryTimeouts).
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
    /// [`RangeFilters`](crate::RangeFilters).
    pub range_filters: Vec<RangeFilter>,
    /// Tokens that authorize this request.
    pub auth_tokens: Vec<AuthToken>,
}

/// The parameters of a [`PublishRequest`] (section 9.8).
///
/// The publisher proposes them, and the subscriber may choose others in its [`PublishOk`]. Draft 18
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
    /// [`DeliveryTimeouts`](crate::DeliveryTimeouts).
    pub object_delivery_timeout: Option<Duration>,
    /// How long a subgroup is worth sending after it is complete. See
    /// [`DeliveryTimeouts`](crate::DeliveryTimeouts).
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
    /// [`DeliveryTimeouts`](crate::DeliveryTimeouts).
    pub object_delivery_timeout: Option<Duration>,
    /// How long a subgroup is worth sending after it is complete. See
    /// [`DeliveryTimeouts`](crate::DeliveryTimeouts).
    pub subgroup_delivery_timeout: Option<Duration>,
    /// Asks for a new group soon, as in [`SubscribeParameters::new_group_request`].
    pub new_group_request: Option<u64>,
}

/// The parameters of a [`Fetch`] (section 9.11).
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
    /// not come in time as [`EndOfTimedOutRange`](crate::TrackItem::EndOfTimedOutRange). With 0, it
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

/// The parameters of a [`TrackStatus`] (section 9.13).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct TrackStatusParameters {
    /// Whether the answer should carry the properties of the track, as in
    /// [`SubscribeParameters::include_properties`].
    pub include_properties: Option<bool>,
    /// Tokens that authorize this request.
    pub auth_tokens: Vec<AuthToken>,
}

/// The parameters of a [`SubscribeTracks`] (section 9.18).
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
    /// [`TrackProperty`](crate::RangeFilterType::TrackProperty) filters are allowed. Draft 22 only.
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

/// The parameters of a [`RequestUpdate`] (section 9.5).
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
    /// [`RangeFilter::remove`](crate::RangeFilter::remove) takes a type away. Draft 22 only.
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

/// A message on the stream of a request, in either direction.
///
/// It goes into the session with [`Command::Control`](crate::Command::Control), and comes out with
/// [`Event::Control`](crate::Event::Control). The variants have the names of the messages in the
/// drafts, but for the answers: on the wire, all but SUBSCRIBE_OK and FETCH_OK are REQUEST_OK.
///
/// PUBLISH_DONE is not here. It follows the data that it ends, so it is a
/// [`TrackItem`](crate::TrackItem::PublishDone).
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
#[allow(clippy::large_enum_variant)] // Requests are rare and move once.
pub enum ControlMessage {
    // Requests: the first message on the stream.
    /// Request: asks for a track.
    Subscribe(SubscribeRequest),
    /// Request: offers a track.
    Publish(PublishRequest),
    /// Request: asks for objects that are already published.
    Fetch(Fetch),
    /// Request: asks what the publisher knows of a track.
    TrackStatus(TrackStatus),
    /// Request: says that this side has tracks in a namespace.
    PublishNamespace(PublishNamespace),
    /// Request: asks which namespaces there are below a prefix.
    SubscribeNamespace(SubscribeNamespace),
    /// Request: asks for all tracks below a prefix, including those that are still to come.
    SubscribeTracks(SubscribeTracks),
    /// Request: changes another request. It has a [`RequestId`] of its own, under which the answer
    /// arrives.
    RequestUpdate(RequestUpdate),

    // Answers. On the wire, all but the first two are REQUEST_OK.
    /// Answer: accepts a [`Subscribe`](Self::Subscribe).
    SubscribeOk(SubscribeOk),
    /// Answer: accepts a [`Fetch`](Self::Fetch).
    FetchOk(FetchOk),
    /// Answer: accepts a [`Publish`](Self::Publish).
    PublishOk(PublishOk),
    /// Answer: what the publisher knows of the track.
    TrackStatusOk(TrackStatusOk),
    /// Answer: accepts a [`PublishNamespace`](Self::PublishNamespace).
    PublishNamespaceOk(PublishNamespaceOk),
    /// Answer: accepts a [`SubscribeNamespace`](Self::SubscribeNamespace).
    SubscribeNamespaceOk(SubscribeNamespaceOk),
    /// Answer: accepts a [`SubscribeTracks`](Self::SubscribeTracks).
    SubscribeTracksOk(SubscribeTracksOk),
    /// Answer: accepts a [`RequestUpdate`](Self::RequestUpdate).
    RequestUpdateOk(RequestUpdateOk),
    /// Answer: refuses any request.
    RequestError(RequestError),

    // From the publisher, once the request is accepted. They get no answer.
    /// From the publisher, for a [`SubscribeNamespace`](Self::SubscribeNamespace): there is such a
    /// namespace. It gets no answer.
    Namespace(Namespace),
    /// From the publisher, for a [`SubscribeNamespace`](Self::SubscribeNamespace): a namespace is
    /// gone.
    NamespaceDone(NamespaceDone),
    /// From the publisher, for a [`SubscribeTracks`](Self::SubscribeTracks): one track will not be
    /// offered. Draft 22 calls it PUBLISH_SKIPPED.
    PublishBlocked(PublishBlocked),
    /// From the publisher, for a subscription: its state has changed on its own. Draft 22 only.
    PublishStateNotify(PublishStateNotify),

    /// Asks the peer to move this request to another session. For the whole session, there is
    /// [`Command::Goaway`](crate::Command::Goaway).
    Goaway(Goaway),
}

impl ControlMessage {
    /// Returns whether this asks for something, so that whoever gets it owes an answer.
    ///
    /// A relay or a server can use this to decide about each request of a peer before it does
    /// anything else with it.
    ///
    /// ```
    /// use moqp::{ControlMessage, RequestError, RequestErrorCode, TrackNamespace, TrackStatus};
    /// use moqp::{FullTrackName, RequestUpdateOk};
    ///
    /// let name = FullTrackName::new(TrackNamespace::new(["live"]), "video");
    /// assert!(ControlMessage::TrackStatus(TrackStatus::new(name)).is_request());
    /// assert!(!ControlMessage::RequestUpdateOk(RequestUpdateOk::default()).is_request());
    /// let error = RequestError::new(RequestErrorCode::UNAUTHORIZED, "no");
    /// assert!(!ControlMessage::RequestError(error).is_request());
    /// ```
    pub fn is_request(&self) -> bool {
        self.starts_request() || matches!(self, Self::RequestUpdate(_))
    }

    /// Whether it is the first message of its stream.
    pub(crate) fn starts_request(&self) -> bool {
        matches!(
            self,
            Self::Subscribe(_)
                | Self::Publish(_)
                | Self::Fetch(_)
                | Self::TrackStatus(_)
                | Self::PublishNamespace(_)
                | Self::SubscribeNamespace(_)
                | Self::SubscribeTracks(_)
        )
    }
}

/// The options of SETUP, the first message of each side (section 9.1).
///
/// The same type serves both directions. In a SETUP that has arrived, `None` means that the peer
/// has not sent the option. In our own, [`MoQSession::new`](crate::MoQSession::new) gives `None` a
/// useful value where there is one, so the default is a good start.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct Setup {
    /// The path and query of the URI. Only from a client, and only over native QUIC: WebTransport
    /// has them in its own request.
    pub path: Option<String>,
    /// The host and port of the URI. Only from a client, and only over native QUIC.
    pub authority: Option<String>,
    /// The name and version of the implementation, for the logs of the peer. In our own SETUP,
    /// `None` sends those of this crate, and an empty text sends nothing.
    pub moqt_implementation: Option<String>,
    /// How many bytes of tokens the other side may register. Each counts 16 bytes more than its
    /// value. `None` and 0 allow no aliases. Our own SETUP cannot offer more than that yet.
    pub max_auth_token_cache_size: Option<u64>,
    /// How many ranges the Range Filters of one request may have. From the peer, `None` and 0 allow
    /// no such filters. In our own SETUP, `None` allows 64. Left out at draft 18.
    pub max_filter_ranges: Option<u64>,
    /// How many REQUEST_UPDATEs of one request may wait for an answer at a time. From the peer,
    /// `None` and 0 set no limit. In our own SETUP, `None` allows 16, and 0 is an error.
    ///
    /// The session sends no more updates than our own number either, whatever the peer allows.
    /// Draft 18 does not have the option. There the session stops reading the request while that
    /// many updates wait.
    ///
    /// Each update that waits can become a long answer. So with a high number, the answers to a
    /// slow subscriber can end a PUBLISH of ours with
    /// [`TOO_FAR_BEHIND`](ResetStreamErrorCode::TOO_FAR_BEHIND), which happens above 256 KiB.
    pub max_request_updates: Option<u64>,
    /// Tokens that authorize the session. Our own can only be [`AuthToken::UseValue`].
    pub auth_tokens: Vec<AuthToken>,
}

/// Asks for the objects of a track: SUBSCRIBE (section 9.6).
///
/// # Examples
///
/// ```
/// use moqp::{
///     FullTrackName, LocationFilter, SubscribeParameters, SubscribeRequest, TrackNamespace,
/// };
///
/// let track = FullTrackName::new(TrackNamespace::new(["clock"]), "date");
/// let params = SubscribeParameters::default()
///     // Begin with the current group.
///     .with_filter(LocationFilter::RelativeStart(1))
///     .with_priority(10);
/// let request = SubscribeRequest::new(track).with_params(params);
/// assert_eq!(request.params.priority, Some(10));
/// ```
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct SubscribeRequest {
    /// The track.
    pub full_track_name: FullTrackName,
    /// How to send it.
    pub params: SubscribeParameters,
}

/// Offers a track to a subscriber: PUBLISH (section 9.8).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct PublishRequest {
    /// The track.
    pub full_track_name: FullTrackName,
    /// The Largest Object so far. `None` if nothing is published yet.
    pub largest: Option<AbsoluteLocation>,
    /// After how long the publisher is going to end the subscription. `None` if it is not known.
    pub expires: Option<Duration>,
    /// What the publisher proposes.
    pub params: PublishParameters,
    /// The properties of the track. See [`Properties`](crate::Properties).
    pub extensions: Extensions,
}

/// Asks for objects that are already published: FETCH (section 9.11).
///
/// Draft 18 also has a *joining* FETCH, which refers to a subscription. For the application, both
/// look the same: the session looks up the subscription, and gives the FETCH an absolute range.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct Fetch {
    /// The track.
    pub full_track_name: FullTrackName,
    /// Which part, and how to send it.
    pub params: FetchParameters,
}

/// Asks what the publisher knows of a track, without subscribing: TRACK_STATUS (section 9.13).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct TrackStatus {
    /// The track.
    pub full_track_name: FullTrackName,
    /// What the answer should have.
    pub params: TrackStatusParameters,
}

/// Says that this side has tracks in a namespace: PUBLISH_NAMESPACE (section 9.14).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct PublishNamespace {
    /// The namespace.
    pub track_namespace: TrackNamespace,
    /// Tokens that authorize this request.
    pub auth_tokens: Vec<AuthToken>,
}

/// Asks which namespaces there are below a prefix: SUBSCRIBE_NAMESPACE (section 9.15).
///
/// The answers follow as [`Namespace`] and [`NamespaceDone`], for as long as the request is open.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct SubscribeNamespace {
    /// The prefix. An empty one matches every namespace.
    pub track_namespace_prefix: TrackNamespace,
    /// Tokens that authorize this request.
    pub auth_tokens: Vec<AuthToken>,
}

/// Asks for all tracks below a prefix: SUBSCRIBE_TRACKS (section 9.18).
///
/// The publisher offers each of them with a [`PublishRequest`] of its own, also those that come
/// later.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct SubscribeTracks {
    /// The prefix. An empty one matches every namespace.
    pub track_namespace_prefix: TrackNamespace,
    /// How to send the tracks.
    pub params: SubscribeTracksParameters,
}

/// Changes a request that is open: REQUEST_UPDATE (section 9.5).
///
/// Only so many may wait for an answer: see [`Setup::max_request_updates`]. If the peer does not
/// read them, the session takes no more above 256 KiB, and says
/// [`TooFarBehind`](crate::MoQPublishError::TooFarBehind).
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct RequestUpdate {
    /// The request to change.
    pub existing_request_id: RequestId,
    /// What changes.
    pub params: RequestUpdateParameters,
}

/// Accepts a SUBSCRIBE: SUBSCRIBE_OK (section 9.7).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct SubscribeOk {
    /// The Largest Object so far. `None` if nothing is published yet.
    pub largest: Option<AbsoluteLocation>,
    /// After how long the publisher is going to end the subscription. `None` if it is not known.
    pub expires: Option<Duration>,
    /// The properties of the track. See [`Properties`](crate::Properties).
    pub extensions: Extensions,
}

/// Accepts a PUBLISH, with REQUEST_OK (section 9.3).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct PublishOk {
    /// How the subscriber wants the track.
    pub params: PublishOkParameters,
    /// After how long the subscriber is going to end the subscription. `None` if it is not known.
    pub expires: Option<Duration>,
}

/// Accepts a FETCH: FETCH_OK (section 9.12). The objects follow on a data stream.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct FetchOk {
    /// The last location that the response covers, inclusive.
    pub end_location: AbsoluteLocation,
    /// Whether the track ends there.
    pub end_of_track: bool,
    /// The properties of the track. See [`Properties`](crate::Properties).
    pub extensions: Extensions,
}

/// Answers a TRACK_STATUS, with REQUEST_OK.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct TrackStatusOk {
    /// The Largest Object so far. `None` if nothing is published yet.
    pub largest: Option<AbsoluteLocation>,
    /// The properties of the track. See [`Properties`](crate::Properties).
    pub track_properties: Extensions,
}

/// Accepts a PUBLISH_NAMESPACE, with REQUEST_OK.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct PublishNamespaceOk {
    /// After how long the peer is going to end the request. `None` if it is not known. Left out at
    /// draft 18.
    pub expires: Option<Duration>,
}

/// Accepts a SUBSCRIBE_NAMESPACE, with REQUEST_OK.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct SubscribeNamespaceOk {
    /// After how long the peer is going to end the request. `None` if it is not known. Left out at
    /// draft 18.
    pub expires: Option<Duration>,
}

/// Accepts a SUBSCRIBE_TRACKS, with REQUEST_OK.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct SubscribeTracksOk {
    /// After how long the peer is going to end the request. `None` if it is not known. Left out at
    /// draft 18.
    pub expires: Option<Duration>,
}

/// Accepts a REQUEST_UPDATE, with REQUEST_OK.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct RequestUpdateOk {
    /// The Largest Object so far, for a subscription.
    pub largest: Option<AbsoluteLocation>,
    /// After how long the peer is going to end the request, counted from now.
    pub expires: Option<Duration>,
}

/// Reports a namespace: NAMESPACE (section 9.16).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct Namespace {
    /// What follows the prefix of the request. [`TrackNamespace::join`] makes the whole namespace.
    pub track_namespace_suffix: TrackNamespace,
}

/// Reports that a namespace is gone: NAMESPACE_DONE (section 9.17).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct NamespaceDone {
    /// What follows the prefix of the request.
    pub track_namespace_suffix: TrackNamespace,
}

/// Reports that a track which matches will not be offered: PUBLISH_SKIPPED (section 9.19).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct PublishBlocked {
    /// The namespace of the track, without the prefix of the request.
    pub track_namespace_suffix: TrackNamespace,
    /// The name of the track.
    pub track_name: Bytes,
}

/// Reports that a subscription has changed without a REQUEST_UPDATE: PUBLISH_STATE_NOTIFY (section
/// 9.10).
///
/// `None` means that nothing has changed.
///
/// The session does not take it if more than 256 KiB of messages would wait for the peer, and says
/// [`TooFarBehind`](crate::MoQPublishError::TooFarBehind). The message only informs, so it can be
/// left out, or a later one can say the same.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct PublishStateNotify {
    /// The Largest Object now.
    pub largest: Option<AbsoluteLocation>,
    /// Whether the publisher sends objects now.
    pub forward: Option<bool>,
    /// The Location Filter that is in effect now.
    pub filter: Option<LocationFilter>,
}

/// Refuses a request: REQUEST_ERROR (section 9.4).
///
/// # Examples
///
/// ```
/// use std::time::Duration;
///
/// use moqp::{RequestError, RequestErrorCode};
///
/// let error = RequestError::new(RequestErrorCode::EXCESSIVE_LOAD, "too many viewers")
///     .with_retry_interval(Duration::from_secs(5));
/// assert_eq!(error.error_code.name(), Some("EXCESSIVE_LOAD"));
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct RequestError {
    /// Why the request was refused.
    pub error_code: RequestErrorCode,
    /// More about the reason, for people. The session cuts it to 1,024 bytes when it sends it.
    pub reason_phrase: String,
    /// How long to wait before the request is worth another try. `None`: do not try again.
    pub retry_interval: Option<Duration>,
    /// Where to ask instead. It belongs to the code [`REDIRECT`](RequestErrorCode::REDIRECT), and
    /// to no other.
    pub redirect: Option<Box<Redirect>>,
}

/// Where a request may succeed (section 9.4.1).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct Redirect {
    /// The URI of the other server. If it is empty, the session stays the same. A client may not
    /// send one.
    pub connect_uri: String,
    /// The track to ask for there.
    pub full_track_name: FullTrackName,
}

// All of them are REQUEST_ERROR on the wire.
/// The answer that refuses a SUBSCRIBE. On the wire, all of these are REQUEST_ERROR.
pub type SubscribeError = RequestError;
/// The answer that refuses a FETCH.
pub type FetchError = RequestError;
/// The answer that refuses a TRACK_STATUS.
pub type TrackStatusError = RequestError;
/// The answer that refuses a PUBLISH.
pub type PublishError = RequestError;
/// The answer that refuses a PUBLISH_NAMESPACE.
pub type PublishNamespaceError = RequestError;
/// The answer that refuses a SUBSCRIBE_NAMESPACE.
pub type SubscribeNamespaceError = RequestError;
/// The answer that refuses a SUBSCRIBE_TRACKS.
pub type SubscribeTracksError = RequestError;
/// The answer that refuses a REQUEST_UPDATE.
pub type RequestUpdateError = RequestError;

/// Ends a subscription, from the side of the publisher: PUBLISH_DONE (section 9.9).
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct PublishDone {
    /// Why it has ended.
    pub status_code: PublishDoneStatusCode,
    /// More about the reason, for people. The session cuts it to 1,024 bytes when it sends it.
    pub reason_phrase: String,
}

/// Asks the peer to end the session, or one request, and to go on elsewhere: GOAWAY (section 9.2).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct Goaway {
    /// The URI for the new session. If it is empty, the current one stays valid. A client always
    /// leaves it empty.
    pub new_session_uri: String,
    /// How long the peer has time before it is cut off. `None` leaves that open.
    pub timeout: Option<Duration>,
}

/// How the header of a subgroup says its Subgroup ID (section 11.3.1).
///
/// All three can mean the same ID. A relay has to keep the form, though.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum SubgroupIdFormat {
    /// The Subgroup ID is 0.
    Zero,
    /// The Subgroup ID is the ID of the first object on the stream.
    FirstObject,
    /// The header has this Subgroup ID.
    Present(u64),
}

/// All that is known of an object, except for its payload (section 11.1.1).
///
/// # Examples
///
/// ```
/// use moqp::ObjectHeader;
///
/// let header = ObjectHeader::new(12, 0).with_priority(20);
/// assert_eq!((header.group, header.id), (12, 0));
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct ObjectHeader {
    /// The Group ID.
    pub group: u64,
    /// The Subgroup ID. `None` for an object that travels as a datagram.
    ///
    /// On the stream of a subgroup, it has to be the ID of that subgroup.
    pub subgroup: Option<u64>,
    /// The Object ID.
    pub id: u64,
    /// The Publisher Priority. Smaller numbers go first. `None` stands for that of the track.
    pub priority: Option<u8>,
    /// Whether this is an object, or the end of a group or of the track.
    pub status: ObjectStatus,
    /// The properties of the object. See [`Properties`](crate::Properties).
    pub extensions: Extensions,
}

impl ObjectHeader {
    /// Creates the header of a normal object, without a subgroup, a priority of its own, or
    /// properties.
    pub fn new(group: u64, id: u64) -> Self {
        Self {
            group,
            subgroup: None,
            id,
            priority: None,
            status: ObjectStatus::Normal,
            extensions: Extensions::new(),
        }
    }
}

/// What an object stands for (section 11.1.1). All but [`Normal`](Self::Normal) have no payload.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum ObjectStatus {
    /// An object with a payload, which may be empty.
    #[default]
    Normal,
    /// The group has no objects from this ID on.
    EndOfGroup,
    /// The track has no objects from this location on.
    EndOfTrack,
}

macro_rules! constructors {
    ($($type:ident ( $($field:ident : $of:ty),* );)*) => {
        $(
            impl $type {
                /// Creates the message with what it needs at least. The rest has its default value.
                pub fn new($($field: $of),*) -> Self {
                    Self { $($field: $field.into(),)* ..Self::default() }
                }
            }
        )*
    };
}
constructors! {
    SubscribeRequest(full_track_name: FullTrackName);
    PublishRequest(full_track_name: FullTrackName);
    Fetch(full_track_name: FullTrackName);
    TrackStatus(full_track_name: FullTrackName);
    PublishNamespace(track_namespace: TrackNamespace);
    SubscribeNamespace(track_namespace_prefix: TrackNamespace);
    SubscribeTracks(track_namespace_prefix: TrackNamespace);
    Namespace(track_namespace_suffix: TrackNamespace);
    NamespaceDone(track_namespace_suffix: TrackNamespace);
    PublishBlocked(track_namespace_suffix: TrackNamespace, track_name: impl Into<Bytes>);
    Redirect(connect_uri: impl Into<String>, full_track_name: FullTrackName);
    Goaway(new_session_uri: impl Into<String>, timeout: Option<Duration>);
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
    Setup {
        with_max_auth_token_cache_size(max_auth_token_cache_size: u64),
        with_max_filter_ranges(max_filter_ranges: u64),
        with_max_request_updates(max_request_updates: u64),
        with_auth_tokens(auth_tokens: Vec<AuthToken>),
    }
    SubscribeRequest {
        with_params(params: SubscribeParameters),
    }
    PublishRequest {
        with_largest(largest: AbsoluteLocation),
        with_expires(expires: Duration),
        with_params(params: PublishParameters),
        with_extensions(extensions: Extensions),
    }
    Fetch {
        with_params(params: FetchParameters),
    }
    TrackStatus {
        with_params(params: TrackStatusParameters),
    }
    PublishNamespace {
        with_auth_tokens(auth_tokens: Vec<AuthToken>),
    }
    SubscribeNamespace {
        with_auth_tokens(auth_tokens: Vec<AuthToken>),
    }
    SubscribeTracks {
        with_params(params: SubscribeTracksParameters),
    }
    SubscribeOk {
        with_largest(largest: AbsoluteLocation),
        with_expires(expires: Duration),
        with_extensions(extensions: Extensions),
    }
    PublishOk {
        with_params(params: PublishOkParameters),
        with_expires(expires: Duration),
    }
    FetchOk {
        with_extensions(extensions: Extensions),
    }
    TrackStatusOk {
        with_largest(largest: AbsoluteLocation),
        with_track_properties(track_properties: Extensions),
    }
    PublishNamespaceOk {
        with_expires(expires: Duration),
    }
    SubscribeNamespaceOk {
        with_expires(expires: Duration),
    }
    SubscribeTracksOk {
        with_expires(expires: Duration),
    }
    RequestUpdateOk {
        with_largest(largest: AbsoluteLocation),
        with_expires(expires: Duration),
    }
    PublishStateNotify {
        with_largest(largest: AbsoluteLocation),
        with_forward(forward: bool),
        with_filter(filter: LocationFilter),
    }
    RequestError {
        with_retry_interval(retry_interval: Duration),
    }
    Goaway {
        with_timeout(timeout: Duration),
    }
    ObjectHeader {
        with_subgroup(subgroup: u64),
        with_priority(priority: u8),
        with_status(status: ObjectStatus),
        with_extensions(extensions: Extensions),
    }
}

impl Setup {
    /// Sets [`path`](Self::path).
    #[must_use]
    pub fn with_path(mut self, path: impl Into<String>) -> Self {
        self.path = Some(path.into());
        self
    }

    /// Sets [`authority`](Self::authority).
    #[must_use]
    pub fn with_authority(mut self, authority: impl Into<String>) -> Self {
        self.authority = Some(authority.into());
        self
    }

    /// Sets [`moqt_implementation`](Self::moqt_implementation).
    #[must_use]
    pub fn with_moqt_implementation(mut self, moqt_implementation: impl Into<String>) -> Self {
        self.moqt_implementation = Some(moqt_implementation.into());
        self
    }
}

impl RequestUpdate {
    /// Creates an update of a request.
    pub fn new(existing_request_id: RequestId, params: RequestUpdateParameters) -> Self {
        Self {
            existing_request_id,
            params,
        }
    }
}

impl FetchOk {
    /// Creates an answer without track properties.
    pub fn new(end_location: AbsoluteLocation, end_of_track: bool) -> Self {
        Self {
            end_location,
            end_of_track,
            extensions: Extensions::new(),
        }
    }
}

impl RequestError {
    /// Creates an error without a retry interval and without a redirect: the peer should not try
    /// again.
    pub fn new(error_code: RequestErrorCode, reason_phrase: impl Into<String>) -> Self {
        Self {
            error_code,
            reason_phrase: reason_phrase.into(),
            retry_interval: None,
            redirect: None,
        }
    }

    /// Sets [`redirect`](Self::redirect).
    #[must_use]
    pub fn with_redirect(mut self, redirect: Redirect) -> Self {
        self.redirect = Some(Box::new(redirect));
        self
    }
}

impl PublishDone {
    /// Creates the message from its two parts.
    pub fn new(status_code: PublishDoneStatusCode, reason_phrase: impl Into<String>) -> Self {
        Self {
            status_code,
            reason_phrase: reason_phrase.into(),
        }
    }
}

macro_rules! codes {
    ($($(#[$doc:meta])* $type:ident { $($(#[$note:meta])* $name:ident = $code:literal,)* })*) => {
        $(
            $(#[$doc])*
            ///
            /// The set is open: a code from the peer that neither draft defines is kept as it is.
            #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
            #[non_exhaustive]
            pub struct $type(pub u64);

            impl $type {
                $($(#[$note])* pub const $name: Self = Self($code);)*

                /// Creates a code from its number.
                pub const fn new(code: u64) -> Self {
                    Self(code)
                }

                /// Returns the name in the drafts, or `None` if neither draft defines this code.
                pub fn name(self) -> Option<&'static str> {
                    match self {
                        $(Self::$name => Some(stringify!($name)),)*
                        _ => None,
                    }
                }

                /// Returns the code to act on: an unknown one counts as `INTERNAL_ERROR`.
                pub fn or_internal_error(self) -> Self {
                    if self.name().is_some() { self } else { Self::INTERNAL_ERROR }
                }
            }
        )*
    };
}
codes! {
    /// Why a request was refused (section 12.3).
    RequestErrorCode {
        /// An error of the implementation, or one that fits no other code.
        INTERNAL_ERROR = 0x0,
        /// The peer is not allowed to do this with the track or namespace.
        UNAUTHORIZED = 0x1,
        /// The request could not be completed in time, for example because no publisher has come.
        TIMEOUT = 0x2,
        /// This side does not take requests of this kind.
        NOT_SUPPORTED = 0x3,
        /// A token could not be decoded.
        MALFORMED_AUTH_TOKEN = 0x4,
        /// A token is no longer valid.
        EXPIRED_AUTH_TOKEN = 0x5,
        /// This side has received a GOAWAY, and takes no new requests.
        GOING_AWAY = 0x6,
        /// This side is overloaded. [`RequestError::retry_interval`] says when to try again.
        EXCESSIVE_LOAD = 0x9,
        /// The publisher does not have this track or namespace.
        DOES_NOT_EXIST = 0x10,
        /// There is nothing in the range that was asked for.
        INVALID_RANGE = 0x11,
        /// The objects of the track contradict each other.
        MALFORMED_TRACK = 0x12,
        /// There is a subscription to this track already. Draft 18 only.
        DUPLICATE_SUBSCRIPTION = 0x19,
        /// The subscriber does not want this track or namespace.
        UNINTERESTED = 0x20,
        /// The prefix overlaps with that of another request of the same kind.
        PREFIX_OVERLAP = 0x30,
        /// More matches the prefix than the publisher is willing to list.
        NAMESPACE_TOO_LARGE = 0x31,
        /// A joining FETCH refers to a subscription that does not exist. Draft 18 only.
        INVALID_JOINING_REQUEST_ID = 0x32,
        /// The track has a mandatory property that this side does not know.
        UNSUPPORTED_EXTENSION = 0x33,
        /// The request may succeed elsewhere: see [`RequestError::redirect`].
        REDIRECT = 0x34,
        /// The Range Filters of too many subscribers cannot be served together. Draft 22 only.
        CONFLICTING_FILTERS = 0x35,
        /// A Range Filter is not valid, or there are too many ranges. Draft 22 only.
        INVALID_FILTER = 0x36,
    }

    /// Why a stream was reset, or why the peer should stop sending it (section 12.5).
    ResetStreamErrorCode {
        /// An error of the implementation.
        INTERNAL_ERROR = 0x0,
        /// One side does not want the stream any more.
        CANCELLED = 0x1,
        /// The data was not delivered in time. See [`DeliveryTimeouts`](crate::DeliveryTimeouts).
        DELIVERY_TIMEOUT = 0x2,
        /// The session is closing.
        SESSION_CLOSED = 0x3,
        /// The request is refused because of a GOAWAY.
        GOING_AWAY = 0x4,
        /// The subscriber is so slow that the publisher gives the subscription up.
        TOO_FAR_BEHIND = 0x5,
        /// In the response to a FETCH: the publisher does not know whether the next object exists.
        UNKNOWN_OBJECT_STATUS = 0x6,
        /// The token of the request is no longer valid.
        EXPIRED_AUTH_TOKEN = 0x7,
        /// This side is overloaded.
        EXCESSIVE_LOAD = 0x9,
        /// The objects of the track contradict each other.
        MALFORMED_TRACK = 0x12,
    }

    /// Why a subscription has ended (section 12.4).
    PublishDoneStatusCode {
        /// An error of the implementation, or one that fits no other code.
        INTERNAL_ERROR = 0x0,
        /// The subscriber is no longer allowed to have the track.
        UNAUTHORIZED = 0x1,
        /// The track is complete, or is not published any more. This is the normal end.
        TRACK_ENDED = 0x2,
        /// The end of the subscription's filter is reached. Draft 18 only.
        SUBSCRIPTION_ENDED = 0x3,
        /// One side has sent a GOAWAY.
        GOING_AWAY = 0x4,
        /// The subscriber is so slow that too much waits for it.
        TOO_FAR_BEHIND = 0x5,
        /// The time in [`SubscribeOk::expires`] is over.
        EXPIRED = 0x6,
        /// A REQUEST_UPDATE of the subscription has failed.
        UPDATE_FAILED = 0x8,
        /// The publisher is overloaded.
        EXCESSIVE_LOAD = 0x9,
        /// The objects of the track contradict each other.
        MALFORMED_TRACK = 0x12,
    }

    /// Why a session was closed (section 12.2).
    SessionCloseErrorCode {
        /// A normal end.
        NO_ERROR = 0x0,
        /// An error of the implementation.
        INTERNAL_ERROR = 0x1,
        /// The client is not allowed to have a session.
        UNAUTHORIZED = 0x2,
        /// The peer has done something that the draft forbids.
        PROTOCOL_VIOLATION = 0x3,
        /// A Request ID was used twice, or has the parity of the other side.
        INVALID_REQUEST_ID = 0x4,
        /// A Track Alias was used for two tracks.
        DUPLICATE_TRACK_ALIAS = 0x5,
        /// A Key-Value-Pair could not be decoded.
        KEY_VALUE_FORMATTING_ERROR = 0x6,
        /// The server does not have this path, or PATH is not allowed here.
        INVALID_PATH = 0x8,
        /// The path does not follow the rules for URIs.
        MALFORMED_PATH = 0x9,
        /// The peer has not ended the session in time after a GOAWAY.
        GOAWAY_TIMEOUT = 0x10,
        /// The peer has not answered a control message in time.
        CONTROL_MESSAGE_TIMEOUT = 0x11,
        /// The peer has not sent the data that was expected on an open stream.
        DATA_STREAM_TIMEOUT = 0x12,
        /// The peer has registered more tokens than allowed.
        AUTH_TOKEN_CACHE_OVERFLOW = 0x13,
        /// A token was registered under an alias that is in use.
        DUPLICATE_AUTH_TOKEN_ALIAS = 0x14,
        /// Both sides have no version in common. Draft 18 only.
        VERSION_NEGOTIATION_FAILED = 0x15,
        /// A token could not be decoded.
        MALFORMED_AUTH_TOKEN = 0x16,
        /// No token is registered under this alias.
        UNKNOWN_AUTH_TOKEN_ALIAS = 0x17,
        /// A token is no longer valid.
        EXPIRED_AUTH_TOKEN = 0x18,
        /// The server does not serve this authority, or AUTHORITY is not allowed here.
        INVALID_AUTHORITY = 0x19,
        /// The authority does not follow the rules for URIs.
        MALFORMED_AUTHORITY = 0x1A,
        /// More REQUEST_UPDATEs wait for an answer than allowed. Draft 22 only.
        TOO_MANY_REQUEST_UPDATES = 0x1B,
    }
}
