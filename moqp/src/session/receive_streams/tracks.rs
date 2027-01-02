//! What we know of the tracks that come in: which alias stands for which, and what each
//! subscription wants of its track.

use std::collections::{BTreeSet, HashMap, VecDeque};
use std::time::Instant;

use crate::RequestId;
use crate::filter::range_filters::DEFAULT_PUBLISHER_PRIORITY;
use crate::filter::{LocationFilter, RangeFilters, to_subscribe_range};
use crate::object::ObjectHeader;
use crate::parameter::GroupOrder;
use crate::session::bidi_stream_control::TrackSettings;
use crate::track::{AbsoluteLocation, FullTrackName};
use crate::transport::StreamId;

/// Aliases that were in use. What still arrives for them is not wanted.
const MAX_ENDED_ALIASES: usize = 256;

/// What a subscription of ours selects, as far as the publisher can know.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::session) struct Selection {
    pub(in crate::session) state: TrackState,
    pub(in crate::session) settings: TrackSettings,
    /// What the updates that have no answer yet ask for, and all range filters after each.
    pub(in crate::session) updates: Vec<(Option<LocationFilter>, RangeFilters)>,
    /// From the answer, or from the PUBLISH.
    pub(in crate::session) largest: Option<AbsoluteLocation>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::session) enum TrackState {
    /// Our SUBSCRIBE has no answer yet.
    Subscribing,
    /// The application has not answered the PUBLISH yet.
    Offered,
    Accepted,
}

/// Whether the location filter of an update selects an object. `None`: it has none.
fn may_select(filter: Option<LocationFilter>, location: AbsoluteLocation) -> Option<bool> {
    Some(match filter? {
        // Where it starts, only the answer tells.
        LocationFilter::NextObject | LocationFilter::RelativeStart(_) => true,
        filter => to_subscribe_range(filter, None).contains(location),
    })
}

/// A subscription whose data we get.
#[derive(Debug)]
pub(super) struct ReceivedTrack {
    pub(super) selection: Selection,
    pub(super) alias: Option<u64>,
    /// Another subscription has, or had, the same alias.
    pub(super) shares_alias: bool,
    /// The peer sends more than we asked for.
    pub(super) trims: bool,
    /// With our alias, whether they have ended or not.
    pub(super) streams_received: u64,
    /// And those of fills.
    pub(super) open_streams: BTreeSet<StreamId>,
    pub(super) default_group_order: Option<GroupOrder>,
    /// For range filters.
    pub(super) default_priority: Option<u8>,
    /// From PUBLISH_DONE. `None`: the publisher does not know.
    pub(super) stream_count: Option<u64>,
    /// We have waited long enough for new streams. Only the open ones go on.
    pub(super) is_final: bool,
}

impl ReceivedTrack {
    pub(super) fn new(selection: Selection) -> Self {
        Self {
            selection,
            alias: None,
            shares_alias: false,
            trims: false,
            streams_received: 0,
            open_streams: BTreeSet::new(),
            default_group_order: None,
            default_priority: None,
            stream_count: None,
            is_final: false,
        }
    }

    pub(super) fn is_accepted(&self) -> bool {
        self.selection.state == TrackState::Accepted
    }

    /// Whether we have to look at each object. If the publisher sends more than
    /// it should for any other reason, that is for the application to see.
    pub(super) fn has_to_filter(&self) -> bool {
        !self.selection.settings.range_filters.is_empty() || self.shares_alias || self.trims
    }

    pub(super) fn takes(&self, header: &ObjectHeader) -> bool {
        if !self.is_accepted() || !self.has_to_filter() {
            return self.is_accepted();
        }
        let Selection {
            settings, updates, ..
        } = &self.selection;
        let location = AbsoluteLocation::new(header.group, header.id);
        let mut default_priority = self.default_priority;
        if settings.include_properties {
            default_priority = default_priority.or(Some(DEFAULT_PUBLISHER_PRIORITY));
        }
        let passes = |filters: &RangeFilters| {
            settings.has_unknown_filters || filters.may_pass_object(header, default_priority)
        };
        let mut is_selected = settings.range.contains(location);
        if is_selected && passes(&settings.range_filters) {
            return true;
        }
        // The publisher may have applied any of the updates that we have sent, so an object that
        // only the new filters select is no surprise.
        updates.iter().any(|(filter, range_filters)| {
            is_selected = may_select(*filter, location).unwrap_or(is_selected);
            is_selected && passes(range_filters)
        })
    }

    /// Whether we would see the last object of a group, if there is one.
    pub(super) fn takes_last_of(&self, group: u64) -> bool {
        let Selection {
            settings, updates, ..
        } = &self.selection;
        let last = AbsoluteLocation::new(group, u64::MAX);
        let selects_last = |(filter, _): &(_, _)| may_select(*filter, last) == Some(true);
        // An object that range filters leave out may be the last one.
        settings.range_filters.is_empty()
            && (settings.range.contains(last) || updates.iter().any(selects_last))
    }
}

/// Which track an alias stands for.
#[derive(Debug, Default)]
pub(super) struct TrackAliases {
    live: HashMap<u64, TrackAlias>,
    /// And when.
    ended: VecDeque<(u64, Instant)>,
}

#[derive(Debug)]
pub(super) struct TrackAlias {
    pub(super) full_track_name: FullTrackName,
    /// The subscriptions that share it.
    pub(super) requests: Vec<RequestId>,
}

impl TrackAliases {
    pub(super) fn get(&self, alias: u64) -> Option<&TrackAlias> {
        self.live.get(&alias)
    }

    /// Returns all that share the alias now.
    pub(super) fn add(
        &mut self,
        alias: u64,
        full_track_name: FullTrackName,
        request_id: RequestId,
    ) -> &[RequestId] {
        self.ended.retain(|(ended, _)| *ended != alias);
        let live = self.live.entry(alias).or_insert(TrackAlias {
            full_track_name,
            requests: Vec::new(),
        });
        live.requests.push(request_id);
        &live.requests
    }

    /// `true`: nobody else has the alias, so it is gone.
    pub(super) fn remove(&mut self, alias: u64, request_id: RequestId) -> bool {
        let Some(live) = self.live.get_mut(&alias) else {
            return false;
        };
        live.requests.retain(|other| *other != request_id);
        if !live.requests.is_empty() {
            return false;
        }
        self.live.remove(&alias);
        true
    }

    /// We do not want its data.
    pub(super) fn end(&mut self, alias: u64, now: Instant) {
        self.ended.retain(|(ended, _)| *ended != alias);
        self.ended.push_back((alias, now));
        if self.ended.len() > MAX_ENDED_ALIASES {
            self.ended.pop_front();
        }
    }

    /// When the alias ended, if nobody uses it again.
    pub(super) fn ended_at(&self, alias: u64) -> Option<Instant> {
        let mut ended = self.ended.iter();
        ended.find(|(ended, _)| *ended == alias).map(|(_, at)| *at)
    }

    #[cfg(test)]
    pub(super) fn len(&self) -> usize {
        self.live.len()
    }
}

/// What to do with data that has an alias.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Destination {
    /// Somebody takes it.
    Deliver,
    /// The application has not accepted the PUBLISH yet.
    WaitForAnswer,
    /// The message with the alias may still be under way.
    WaitForAlias,
    Discard,
}
