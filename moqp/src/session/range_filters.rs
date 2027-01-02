//! Range Filters in requests (3.3.2). Whoever has got the request applies them to what it sends,
//! and whoever has made it to what comes, because an update takes effect at the two sides at
//! different times.

use super::bidi_stream_control::{Request, TrackSettings};
use super::{MoQSession, api_error};
use crate::Error;
use crate::code::RequestErrorCode;
use crate::filter::{RangeFilter, RangeFilters};
use crate::framer::FrameType;
use crate::message::RequestError;
use crate::parameter::FillParameters;
use crate::property::Extensions;
use crate::track::TrackNamespace;

/// Ranges that the peer may use in the filters of one request. Every object, or every track, is
/// compared with all of them.
pub(crate) const DEFAULT_MAX_FILTER_RANGES: u64 = 64;

impl RangeFilters {
    /// 3.4: a fill has those of its subscription, but its own ones override them.
    pub(super) fn of_fill(&self, fill: &FillParameters) -> Result<Self, &'static str> {
        let mut filters = self.clone();
        filters.try_update(&fill.range_filters)?;
        Ok(filters)
    }
}

fn has_filters(filters: &[RangeFilter], fill: Option<&FillParameters>) -> bool {
    !filters.is_empty() || fill.is_some_and(|fill| !fill.range_filters.is_empty())
}

impl MoQSession {
    /// Before we send a request, or an update of one that has the filters `current`. Returns
    /// those that it has then.
    pub(super) fn check_our_range_filters(
        &self,
        current: &RangeFilters,
        filters: &[RangeFilter],
        fill: Option<&FillParameters>,
    ) -> Result<RangeFilters, Error> {
        let mut new = current.clone();
        if !has_filters(filters, fill) {
            return Ok(new);
        }
        // That is so at draft 18 too, and before the peer's SETUP is there.
        if self.requests.peer_max_filter_ranges() == 0 {
            return Err(Error::NotSupported("the peer takes no range filters"));
        }
        new.try_update(filters).map_err(api_error)?;
        let mut ranges = new.range_count();
        if let Some(fill) = fill {
            new.of_fill(fill).map_err(api_error)?;
            // The draft does not say whether they count for the subscription, so the peer may
            // think that they do.
            let of_fill = RangeFilters::try_from(&fill.range_filters[..])?;
            ranges += of_fill.range_count();
        }
        if ranges as u64 > self.requests.peer_max_filter_ranges() {
            return Err(api_error("more ranges than the peer takes in filters"));
        }
        Ok(new)
    }

    /// The same for what the peer sends. The application never sees a request with filters that
    /// are not valid.
    pub(super) fn check_peer_range_filters(
        &self,
        current: &RangeFilters,
        filters: &[RangeFilter],
        fill: Option<&FillParameters>,
    ) -> Result<RangeFilters, RequestError> {
        let mut new = current.clone();
        if !has_filters(filters, fill) {
            return Ok(new);
        }
        let invalid = |reason| RequestError::new(RequestErrorCode::INVALID_FILTER, reason);
        let max = self.requests.max_filter_ranges();
        new.try_update(filters).map_err(invalid)?;
        let mut ranges = new.range_count();
        if let Some(fill) = fill {
            ranges = ranges.max(new.of_fill(fill).map_err(invalid)?.range_count());
        }
        // At 0, not even one without a range is allowed (9.1.6).
        if max == 0 || ranges > max {
            return Err(invalid("too many ranges in the filters"));
        }
        Ok(new)
    }

    // --- PUBLISHes that answer a SUBSCRIBE_TRACKS

    /// The SUBSCRIBE_TRACKS that a PUBLISH in this namespace belongs to. There is only one,
    /// because their prefixes do not overlap (3.6).
    fn tracks_request(&self, is_ours: bool, namespace: &TrackNamespace) -> Option<&Request> {
        let mut requests = self.requests.iter().map(|(_, request)| request);
        requests.find(|request| {
            request.request == FrameType::SubscribeTracks
                && request.is_ours == is_ours
                && request.accepted
                && namespace.starts_with(&request.full_track_name.track_namespace)
        })
    }

    /// What the subscriber wants of a track that we publish (3.6.1), and whether it wants to know
    /// its properties.
    pub(super) fn filters_for_our_publish(
        &self,
        namespace: &TrackNamespace,
        extensions: &Extensions,
    ) -> Result<(RangeFilters, bool), Error> {
        let Some(request) = self.tracks_request(false, namespace) else {
            return Ok((RangeFilters::default(), true));
        };
        let settings = &request.settings;
        let filters = settings.range_filters.for_track(extensions);
        let filters = filters.ok_or(api_error(
            "the filters of the SUBSCRIBE_TRACKS leave this track out",
        ))?;
        Ok((filters, settings.include_properties))
    }

    /// What we want of a track that the peer publishes.
    pub(super) fn settings_for_peer_publish(
        &self,
        settings: TrackSettings,
        namespace: &TrackNamespace,
        extensions: &Extensions,
    ) -> TrackSettings {
        let Some(request) = self.tracks_request(true, namespace) else {
            return settings;
        };
        let wanted = &request.settings;
        let mut settings = settings.with_properties(Some(wanted.include_properties));
        // While an update is under way, nobody knows which filters the publisher has used, and
        // without the properties, not which sets of them. If ours leave the track out, it was not
        // sent because of them.
        let is_known = request.sent_updates.is_empty() && wanted.include_properties;
        let filters = is_known.then(|| wanted.range_filters.for_track(extensions));
        match filters.flatten() {
            Some(filters) => settings.range_filters = filters,
            None => settings.has_unknown_filters = !wanted.range_filters.is_empty(),
        }
        settings
    }
}
