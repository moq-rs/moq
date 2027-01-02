//! What only draft 18 has. Section numbers are those of draft 18.

use crate::code::PublishDoneStatusCode;
use crate::filter::LocationFilter;
use crate::framer::FrameType;
use crate::parameter::{PublishOkParameters, RequestUpdateParameters};
use crate::session::TrackSettings;
use crate::track::AbsoluteLocation;
use crate::{Error, Version};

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

/// Draft 18 has no FILL_PARAMETERS: a FETCH next to the SUBSCRIBE does the same.
pub(crate) fn fills_are_fetches(version: Version) -> bool {
    version == Version::Draft18
}

/// The range of a joining FETCH (10.12.2.1). `joining`: the Largest Object when the subscription
/// began. `None`: it is empty.
pub(crate) fn joining_range(
    start: JoiningStart,
    joining: Option<AbsoluteLocation>,
) -> Option<LocationFilter> {
    let end = joining?;
    let group = match start {
        JoiningStart::Relative(groups) => end.group.saturating_sub(groups),
        JoiningStart::Absolute(group) => group,
    };
    let start = AbsoluteLocation::new(group, 0);
    (start <= end).then_some(LocationFilter::AbsoluteRange { start, end })
}

/// GOAWAY on the control stream says which requests are too late (10.4). Draft
/// 22 has no such field: there, every request may still be answered.
pub(crate) fn goaway_request_id(version: Version, next_peer_request_id: u64) -> Option<u64> {
    (version == Version::Draft18).then_some(next_peer_request_id)
}

// ---------------------------------------------------------------------------
// Rules for subscriptions that differ

/// At draft 18, an endpoint has at most one subscription to a track in each
/// role (5.1).
pub(crate) fn allows_one_subscription_per_track(version: Version) -> bool {
    version == Version::Draft18
}

/// Draft 18 has no limit for the REQUEST_UPDATEs that wait for an answer, so
/// more than we want is no mistake of the peer.
pub(crate) fn has_max_request_updates(version: Version) -> bool {
    version != Version::Draft18
}

/// At draft 18, a FIN of whoever has made such a request cancels it (6.1). Everywhere else
/// it only says that no updates will come.
pub(crate) fn fin_cancels(version: Version, request: FrameType) -> bool {
    version == Version::Draft18
        && matches!(
            request,
            FrameType::SubscribeNamespace | FrameType::SubscribeTracks
        )
}

/// Whether the peer sends more than the filter selects. See
/// `to_subscription_filter`.
pub(crate) fn must_trim(version: Version, filter: LocationFilter) -> bool {
    version == Version::Draft18
        && matches!(filter, LocationFilter::AbsoluteRange { end, .. } if end.object != u64::MAX)
}

/// When an object has arrived, for its delivery timeouts (5.2): at draft 18 with
/// the first byte of its payload, at 22 with the end of its header.
pub(crate) fn object_starts_with_payload(version: Version) -> bool {
    version == Version::Draft18
}

/// Only draft 22 lets the first object of a subgroup set the timeouts for its
/// subgroup (10.1, 10.2).
pub(crate) fn has_timeouts_per_subgroup(version: Version) -> bool {
    version != Version::Draft18
}

/// Draft 22 has no code for a filter that has reached its end, because that does
/// not end a subscription (3.3.1): the subscriber may still move the end.
pub(crate) fn check_publish_done(
    version: Version,
    status: PublishDoneStatusCode,
) -> Result<(), Error> {
    if version != Version::Draft18 && status == PublishDoneStatusCode::SUBSCRIPTION_ENDED {
        return Err(Error::NotSupported(
            "the end of the filter does not end a subscription",
        ));
    }
    Ok(())
}

/// How the subscriber's settings for a PUBLISH reach the publisher: in the
/// answer at draft 18, in a REQUEST_UPDATE at 22, if there is anything to say.
/// What the application leaves out stays as the publisher proposed it.
pub(crate) fn split_publish_ok(
    version: Version,
    settings: &mut TrackSettings,
    mut params: PublishOkParameters,
) -> Result<(PublishOkParameters, Option<RequestUpdateParameters>), Error> {
    if version == Version::Draft18 {
        // Left out, it would mean "on".
        params.forward.get_or_insert(settings.forward);
        *settings = TrackSettings::from_publish_ok(&params, None);
        return Ok((params, None));
    }
    let proposed = &*settings; // Until the REQUEST_UPDATE is answered.
    let group_order = params.group_order;
    if group_order.is_some() && group_order != proposed.group_order {
        return Err(Error::NotSupported("only the publisher sets GROUP_ORDER"));
    }
    fn changed<T: PartialEq>(new: Option<T>, old: Option<T>) -> Option<T> {
        if new == old { None } else { new }
    }
    let update = RequestUpdateParameters {
        filter: changed(params.filter, Some(proposed.filter)),
        forward: changed(params.forward, Some(proposed.forward)),
        priority: changed(params.priority, Some(proposed.priority)),
        object_delivery_timeout: changed(
            params.object_delivery_timeout,
            proposed.object_delivery_timeout,
        ),
        subgroup_delivery_timeout: changed(
            params.subgroup_delivery_timeout,
            proposed.subgroup_delivery_timeout,
        ),
        new_group_request: params.new_group_request,
        ..RequestUpdateParameters::default()
    };
    let is_empty = update == RequestUpdateParameters::default();
    Ok((
        PublishOkParameters::default(),
        (!is_empty).then_some(update),
    ))
}

/// The other side of it. Draft 18 has defaults for what is left out.
pub(crate) fn apply_publish_ok(
    version: Version,
    settings: &mut TrackSettings,
    params: &mut PublishOkParameters,
    largest: Option<AbsoluteLocation>,
) {
    if version == Version::Draft18 {
        params.forward.get_or_insert(true);
        *settings = TrackSettings::from_publish_ok(params, largest);
    }
}
