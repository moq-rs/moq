//! The error of whoever writes track data.

/// A call that breaks the rules for publishing.
///
/// Only [`TooFarBehind`](Self::TooFarBehind) can happen to a correct application.
///
/// Of moxygen's codes, `BLOCKED` and `CANCELLED` are events here, and `WRITE_ERROR` cannot happen
/// without I/O.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum MoQPublishError {
    /// The call came out of order, or an answer does not fit its request. The text says more.
    #[error("API error: {0}")]
    ApiError(&'static str),
    /// Too much is waiting already, so the item was not taken. It may come again when there is
    /// room: see [`Event::FlowControl`](crate::Event::FlowControl).
    ///
    /// A REQUEST_UPDATE or a PUBLISH_STATE_NOTIFY can fail in the same way, if the peer does not
    /// read the messages of this request. No event says when there is room for them.
    #[error("too far behind")]
    TooFarBehind,
    /// The objects contradict what the track has said before, or their properties cannot be read.
    /// The text says more.
    #[error("malformed track: {0}")]
    MalformedTrack(&'static str),
}
