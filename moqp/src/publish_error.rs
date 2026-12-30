/// A call that breaks the rules for publishing.
///
/// Of moxygen's codes, BLOCKED and CANCELLED are events here, and WRITE_ERROR
/// cannot happen without I/O.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum MoQPublishError {
    /// A call out of order, or an answer that does not fit its request.
    #[error("API error: {0}")]
    ApiError(&'static str),
    /// Too much waits already. The item was not taken.
    #[error("too far behind")]
    TooFarBehind,
    /// The objects break the order that the draft sets for a track.
    #[error("malformed track: {0}")]
    MalformedTrack(&'static str),
}
