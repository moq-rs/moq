//! Which objects of a track to send, or to pass on.
//!
//! - A [`LocationFilter`] selects a range of the track, and [`RangeFilter`]s look at the numbers and
//!   properties of each object. Both are [parameters](crate::parameter) of a request, and the publisher
//!   applies them.
//! - [`ObjectFilter`] and [`TrackConsumerFilter`] work on this side: they stand before another
//!   [`TrackConsumer`](crate::object::TrackConsumer).

mod filters;
mod location;
pub(crate) mod range_filters;

use crate::track::AbsoluteLocation;

pub use self::filters::{ObjectFilter, TrackConsumerFilter};
pub use self::location::{SubscribeRange, to_fetch_range, to_subscribe_range};
pub use self::range_filters::{RangeFilter, RangeFilterType, RangeFilters};

/// Selects a range of a track by location: LOCATION_FILTER (sections 3.3.1 and 9.20.9).
///
/// Several forms are relative to the *Largest Object*, the last one that is published when the
/// filter takes effect. [`to_subscribe_range`] and
/// [`to_fetch_range`] turn a filter into the range that it stands for.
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
