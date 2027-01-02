//! From a Location Filter to the range that it selects (section 3.3.1).

use crate::filter::LocationFilter;
use crate::track::AbsoluteLocation;

/// A range of locations. Both ends are inclusive.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub struct SubscribeRange {
    /// The first location.
    pub start: AbsoluteLocation,
    /// The last location.
    pub end: AbsoluteLocation,
}

impl SubscribeRange {
    /// The range of all locations.
    pub const EVERYTHING: Self = Self {
        start: AbsoluteLocation::MIN,
        end: AbsoluteLocation::new(u64::MAX, u64::MAX),
    };

    /// Returns `true` if the location is in the range.
    pub fn contains(&self, location: AbsoluteLocation) -> bool {
        self.start <= location && location <= self.end
    }
}

/// Returns the range that a filter selects for a subscription.
///
/// `largest` is the Largest Object of the track when the filter takes effect, so the one in the
/// answer to the request. `None` means that nothing is published yet.
///
/// # Examples
///
/// ```
/// use moqp::filter::{LocationFilter, to_subscribe_range};
/// use moqp::track::AbsoluteLocation;
///
/// let largest = Some(AbsoluteLocation::new(7, 3));
/// let range = to_subscribe_range(LocationFilter::RelativeStart(1), largest);
/// assert_eq!(range.start, AbsoluteLocation::new(7, 0)); // The current group.
/// let range = to_subscribe_range(LocationFilter::NextObject, largest);
/// assert_eq!(range.start, AbsoluteLocation::new(7, 4));
/// ```
pub fn to_subscribe_range(
    filter: LocationFilter,
    largest: Option<AbsoluteLocation>,
) -> SubscribeRange {
    let from = |start| SubscribeRange {
        start,
        ..SubscribeRange::EVERYTHING
    };
    match filter {
        LocationFilter::None => SubscribeRange::EVERYTHING,
        LocationFilter::NextObject => from(largest.map_or(AbsoluteLocation::MIN, next_object)),
        LocationFilter::RelativeStart(groups) => {
            let next_group = largest.map_or(0, |largest| u128::from(largest.group) + 1);
            let group = next_group.saturating_sub(groups.into());
            let group = u64::try_from(group).unwrap_or(u64::MAX);
            from(AbsoluteLocation::new(group, 0))
        }
        LocationFilter::AbsoluteStart(start) => from(start),
        LocationFilter::AbsoluteStartGroupEnd { start, end_group } => SubscribeRange {
            start,
            end: AbsoluteLocation::new(end_group, u64::MAX),
        },
        LocationFilter::AbsoluteRange { start, end } => SubscribeRange { start, end },
    }
}

/// Returns the range that a filter selects for a FETCH or a fill, which never goes beyond the
/// Largest Object of the track.
///
/// Returns `None` if there is nothing in it. A FETCH is then refused with
/// [`INVALID_RANGE`](crate::code::RequestErrorCode::INVALID_RANGE), and a fill opens no stream
/// (section 3.4).
///
/// # Examples
///
/// ```
/// use moqp::filter::{LocationFilter, to_fetch_range};
/// use moqp::track::AbsoluteLocation;
///
/// let largest = AbsoluteLocation::new(7, 3);
/// let range = to_fetch_range(LocationFilter::None, Some(largest)).unwrap();
/// assert_eq!((range.start, range.end), (AbsoluteLocation::MIN, largest));
/// assert!(to_fetch_range(LocationFilter::None, None).is_none());
/// ```
pub fn to_fetch_range(
    filter: LocationFilter,
    largest: Option<AbsoluteLocation>,
) -> Option<SubscribeRange> {
    let mut range = to_subscribe_range(filter, largest);
    // The last location of all has nothing behind it.
    if filter == LocationFilter::NextObject {
        return None;
    }
    range.end = range.end.min(largest?);
    (range.start <= range.end).then_some(range)
}

/// The location right behind this one. The last one of all stays where it is.
fn next_object(location: AbsoluteLocation) -> AbsoluteLocation {
    match (
        location.object.checked_add(1),
        location.group.checked_add(1),
    ) {
        (Some(object), _) => AbsoluteLocation::new(location.group, object),
        (None, Some(group)) => AbsoluteLocation::new(group, 0),
        (None, None) => location,
    }
}
