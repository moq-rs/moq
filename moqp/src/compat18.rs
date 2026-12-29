//! What only draft 18 has. Section numbers are those of draft 18.

use crate::{AbsoluteLocation, LocationFilter, Version};

/// SUBSCRIPTION_FILTER (5.1.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SubscriptionFilter {
    NextGroupStart,
    LargestObject,
    AbsoluteStart(AbsoluteLocation),
    AbsoluteRange {
        start: AbsoluteLocation,
        end_group: u64,
    },
}

/// `None`: draft 18 cannot express the filter.
/// `Range` widens to whole groups, so the subscriber side must trim.
pub(crate) fn to_subscription_filter(filter: LocationFilter) -> Option<SubscriptionFilter> {
    Some(match filter {
        LocationFilter::None => SubscriptionFilter::AbsoluteStart(AbsoluteLocation::MIN),
        LocationFilter::RelativeStart(0) => SubscriptionFilter::NextGroupStart,
        LocationFilter::RelativeStart(_) => return None,
        LocationFilter::NextObject => SubscriptionFilter::LargestObject,
        LocationFilter::AbsoluteStart(start) => SubscriptionFilter::AbsoluteStart(start),
        LocationFilter::AbsoluteStartGroupEnd { start, end_group } => {
            SubscriptionFilter::AbsoluteRange { start, end_group }
        }
        LocationFilter::AbsoluteRange { start, end } => SubscriptionFilter::AbsoluteRange {
            start,
            end_group: end.group,
        },
    })
}

impl From<SubscriptionFilter> for LocationFilter {
    fn from(filter: SubscriptionFilter) -> Self {
        match filter {
            SubscriptionFilter::NextGroupStart => LocationFilter::RelativeStart(0),
            SubscriptionFilter::LargestObject => LocationFilter::NextObject,
            SubscriptionFilter::AbsoluteStart(start) => LocationFilter::AbsoluteStart(start),
            SubscriptionFilter::AbsoluteRange { start, end_group } => {
                LocationFilter::AbsoluteStartGroupEnd { start, end_group }
            }
        }
    }
}

/// The FETCH that asks for what comes before a subscription (10.12.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum JoiningStart {
    /// This many groups before the subscription's.
    Relative(u64),
    /// From this group.
    Absolute(u64),
}

/// The three kinds of FETCH (10.12).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FetchType {
    /// `end` is one past the last object; object 0 means the whole group.
    Standalone {
        start: AbsoluteLocation,
        end: AbsoluteLocation,
    },
    Joining(JoiningStart),
}

/// From one past the last object to the last object. "The whole group" becomes
/// the last possible Object ID, and wraps back to 0 in `to_exclusive`.
pub(crate) fn to_inclusive(end: AbsoluteLocation) -> AbsoluteLocation {
    AbsoluteLocation::new(end.group, end.object.wrapping_sub(1))
}

pub(crate) fn to_exclusive(end: AbsoluteLocation) -> AbsoluteLocation {
    AbsoluteLocation::new(end.group, end.object.wrapping_add(1))
}

/// The range of a FETCH of its own. `None`: it depends on what is published,
/// which draft 18 can only express by joining a subscription.
pub(crate) fn to_standalone_fetch(filter: LocationFilter) -> Option<FetchType> {
    // An end beyond what is published stands for "everything" (10.13).
    let everything = AbsoluteLocation::new(u64::MAX, 0);
    let (start, end) = match filter {
        LocationFilter::None => (AbsoluteLocation::MIN, everything),
        LocationFilter::AbsoluteStart(start) => (start, everything),
        LocationFilter::AbsoluteStartGroupEnd { start, end_group } => {
            (start, AbsoluteLocation::new(end_group, 0))
        }
        LocationFilter::AbsoluteRange { start, end } => (start, to_exclusive(end)),
        LocationFilter::RelativeStart(_) | LocationFilter::NextObject => return None,
    };
    Some(FetchType::Standalone { start, end })
}

pub(crate) fn from_standalone_fetch(
    start: AbsoluteLocation,
    end: AbsoluteLocation,
) -> LocationFilter {
    if end.object == 0 {
        LocationFilter::AbsoluteStartGroupEnd {
            start,
            end_group: end.group,
        }
    } else {
        LocationFilter::AbsoluteRange {
            start,
            end: to_inclusive(end),
        }
    }
}

/// The FETCH that stands in for a fill. `None`: the filter selects nothing that
/// is already published.
pub(crate) fn fill_to_18(filter: LocationFilter) -> Option<FetchType> {
    Some(match filter {
        LocationFilter::NextObject | LocationFilter::RelativeStart(0) => return None,
        LocationFilter::RelativeStart(n) => FetchType::Joining(JoiningStart::Relative(n - 1)),
        LocationFilter::None => FetchType::Joining(JoiningStart::Absolute(0)),
        LocationFilter::AbsoluteStart(start) => {
            FetchType::Joining(JoiningStart::Absolute(start.group))
        }
        range => return to_standalone_fetch(range),
    })
}

/// GOAWAY on the control stream says which requests are too late (10.4). Draft
/// 22 has no such field: there, every request may still be answered.
pub(crate) fn goaway_request_id(version: Version, next_peer_request_id: u64) -> Option<u64> {
    (version == Version::Draft18).then_some(next_peer_request_id)
}
