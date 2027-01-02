//! Why a request, a stream, a subscription or a session has ended.
//!
//! There is a set of codes for each of the four. All of them are open: a code that neither draft
//! defines is kept as it is.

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
        /// This side is overloaded. [`RequestError::retry_interval`](crate::message::RequestError::retry_interval) says when to try again.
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
        /// The request may succeed elsewhere: see [`RequestError::redirect`](crate::message::RequestError::redirect).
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
        /// The data was not delivered in time. See [`DeliveryTimeouts`](crate::object::DeliveryTimeouts).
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
        /// The time in [`SubscribeOk::expires`](crate::message::SubscribeOk::expires) is over.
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
