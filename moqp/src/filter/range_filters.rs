//! Range Filters (sections 3.3.2 and 8.6): which tracks and objects a subscriber wants, by the
//! numbers in their headers and properties. Draft 22 only.
//!
//! [`RangeFilter`] is one parameter of a message, and [`RangeFilters`] are all those that are in
//! effect.

use std::fmt;
use std::ops::RangeInclusive;

use bytes::{BufMut, Bytes, BytesMut};

use crate::error::ParseError;
use crate::object::ObjectHeader;
use crate::property;
use crate::property::Properties;
use crate::property::{Extensions, PropertyValue};
use crate::varint::{Cursor, write_varint};
use crate::{Error, MoQPublishError};

/// 10.4: of a track that does not say it.
pub(crate) const DEFAULT_PUBLISHER_PRIORITY: u8 = 128;

/// Which number a [`RangeFilter`] looks at.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[non_exhaustive]
pub enum RangeFilterType {
    /// The Subgroup ID of an object: SUBGROUP_FILTER.
    Subgroup,
    /// The Object ID: OBJECTID_FILTER.
    ObjectId,
    /// The Publisher Priority of an object: PRIORITY_FILTER.
    Priority,
    /// A property of an object: OBJECT_PROPERTY_FILTER.
    ObjectProperty,
    /// A property of a track: TRACK_PROPERTY_FILTER. Only for SUBSCRIBE_TRACKS.
    TrackProperty,
}

/// One Range Filter, as a parameter of a request.
///
/// It selects what has a number in one of its ranges. Filters with the same SetID belong together:
/// an object has to pass all of them. If there are several sets, it is enough to pass one of the
/// sets.
///
/// The peer limits how many ranges a request may have: see
/// [`Setup::max_filter_ranges`](crate::message::Setup::max_filter_ranges). So the constructors sort
/// the ranges, and join those that touch each other.
///
/// # Errors
///
/// Each constructor for a type of filter needs at least one range that is not empty, and fails
/// without. Those for a property also fail if its type is odd, because only properties with an even
/// type have a number.
///
/// # Examples
///
/// ```
/// use std::iter::once;
///
/// use moqp::Error;
/// use moqp::filter::RangeFilter;
/// use moqp::parameter::SubscribeParameters;
///
/// fn main() -> Result<(), Error> {
///     // The first object of each group, or, up to object 9, what is important.
///     let params = SubscribeParameters::default().with_range_filters(vec![
///         RangeFilter::object_id(0, once(0..=0))?,
///         RangeFilter::object_id(1, once(1..=9))?,
///         RangeFilter::priority(1, once(0..=100))?,
///     ]);
///     assert_eq!(params.range_filters.len(), 3);
///     Ok(())
/// }
/// ```
///
/// A single range is written as `std::iter::once(1..=2)`, because Clippy takes `[1..=2]` for a
/// mistake.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub struct RangeFilter {
    /// Which number the filter looks at.
    pub filter_type: RangeFilterType,
    /// The value of the parameter, encoded, without its length. If it is empty, there is no filter
    /// of this type.
    pub value: Bytes,
}

/// The constructors sort the ranges and join those that touch each other, because the peer
/// limits their number. Each filter needs at least one. For a single range, there is
/// `std::iter::once(1..=2)`: Clippy takes `[1..=2]` for a mistake.
impl RangeFilter {
    /// Creates a filter from an encoded value, which is not checked. The other constructors encode
    /// it themselves.
    pub fn new(filter_type: RangeFilterType, value: impl Into<Bytes>) -> Self {
        Self {
            filter_type,
            value: value.into(),
        }
    }

    /// Creates a filter that takes others away.
    ///
    /// In a REQUEST_UPDATE, it removes all filters of this type, whatever their SetID is. In
    /// [`FillParameters`](crate::parameter::FillParameters), it says that the fill does not take
    /// over those of the subscription.
    pub fn remove(filter_type: RangeFilterType) -> Self {
        Self::new(filter_type, Bytes::new())
    }

    /// Selects objects by their Subgroup ID. Objects that were sent as datagrams have none, so they
    /// never pass.
    pub fn subgroup(
        set_id: u8,
        ranges: impl IntoIterator<Item = RangeInclusive<u64>>,
    ) -> Result<Self, Error> {
        Self::encode(RangeFilterType::Subgroup, set_id, None, ranges)
    }

    /// Selects objects by their Object ID.
    pub fn object_id(
        set_id: u8,
        ranges: impl IntoIterator<Item = RangeInclusive<u64>>,
    ) -> Result<Self, Error> {
        Self::encode(RangeFilterType::ObjectId, set_id, None, ranges)
    }

    /// Selects objects by their Publisher Priority. If an object has none of its own, that of the
    /// track counts.
    pub fn priority(
        set_id: u8,
        ranges: impl IntoIterator<Item = RangeInclusive<u8>>,
    ) -> Result<Self, Error> {
        let ranges = ranges.into_iter();
        let ranges = ranges.map(|range| u64::from(*range.start())..=u64::from(*range.end()));
        Self::encode(RangeFilterType::Priority, set_id, None, ranges)
    }

    /// Selects objects by the value of a property. Objects without it do not pass.
    pub fn object_property(
        set_id: u8,
        property_type: u64,
        ranges: impl IntoIterator<Item = RangeInclusive<u64>>,
    ) -> Result<Self, Error> {
        let filter_type = RangeFilterType::ObjectProperty;
        Self::encode(filter_type, set_id, Some(property_type), ranges)
    }

    /// Selects tracks by the value of a property. The publisher does not offer tracks without it.
    ///
    /// Only for SUBSCRIBE_TRACKS and its updates.
    pub fn track_property(
        set_id: u8,
        property_type: u64,
        ranges: impl IntoIterator<Item = RangeInclusive<u64>>,
    ) -> Result<Self, Error> {
        let filter_type = RangeFilterType::TrackProperty;
        Self::encode(filter_type, set_id, Some(property_type), ranges)
    }

    fn encode(
        filter_type: RangeFilterType,
        set_id: u8,
        property_type: Option<u64>,
        ranges: impl IntoIterator<Item = RangeInclusive<u64>>,
    ) -> Result<Self, Error> {
        if property_type.is_some_and(|property_type| property_type % 2 == 1) {
            return Err(api_error(ODD_PROPERTY_TYPE));
        }
        let mut sorted: Vec<_> = ranges.into_iter().filter(|r| !r.is_empty()).collect();
        sorted.sort_unstable_by_key(|range| *range.start());
        let mut ranges: Vec<RangeInclusive<u64>> = Vec::new();
        for range in sorted {
            match ranges.last_mut() {
                Some(last) if *range.start() <= last.end().saturating_add(1) => {
                    *last = *last.start()..=*last.end().max(range.end());
                }
                _ => ranges.push(range),
            }
        }
        if ranges.is_empty() {
            // Without one, the value would be cut short, or select everything.
            return Err(api_error(NO_RANGE));
        }
        let mut value = BytesMut::new();
        value.put_u8(set_id);
        if let Some(property_type) = property_type {
            write_varint(&mut value, property_type);
        }
        let mut previous = 0;
        for range in &ranges {
            let (start, end) = (*range.start(), *range.end());
            write_varint(&mut value, start - previous);
            // Only the last one can end there. It is open-ended.
            if end != u64::MAX {
                write_varint(&mut value, end - start);
            }
            previous = end;
        }
        Ok(Self::new(filter_type, value))
    }
}

const NO_RANGE: &str = "a range filter without a range";
const ODD_PROPERTY_TYPE: &str = "a range filter for a property that is no number";

fn api_error(reason: &'static str) -> Error {
    MoQPublishError::ApiError(reason).into()
}

/// All Range Filters of a request, decoded. Without any, everything passes.
///
/// A session applies the filters of its requests on its own. This type is for whoever does it
/// without a session, like a relay that serves a SUBSCRIBE_TRACKS.
///
/// # Examples
///
/// ```
/// use std::iter::once;
///
/// use moqp::Error;
/// use moqp::filter::{RangeFilter, RangeFilters};
/// use moqp::object::ObjectHeader;
///
/// fn main() -> Result<(), Error> {
///     let filters = [RangeFilter::object_id(0, once(0..=4))?];
///     let filters = RangeFilters::try_from(&filters[..])?;
///     assert!(filters.passes_object(&ObjectHeader::new(9, 4), None));
///     assert!(!filters.passes_object(&ObjectHeader::new(9, 5), None));
///     Ok(())
/// }
/// ```
#[derive(Clone, Default, PartialEq, Eq)]
pub struct RangeFilters {
    /// In the order of their keys, so the sets are together.
    filters: Vec<(FilterKey, Vec<RangeInclusive<u64>>)>,
}

/// No two of them may be the same.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct FilterKey {
    set_id: u8,
    filter_type: RangeFilterType,
    property_type: Option<u64>,
}

impl fmt::Debug for RangeFilters {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let filters = self.filters.iter().map(|(key, ranges)| (key, ranges));
        f.debug_map().entries(filters).finish()
    }
}

impl TryFrom<&[RangeFilter]> for RangeFilters {
    type Error = Error;

    /// Decodes the filters of a request.
    ///
    /// Fails for what a peer would refuse with
    /// [`INVALID_FILTER`](crate::code::RequestErrorCode::INVALID_FILTER).
    fn try_from(filters: &[RangeFilter]) -> Result<Self, Error> {
        let mut found = Self::default();
        found.update(filters)?;
        Ok(found)
    }
}

impl RangeFilters {
    /// Returns `true` if there are no filters, so everything passes.
    pub fn is_empty(&self) -> bool {
        self.filters.is_empty()
    }

    /// Returns the number of ranges in all filters, which must not exceed
    /// [`Setup::max_filter_ranges`](crate::message::Setup::max_filter_ranges).
    pub fn range_count(&self) -> usize {
        self.filters.iter().map(|(_, ranges)| ranges.len()).sum()
    }

    /// Changes the filters as a REQUEST_UPDATE does.
    ///
    /// For each type that `filters` has, they replace all those that were there, in every set. The
    /// other types stay as they are.
    ///
    /// # Errors
    ///
    /// Fails for what a peer would refuse with
    /// [`INVALID_FILTER`](crate::code::RequestErrorCode::INVALID_FILTER). Nothing has changed then.
    pub fn update(&mut self, filters: &[RangeFilter]) -> Result<(), Error> {
        // The draft leaves open what "it" is that a parameter replaces or removes. One without a
        // value has no SetID, so it can only mean the whole type.
        self.try_update(filters).map_err(api_error)
    }

    /// If it fails, nothing has changed.
    pub(crate) fn try_update(&mut self, filters: &[RangeFilter]) -> Result<(), &'static str> {
        let is_replaced = |filter_type| filters.iter().any(|new| new.filter_type == filter_type);
        let old = self.filters.iter();
        let mut merged: Vec<_> = old
            .filter(|(key, _)| !is_replaced(key.filter_type))
            .cloned()
            .collect();
        let mut removed = Vec::new();
        for filter in filters {
            if filter.value.is_empty() {
                removed.push(filter.filter_type);
            } else {
                merged.push(decode(filter)?);
            }
        }
        merged.sort_unstable_by_key(|(key, _)| *key);
        removed.sort_unstable();
        let has_twice = merged.windows(2).any(|pair| pair[0].0 == pair[1].0)
            || removed.windows(2).any(|pair| pair[0] == pair[1]);
        if has_twice {
            return Err("a range filter is there twice");
        }
        self.filters = merged;
        Ok(())
    }

    /// Returns `true` if an object passes.
    ///
    /// `default_priority` is that of its track, if it has one. Filters on the properties of the
    /// track do not count here: for them, there is [`for_track`](Self::for_track).
    pub fn passes_object(&self, header: &ObjectHeader, default_priority: Option<u8>) -> bool {
        let default_priority = default_priority.unwrap_or(DEFAULT_PUBLISHER_PRIORITY);
        self.may_pass_object(header, Some(default_priority))
    }

    /// The same if the properties of the track may be unknown, and `default_priority` with them.
    pub(crate) fn may_pass_object(
        &self,
        header: &ObjectHeader,
        default_priority: Option<u8>,
    ) -> bool {
        self.filters.is_empty()
            || self.sets().any(|set| {
                set.iter()
                    .all(|(key, ranges)| passes(key, ranges, header, default_priority))
            })
    }

    /// Returns the filters for the objects of one track, or `None` if the track itself does not
    /// pass.
    ///
    /// A set whose filters on the track do not let it pass selects none of its objects, so it is
    /// not in the result.
    pub fn for_track(&self, extensions: &Extensions) -> Option<Self> {
        if self.filters.is_empty() {
            return Some(Self::default());
        }
        let mut found = Self::default();
        let mut passes = false;
        let mut selects_all = false;
        for set in self.sets() {
            let is_for_track =
                |(key, _): &&(FilterKey, _)| key.filter_type == RangeFilterType::TrackProperty;
            let mut of_track = set.iter().filter(is_for_track);
            if !of_track.all(|(key, ranges)| has_property(extensions, key, ranges)) {
                continue;
            }
            passes = true;
            let of_objects = set.iter().filter(|filter| !is_for_track(filter));
            let before = found.filters.len();
            found.filters.extend(of_objects.cloned());
            selects_all |= found.filters.len() == before;
        }
        if selects_all {
            found = Self::default();
        }
        passes.then_some(found)
    }

    fn sets(&self) -> impl Iterator<Item = &[(FilterKey, Vec<RangeInclusive<u64>>)]> {
        self.filters.chunk_by(|a, b| a.0.set_id == b.0.set_id)
    }
}

fn contains(ranges: &[RangeInclusive<u64>], value: u64) -> bool {
    ranges.iter().any(|range| range.contains(&value))
}

fn passes(
    key: &FilterKey,
    ranges: &[RangeInclusive<u64>],
    header: &ObjectHeader,
    default_priority: Option<u8>,
) -> bool {
    match key.filter_type {
        RangeFilterType::Subgroup => header.subgroup.is_some_and(|id| contains(ranges, id)),
        RangeFilterType::ObjectId => contains(ranges, header.id),
        RangeFilterType::Priority => {
            let priority = header.priority.or(default_priority);
            priority.is_none_or(|priority| contains(ranges, priority.into()))
        }
        RangeFilterType::ObjectProperty => has_property(&header.extensions, key, ranges),
        RangeFilterType::TrackProperty => true,
    }
}

/// A property may be there several times, also inside IMMUTABLE_PROPERTIES (10.7). One value
/// that is in a range is enough.
fn has_property(extensions: &Extensions, key: &FilterKey, ranges: &[RangeInclusive<u64>]) -> bool {
    let matches = |found: u64, value: &PropertyValue| {
        Some(found) == key.property_type
            && matches!(value, PropertyValue::Integer(value) if contains(ranges, *value))
    };
    let properties = Properties::new(extensions.clone()).flatten();
    properties.into_iter().any(|(found, value)| match value {
        PropertyValue::Bytes(inner) if found == property::IMMUTABLE_PROPERTIES => {
            let mut inner = Properties::new(inner).flatten();
            inner.any(|(found, value)| matches(found, &value))
        }
        value => matches(found, &value),
    })
}

/// The reason is for INVALID_FILTER.
fn decode(filter: &RangeFilter) -> Result<(FilterKey, Vec<RangeInclusive<u64>>), &'static str> {
    let too_short = |_: ParseError| "a range filter is cut short";
    let filter_type = filter.filter_type;
    let has_property_type = matches!(
        filter_type,
        RangeFilterType::ObjectProperty | RangeFilterType::TrackProperty
    );
    let mut cursor = Cursor::new(&filter.value);
    let set_id = cursor.u8().map_err(too_short)?;
    let mut property_type = None;
    if has_property_type {
        let key = cursor.varint().map_err(too_short)?;
        if key % 2 == 1 {
            return Err(ODD_PROPERTY_TYPE);
        }
        property_type = Some(key);
    }
    let too_large = "a range is over 2^64 - 1";
    let mut ranges = Vec::new();
    let mut previous = 0u64;
    while !cursor.is_empty() {
        let delta = cursor.varint().map_err(too_short)?;
        let start = previous.checked_add(delta).ok_or(too_large)?;
        // The last one may have no end.
        let mut end = None;
        if !cursor.is_empty() {
            let delta = cursor.varint().map_err(too_short)?;
            end = Some(start.checked_add(delta).ok_or(too_large)?);
        }
        previous = end.unwrap_or(start);
        if filter_type == RangeFilterType::Priority && previous > u64::from(u8::MAX) {
            return Err("a priority over 255");
        }
        ranges.push(start..=end.unwrap_or(u64::MAX));
    }
    if ranges.is_empty() {
        return Err(NO_RANGE);
    }
    let key = FilterKey {
        set_id,
        filter_type,
        property_type,
    };
    Ok((key, ranges))
}
