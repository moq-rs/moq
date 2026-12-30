//! From a Location Filter to the range that it selects (3.3.1).

use crate::{AbsoluteLocation, LocationFilter};

/// What a subscription asks for. Both ends are inclusive.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub struct SubscribeRange {
    pub start: AbsoluteLocation,
    pub end: AbsoluteLocation,
}

impl SubscribeRange {
    pub const EVERYTHING: Self = Self {
        start: AbsoluteLocation::MIN,
        end: AbsoluteLocation::new(u64::MAX, u64::MAX),
    };

    pub fn contains(&self, location: AbsoluteLocation) -> bool {
        self.start <= location && location <= self.end
    }
}

/// `largest`: the Largest Object of the track when the filter takes effect, so
/// the one in the answer to the request. `None`: nothing is published yet.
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

/// The objects that a FETCH or a fill with this filter gets. `largest`: the Largest Object
/// of the track. `None`: there are none, so a FETCH is refused with INVALID_RANGE, and a fill
/// opens no stream (3.4).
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
