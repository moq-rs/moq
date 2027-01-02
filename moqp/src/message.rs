//! Requests, their answers, and the other messages of the protocol.
//!
//! A [`ControlMessage`] is any of them, except for [`Setup`], which goes into
//! [`MoQSession::new`](crate::MoQSession::new), and [`PublishDone`], which is the last
//! [`TrackItem`](crate::object::TrackItem) of a subscription.
//!
//! | Request | Its answer | Later on the same request |
//! | --- | --- | --- |
//! | [`SubscribeRequest`] | [`SubscribeOk`] | [`RequestUpdate`], [`PublishStateNotify`], [`PublishDone`] |
//! | [`PublishRequest`] | [`PublishOk`] | [`RequestUpdate`], [`PublishStateNotify`], [`PublishDone`] |
//! | [`Fetch`] | [`FetchOk`] | [`RequestUpdate`] |
//! | [`TrackStatus`] | [`TrackStatusOk`] | |
//! | [`PublishNamespace`] | [`PublishNamespaceOk`] | [`RequestUpdate`] |
//! | [`SubscribeNamespace`] | [`SubscribeNamespaceOk`] | [`RequestUpdate`], [`Namespace`], [`NamespaceDone`] |
//! | [`SubscribeTracks`] | [`SubscribeTracksOk`] | [`RequestUpdate`], [`PublishBlocked`] |
//! | [`RequestUpdate`] | [`RequestUpdateOk`] | |
//!
//! Each of them can be refused with a [`RequestError`], and ended with a [`Goaway`]. The
//! [parameters](crate::parameter) of the requests have a module of their own.
//!
//! The messages are the same for both drafts. What one draft cannot express is refused with
//! [`Error::NotSupported`](crate::Error::NotSupported), or left out where the documentation says so.
//! Request IDs, Track Aliases and deltas of the wire do not show up here.

use std::time::Duration;

use bytes::Bytes;

use crate::RequestId;
use crate::code::{PublishDoneStatusCode, RequestErrorCode};
use crate::filter::LocationFilter;
use crate::parameter::{
    AuthToken, FetchParameters, PublishOkParameters, PublishParameters, RequestUpdateParameters,
    SubscribeParameters, SubscribeTracksParameters, TrackStatusParameters,
};
use crate::property::Extensions;
use crate::setters::setters;
use crate::track::{AbsoluteLocation, FullTrackName, TrackNamespace};

/// A message on the stream of a request, in either direction.
///
/// It goes into the session with [`Command::Control`](crate::Command::Control), and comes out with
/// [`Event::Control`](crate::Event::Control). The variants have the names of the messages in the
/// drafts, but for the answers: on the wire, all but SUBSCRIBE_OK and FETCH_OK are REQUEST_OK.
///
/// PUBLISH_DONE is not here. It follows the data that it ends, so it is a
/// [`TrackItem`](crate::object::TrackItem::PublishDone).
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
    /// use moqp::code::RequestErrorCode;
    /// use moqp::message::RequestUpdateOk;
    /// use moqp::message::{ControlMessage, RequestError, TrackStatus};
    /// use moqp::track::FullTrackName;
    /// use moqp::track::TrackNamespace;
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
    /// [`TOO_FAR_BEHIND`](crate::code::ResetStreamErrorCode::TOO_FAR_BEHIND), which happens above 256 KiB.
    pub max_request_updates: Option<u64>,
    /// Tokens that authorize the session. Our own can only be [`AuthToken::UseValue`].
    pub auth_tokens: Vec<AuthToken>,
}

/// Asks for the objects of a track: SUBSCRIBE (section 9.6).
///
/// # Examples
///
/// ```
/// use moqp::filter::LocationFilter;
/// use moqp::message::SubscribeRequest;
/// use moqp::parameter::SubscribeParameters;
/// use moqp::track::{FullTrackName, TrackNamespace};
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
    /// The properties of the track. See [`Properties`](crate::property::Properties).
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
    /// The properties of the track. See [`Properties`](crate::property::Properties).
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
    /// The properties of the track. See [`Properties`](crate::property::Properties).
    pub extensions: Extensions,
}

/// Answers a TRACK_STATUS, with REQUEST_OK.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct TrackStatusOk {
    /// The Largest Object so far. `None` if nothing is published yet.
    pub largest: Option<AbsoluteLocation>,
    /// The properties of the track. See [`Properties`](crate::property::Properties).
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
/// use moqp::code::RequestErrorCode;
/// use moqp::message::RequestError;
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

// What a type cannot do without is in `new` alone, and what only the peer can send has no method.
setters! {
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
