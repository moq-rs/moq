use std::time::Duration;

use bytes::Bytes;

use crate::Extensions;

/// A request, as the application sees it. The number on the wire is another
/// one, which only the core knows. The application names the requests it makes,
/// the core the incoming ones.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[non_exhaustive]
pub enum RequestId {
    Local(u64),
    Peer(u64),
}

/// One data stream of a request: a subgroup, a fill or a FETCH response. Its
/// sender names it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[non_exhaustive]
pub struct DataStreamId(pub u64);

impl DataStreamId {
    pub const fn new(id: u64) -> Self {
        Self(id)
    }
}

/// Location (8.2).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[non_exhaustive]
pub struct AbsoluteLocation {
    pub group: u64,
    pub object: u64,
}

impl AbsoluteLocation {
    pub const MIN: Self = Self::new(0, 0);

    pub const fn new(group: u64, object: u64) -> Self {
        Self { group, object }
    }
}

/// LOCATION_FILTER (9.20.9). Draft 18 can express most of it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum LocationFilter {
    None,
    /// Start this many groups back from the one after Largest.
    RelativeStart(u64),
    AbsoluteStart(AbsoluteLocation),
    /// Through the last object of `end_group`.
    AbsoluteStartGroupEnd {
        start: AbsoluteLocation,
        end_group: u64,
    },
    /// `end` is inclusive.
    AbsoluteRange {
        start: AbsoluteLocation,
        end: AbsoluteLocation,
    },
    NextObject,
}

/// GROUP_ORDER (9.20.8).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum GroupOrder {
    /// Ascending Group IDs.
    #[default]
    OldestFirst,
    NewestFirst,
}

/// 8.7. At most 32 fields, none of them empty, 4,096 bytes in all.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[non_exhaustive]
pub struct TrackNamespace(pub Vec<Bytes>);

impl TrackNamespace {
    pub fn new(fields: impl IntoIterator<Item = impl Into<Bytes>>) -> Self {
        Self(fields.into_iter().map(Into::into).collect())
    }

    /// Whether it matches the prefix, field by field (2.4.2).
    pub fn starts_with(&self, prefix: &Self) -> bool {
        self.0.starts_with(&prefix.0)
    }

    /// What follows the prefix, as in NAMESPACE. `None`: it does not match.
    pub fn strip_prefix(&self, prefix: &Self) -> Option<Self> {
        let suffix = self.0.strip_prefix(&prefix.0[..])?;
        Some(Self(suffix.to_vec()))
    }

    /// The whole namespace, from a prefix and what follows it.
    pub fn join(&self, suffix: &Self) -> Self {
        Self(self.0.iter().chain(&suffix.0).cloned().collect())
    }
}

/// 2.4.1. At most 4,096 bytes in all.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[non_exhaustive]
pub struct FullTrackName {
    pub track_namespace: TrackNamespace,
    pub track_name: Bytes,
}

impl FullTrackName {
    pub fn new(track_namespace: TrackNamespace, track_name: impl Into<Bytes>) -> Self {
        Self {
            track_namespace,
            track_name: track_name.into(),
        }
    }
}

/// 8.9. Aliases work only if the peer allows them in its SETUP.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum AuthToken {
    Delete {
        alias: u64,
    },
    Register {
        alias: u64,
        token_type: u64,
        token_value: Bytes,
    },
    UseAlias {
        alias: u64,
    },
    UseValue {
        token_type: u64,
        token_value: Bytes,
    },
}

/// One of the five kinds of Range Filter (3.3.2). Draft 22 only.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub struct RangeFilter {
    pub filter_type: RangeFilterType,
    /// What follows the Length field, undecoded. Empty: remove the filter.
    pub value: Bytes,
}

impl RangeFilter {
    pub fn new(filter_type: RangeFilterType, value: impl Into<Bytes>) -> Self {
        Self {
            filter_type,
            value: value.into(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[non_exhaustive]
pub enum RangeFilterType {
    Subgroup,
    ObjectId,
    Priority,
    ObjectProperty,
    TrackProperty,
}

// The parameters of each message. `None` means that the parameter is absent, so
// the default of the draft applies. In an update it means "unchanged".

/// Of SUBSCRIBE (9.6).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct SubscribeParameters {
    pub filter: Option<LocationFilter>,
    pub forward: Option<bool>,
    pub priority: Option<u8>,
    pub group_order: Option<GroupOrder>,
    pub object_delivery_timeout: Option<Duration>,
    pub subgroup_delivery_timeout: Option<Duration>,
    /// How long a relay may wait for a publisher.
    pub rendezvous_timeout: Option<Duration>,
    /// Also send what is already published.
    pub fill: Option<FillParameters>,
    /// The largest known Group ID plus 1, or 0.
    pub new_group_request: Option<u64>,
    /// Whether the answer should have track properties. Ignored at draft 18.
    pub include_properties: Option<bool>,
    pub range_filters: Vec<RangeFilter>,
    pub auth_tokens: Vec<AuthToken>,
}

/// Of PUBLISH (9.8). At draft 18, only `forward` and `auth_tokens`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct PublishParameters {
    pub filter: Option<LocationFilter>,
    pub forward: Option<bool>,
    pub priority: Option<u8>,
    pub group_order: Option<GroupOrder>,
    pub object_delivery_timeout: Option<Duration>,
    pub subgroup_delivery_timeout: Option<Duration>,
    pub auth_tokens: Vec<AuthToken>,
}

/// How the subscriber wants a track that was offered to it. Draft 18 sends them
/// in PUBLISH_OK; at draft 22 the session sends a REQUEST_UPDATE for them.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct PublishOkParameters {
    pub filter: Option<LocationFilter>,
    pub forward: Option<bool>,
    pub priority: Option<u8>,
    pub group_order: Option<GroupOrder>,
    pub object_delivery_timeout: Option<Duration>,
    pub subgroup_delivery_timeout: Option<Duration>,
    pub new_group_request: Option<u64>,
}

/// Of FETCH (9.11).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct FetchParameters {
    pub filter: Option<LocationFilter>,
    pub priority: Option<u8>,
    pub group_order: Option<GroupOrder>,
    /// How long a relay may wait for missing objects.
    pub fill_timeout: Option<Duration>,
    /// Ignored at draft 18.
    pub include_properties: Option<bool>,
    pub range_filters: Vec<RangeFilter>,
    pub auth_tokens: Vec<AuthToken>,
}

/// Of TRACK_STATUS (9.13).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct TrackStatusParameters {
    /// Ignored at draft 18.
    pub include_properties: Option<bool>,
    pub auth_tokens: Vec<AuthToken>,
}

/// Of SUBSCRIBE_TRACKS (9.18).
///
/// The drafts are not clear about some of them. Those are accepted from the
/// peer, but sending one is an error.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct SubscribeTracksParameters {
    pub forward: Option<bool>,
    /// Receive only at draft 18.
    pub group_order: Option<GroupOrder>,
    /// Ignored at draft 18.
    pub include_properties: Option<bool>,
    pub range_filters: Vec<RangeFilter>,
    pub auth_tokens: Vec<AuthToken>,
    /// Receive only, as are all that follow.
    pub filter: Option<LocationFilter>,
    pub priority: Option<u8>,
    pub object_delivery_timeout: Option<Duration>,
    pub subgroup_delivery_timeout: Option<Duration>,
    pub rendezvous_timeout: Option<Duration>,
    pub fill: Option<FillParameters>,
    pub new_group_request: Option<u64>,
}

/// Of REQUEST_UPDATE (9.5). Which ones may be there depends on the request.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct RequestUpdateParameters {
    pub filter: Option<LocationFilter>,
    pub forward: Option<bool>,
    pub priority: Option<u8>,
    pub object_delivery_timeout: Option<Duration>,
    pub subgroup_delivery_timeout: Option<Duration>,
    pub fill: Option<FillParameters>,
    pub new_group_request: Option<u64>,
    /// For SUBSCRIBE_NAMESPACE and SUBSCRIBE_TRACKS.
    pub track_namespace_prefix: Option<TrackNamespace>,
    pub range_filters: Vec<RangeFilter>,
    pub auth_tokens: Vec<AuthToken>,
}

/// FILL_PARAMETERS (9.20.15). What is absent is as in the subscription.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct FillParameters {
    pub filter: Option<LocationFilter>,
    pub priority: Option<u8>,
    pub group_order: Option<GroupOrder>,
    pub fill_timeout: Option<Duration>,
    pub range_filters: Vec<RangeFilter>,
}

/// What travels on a request stream, in either direction. The variants are the
/// messages of the drafts. PUBLISH_DONE is not here: it follows the data, so it
/// is a `TrackItem`.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
#[allow(clippy::large_enum_variant)] // Requests are rare and move once.
pub enum ControlMessage {
    // Requests: the first message on the stream.
    Subscribe(SubscribeRequest),
    Publish(PublishRequest),
    Fetch(Fetch),
    TrackStatus(TrackStatus),
    PublishNamespace(PublishNamespace),
    SubscribeNamespace(SubscribeNamespace),
    SubscribeTracks(SubscribeTracks),
    /// Has a `RequestId` of its own, under which the answer arrives.
    RequestUpdate(RequestUpdate),

    // Answers. On the wire, all but the first two are REQUEST_OK.
    SubscribeOk(SubscribeOk),
    FetchOk(FetchOk),
    PublishOk(PublishOk),
    TrackStatusOk(TrackStatusOk),
    PublishNamespaceOk(PublishNamespaceOk),
    SubscribeNamespaceOk(SubscribeNamespaceOk),
    SubscribeTracksOk(SubscribeTracksOk),
    RequestUpdateOk(RequestUpdateOk),
    RequestError(RequestError),

    // From the publisher, once the request is accepted. They get no answer.
    Namespace(Namespace),
    NamespaceDone(NamespaceDone),
    /// PUBLISH_SKIPPED at 22.
    PublishBlocked(PublishBlocked),
    /// Draft 22 only.
    PublishStateNotify(PublishStateNotify),

    /// For this request only.
    Goaway(Goaway),
}

/// The peer's SETUP, or ours (9.1).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct Setup {
    pub path: Option<String>,
    pub authority: Option<String>,
    pub moqt_implementation: Option<String>,
    /// Bytes. `None` and 0: no token aliases.
    pub max_auth_token_cache_size: Option<u64>,
    /// Left out at draft 18. `None` and 0: no range filters.
    pub max_filter_ranges: Option<u64>,
    /// Left out at draft 18. `None` and 0: no limit.
    pub max_request_updates: Option<u64>,
    pub auth_tokens: Vec<AuthToken>,
}

/// SUBSCRIBE (9.6).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct SubscribeRequest {
    pub full_track_name: FullTrackName,
    pub params: SubscribeParameters,
}

/// PUBLISH (9.8).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct PublishRequest {
    pub full_track_name: FullTrackName,
    pub largest: Option<AbsoluteLocation>,
    pub expires: Option<Duration>,
    pub params: PublishParameters,
    pub extensions: Extensions,
}

/// FETCH (9.11).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct Fetch {
    pub full_track_name: FullTrackName,
    pub params: FetchParameters,
}

/// TRACK_STATUS (9.13).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct TrackStatus {
    pub full_track_name: FullTrackName,
    pub params: TrackStatusParameters,
}

/// PUBLISH_NAMESPACE (9.14).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct PublishNamespace {
    pub track_namespace: TrackNamespace,
    pub auth_tokens: Vec<AuthToken>,
}

/// SUBSCRIBE_NAMESPACE (9.15).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct SubscribeNamespace {
    pub track_namespace_prefix: TrackNamespace,
    pub auth_tokens: Vec<AuthToken>,
}

/// SUBSCRIBE_TRACKS (9.18).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct SubscribeTracks {
    pub track_namespace_prefix: TrackNamespace,
    pub params: SubscribeTracksParameters,
}

/// REQUEST_UPDATE (9.5).
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct RequestUpdate {
    pub existing_request_id: RequestId,
    pub params: RequestUpdateParameters,
}

/// SUBSCRIBE_OK (9.7).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct SubscribeOk {
    pub largest: Option<AbsoluteLocation>,
    pub expires: Option<Duration>,
    pub extensions: Extensions,
}

/// The REQUEST_OK (9.3) to a PUBLISH.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct PublishOk {
    pub params: PublishOkParameters,
    pub expires: Option<Duration>,
}

/// FETCH_OK (9.12).
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct FetchOk {
    /// Inclusive.
    pub end_location: AbsoluteLocation,
    pub end_of_track: bool,
    pub extensions: Extensions,
}

/// The REQUEST_OK to a TRACK_STATUS.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct TrackStatusOk {
    pub largest: Option<AbsoluteLocation>,
    pub track_properties: Extensions,
}

/// The REQUEST_OK to a PUBLISH_NAMESPACE. Draft 18 has no `expires` here and in
/// the next two, so it is left out there.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct PublishNamespaceOk {
    pub expires: Option<Duration>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct SubscribeNamespaceOk {
    pub expires: Option<Duration>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct SubscribeTracksOk {
    pub expires: Option<Duration>,
}

/// The REQUEST_OK to a REQUEST_UPDATE.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct RequestUpdateOk {
    pub largest: Option<AbsoluteLocation>,
    pub expires: Option<Duration>,
}

/// NAMESPACE (9.16): this one exists. The suffix follows the prefix of the
/// request.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct Namespace {
    pub track_namespace_suffix: TrackNamespace,
}

/// NAMESPACE_DONE (9.17): it is gone.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct NamespaceDone {
    pub track_namespace_suffix: TrackNamespace,
}

/// PUBLISH_SKIPPED (9.19): no PUBLISH will come for this track.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct PublishBlocked {
    pub track_namespace_suffix: TrackNamespace,
    pub track_name: Bytes,
}

/// PUBLISH_STATE_NOTIFY (9.10): a subscription changed without a
/// REQUEST_UPDATE. `None` means unchanged.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct PublishStateNotify {
    pub largest: Option<AbsoluteLocation>,
    pub forward: Option<bool>,
    pub filter: Option<LocationFilter>,
}

/// REQUEST_ERROR (9.4).
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct RequestError {
    pub error_code: RequestErrorCode,
    /// Cut to 1024 bytes when it is sent.
    pub reason_phrase: String,
    /// `None`: do not retry.
    pub retry_interval: Option<Duration>,
    /// Ask there instead. Goes with the code REDIRECT, and only with it.
    pub redirect: Option<Box<Redirect>>,
}

/// 9.4.1.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct Redirect {
    /// Empty: the URI of this session.
    pub connect_uri: String,
    pub full_track_name: FullTrackName,
}

// All of them are REQUEST_ERROR on the wire.
pub type SubscribeError = RequestError;
pub type FetchError = RequestError;
pub type TrackStatusError = RequestError;
pub type PublishError = RequestError;
pub type PublishNamespaceError = RequestError;
pub type SubscribeNamespaceError = RequestError;
pub type SubscribeTracksError = RequestError;
pub type RequestUpdateError = RequestError;

/// PUBLISH_DONE (9.9).
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct PublishDone {
    pub status_code: PublishDoneStatusCode,
    /// Cut to 1024 bytes when it is sent.
    pub reason_phrase: String,
}

/// GOAWAY (9.2).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct Goaway {
    /// Empty: the current one. Always empty from a client.
    pub new_session_uri: String,
    pub timeout: Option<Duration>,
}

/// How a subgroup's ID is encoded (11.3.1). A relay must preserve it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum SubgroupIdFormat {
    Zero,
    FirstObject,
    Present(u64),
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct ObjectHeader {
    pub group: u64,
    /// `None`: sent as a datagram.
    pub subgroup: Option<u64>,
    pub id: u64,
    /// `None`: the priority of the track.
    pub priority: Option<u8>,
    pub status: ObjectStatus,
    pub extensions: Extensions,
}

impl ObjectHeader {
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

/// 11.1.1.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum ObjectStatus {
    #[default]
    Normal,
    EndOfGroup,
    EndOfTrack,
}

macro_rules! constructors {
    ($($type:ident ( $($field:ident : $of:ty),* );)*) => {
        $(
            impl $type {
                /// The rest has its default value.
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

impl RequestUpdate {
    pub fn new(existing_request_id: RequestId, params: RequestUpdateParameters) -> Self {
        Self {
            existing_request_id,
            params,
        }
    }
}

impl FetchOk {
    pub fn new(end_location: AbsoluteLocation, end_of_track: bool) -> Self {
        Self {
            end_location,
            end_of_track,
            extensions: Extensions::new(),
        }
    }
}

impl RequestError {
    pub fn new(error_code: RequestErrorCode, reason_phrase: impl Into<String>) -> Self {
        Self {
            error_code,
            reason_phrase: reason_phrase.into(),
            retry_interval: None,
            redirect: None,
        }
    }
}

impl PublishDone {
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
            /// An open set: an unknown code from the peer is not an error.
            #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
            #[non_exhaustive]
            pub struct $type(pub u64);

            impl $type {
                $($(#[$note])* pub const $name: Self = Self($code);)*

                pub const fn new(code: u64) -> Self {
                    Self(code)
                }

                /// The name in the drafts. `None`: neither draft has this code.
                pub fn name(self) -> Option<&'static str> {
                    match self {
                        $(Self::$name => Some(stringify!($name)),)*
                        _ => None,
                    }
                }

                /// What the code counts as: an unknown one is INTERNAL_ERROR (13).
                pub fn or_internal_error(self) -> Self {
                    if self.name().is_some() { self } else { Self::INTERNAL_ERROR }
                }
            }
        )*
    };
}
codes! {
    /// Why a request failed (12.3).
    RequestErrorCode {
        INTERNAL_ERROR = 0x0,
        UNAUTHORIZED = 0x1,
        TIMEOUT = 0x2,
        NOT_SUPPORTED = 0x3,
        MALFORMED_AUTH_TOKEN = 0x4,
        EXPIRED_AUTH_TOKEN = 0x5,
        GOING_AWAY = 0x6,
        EXCESSIVE_LOAD = 0x9,
        DOES_NOT_EXIST = 0x10,
        INVALID_RANGE = 0x11,
        MALFORMED_TRACK = 0x12,
        /// Draft 18 only.
        DUPLICATE_SUBSCRIPTION = 0x19,
        UNINTERESTED = 0x20,
        PREFIX_OVERLAP = 0x30,
        NAMESPACE_TOO_LARGE = 0x31,
        /// Draft 18 only.
        INVALID_JOINING_REQUEST_ID = 0x32,
        UNSUPPORTED_EXTENSION = 0x33,
        REDIRECT = 0x34,
        /// Draft 22 only.
        CONFLICTING_FILTERS = 0x35,
        /// Draft 22 only.
        INVALID_FILTER = 0x36,
    }

    /// Why a stream was reset (12.5).
    ResetStreamErrorCode {
        INTERNAL_ERROR = 0x0,
        CANCELLED = 0x1,
        DELIVERY_TIMEOUT = 0x2,
        SESSION_CLOSED = 0x3,
        GOING_AWAY = 0x4,
        TOO_FAR_BEHIND = 0x5,
        UNKNOWN_OBJECT_STATUS = 0x6,
        EXPIRED_AUTH_TOKEN = 0x7,
        EXCESSIVE_LOAD = 0x9,
        MALFORMED_TRACK = 0x12,
    }

    /// Why a subscription ended (12.4).
    PublishDoneStatusCode {
        INTERNAL_ERROR = 0x0,
        UNAUTHORIZED = 0x1,
        TRACK_ENDED = 0x2,
        /// Draft 18 only.
        SUBSCRIPTION_ENDED = 0x3,
        GOING_AWAY = 0x4,
        TOO_FAR_BEHIND = 0x5,
        EXPIRED = 0x6,
        UPDATE_FAILED = 0x8,
        EXCESSIVE_LOAD = 0x9,
        MALFORMED_TRACK = 0x12,
    }

    /// Why the session ended (12.2).
    SessionCloseErrorCode {
        NO_ERROR = 0x0,
        INTERNAL_ERROR = 0x1,
        UNAUTHORIZED = 0x2,
        PROTOCOL_VIOLATION = 0x3,
        INVALID_REQUEST_ID = 0x4,
        DUPLICATE_TRACK_ALIAS = 0x5,
        KEY_VALUE_FORMATTING_ERROR = 0x6,
        INVALID_PATH = 0x8,
        MALFORMED_PATH = 0x9,
        GOAWAY_TIMEOUT = 0x10,
        CONTROL_MESSAGE_TIMEOUT = 0x11,
        DATA_STREAM_TIMEOUT = 0x12,
        AUTH_TOKEN_CACHE_OVERFLOW = 0x13,
        DUPLICATE_AUTH_TOKEN_ALIAS = 0x14,
        /// Draft 18 only.
        VERSION_NEGOTIATION_FAILED = 0x15,
        MALFORMED_AUTH_TOKEN = 0x16,
        UNKNOWN_AUTH_TOKEN_ALIAS = 0x17,
        EXPIRED_AUTH_TOKEN = 0x18,
        INVALID_AUTHORITY = 0x19,
        MALFORMED_AUTHORITY = 0x1A,
        /// Draft 22 only.
        TOO_MANY_REQUEST_UPDATES = 0x1B,
    }
}
