//! Sets of locations, and the order in which a FETCH visits them.

use std::collections::BTreeMap;

use moqp::filter::SubscribeRange;
use moqp::parameter::GroupOrder;
use moqp::track::AbsoluteLocation;

/// The last location of a group, and of a track.
pub(crate) const fn end_of_group(group: u64) -> AbsoluteLocation {
    AbsoluteLocation::new(group, u64::MAX)
}

pub(crate) const END: AbsoluteLocation = end_of_group(u64::MAX);

/// The one behind it. `None`: it is the last one of all.
pub(crate) fn next(location: AbsoluteLocation) -> Option<AbsoluteLocation> {
    match location.object.checked_add(1) {
        Some(object) => Some(AbsoluteLocation::new(location.group, object)),
        None => Some(AbsoluteLocation::new(location.group.checked_add(1)?, 0)),
    }
}

pub(crate) fn previous(location: AbsoluteLocation) -> Option<AbsoluteLocation> {
    match location.object.checked_sub(1) {
        Some(object) => Some(AbsoluteLocation::new(location.group, object)),
        None => Some(end_of_group(location.group.checked_sub(1)?)),
    }
}

pub(crate) fn range(start: AbsoluteLocation, end: AbsoluteLocation) -> SubscribeRange {
    let mut range = SubscribeRange::EVERYTHING;
    range.start = start;
    range.end = end;
    range
}

/// Locations, as ranges that neither overlap nor touch.
#[derive(Debug, Default)]
pub(crate) struct LocationRanges {
    /// From the first to the last location of each.
    ranges: BTreeMap<AbsoluteLocation, AbsoluteLocation>,
}

impl LocationRanges {
    /// Nothing happens if the end is before the start.
    pub(crate) fn insert(&mut self, mut start: AbsoluteLocation, mut end: AbsoluteLocation) {
        if start > end {
            return;
        }
        if let Some((before, before_end)) = self.ranges.range(..=start).next_back()
            && next(*before_end).is_none_or(|next| next >= start)
        {
            start = *before;
            end = end.max(*before_end);
        }
        let reach = next(end).unwrap_or(end);
        while let Some((inside, inside_end)) = self.ranges.range(start..=reach).next() {
            end = end.max(*inside_end);
            let inside = *inside;
            self.ranges.remove(&inside);
        }
        self.ranges.insert(start, end);
    }

    /// The range that has this location.
    pub(crate) fn find(&self, location: AbsoluteLocation) -> Option<SubscribeRange> {
        let (start, end) = self.ranges.range(..=location).next_back()?;
        (location <= *end).then(|| range(*start, *end))
    }

    /// Where the next range begins behind this location.
    pub(crate) fn next_start(&self, location: AbsoluteLocation) -> Option<AbsoluteLocation> {
        let mut ranges = self.ranges.range(location..);
        let first = ranges.next().map(|(start, _)| *start)?;
        if first > location {
            return Some(first);
        }
        ranges.next().map(|(start, _)| *start)
    }

    /// The last location in the set that is before this one.
    pub(crate) fn last_before(&self, location: AbsoluteLocation) -> Option<AbsoluteLocation> {
        let (_, end) = self.ranges.range(..location).next_back()?;
        Some((*end).min(previous(location)?))
    }

    pub(crate) fn len(&self) -> usize {
        self.ranges.len()
    }

    pub(crate) fn remove_first(&mut self) {
        self.ranges.pop_first();
    }
}

/// Where a FETCH is: which locations it has passed, in its order, and what is left.
///
/// Groups come in the order of the FETCH, but the objects of a group always grow.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct FetchCursor {
    range: SubscribeRange,
    order: GroupOrder,
    /// `None`: at the end.
    next: Option<AbsoluteLocation>,
}

impl FetchCursor {
    pub(crate) fn new(range: SubscribeRange, order: GroupOrder) -> Self {
        let next = (range.start <= range.end).then(|| first_in(range, order));
        Self { range, order, next }
    }

    pub(crate) fn next(&self) -> Option<AbsoluteLocation> {
        self.next
    }

    pub(crate) fn order(&self) -> GroupOrder {
        self.order
    }

    pub(crate) fn range(&self) -> SubscribeRange {
        self.range
    }

    /// What is left of the group that it is in.
    pub(crate) fn rest_of_group(&self) -> Option<SubscribeRange> {
        let start = self.next?;
        Some(range(start, self.range.end.min(end_of_group(start.group))))
    }

    /// Whether it still has to visit this one.
    pub(crate) fn is_ahead(&self, location: AbsoluteLocation) -> bool {
        self.range.contains(location)
            && self.next.is_some_and(|next| match self.order {
                GroupOrder::NewestFirst if location.group != next.group => {
                    location.group < next.group
                }
                _ => location >= next,
            })
    }

    /// What lies between here and `to`, or the end: what a response leaves out if this is the
    /// next object in it.
    pub(crate) fn gaps_before(&self, to: Option<AbsoluteLocation>) -> Vec<SubscribeRange> {
        let Some(at) = self.next else {
            return Vec::new();
        };
        let before = |location| previous(location).unwrap_or(at);
        let mut gaps = Vec::new();
        match (self.order, to) {
            (GroupOrder::NewestFirst, to) if to.is_none_or(|to| to.group != at.group) => {
                gaps.extend(self.rest_of_group());
                let head = to.map(|to| {
                    let start = AbsoluteLocation::new(to.group, 0).max(self.range.start);
                    range(start, if to > start { before(to) } else { start })
                });
                // The groups that are left out.
                let start = to.map_or(self.range.start, |to| {
                    next(end_of_group(to.group)).unwrap_or(END)
                });
                if let Some(group) = at.group.checked_sub(1) {
                    gaps.push(range(start, end_of_group(group)));
                }
                gaps.extend(
                    head.filter(|_| to.is_some_and(|to| to.object > 0 && to > self.range.start)),
                );
            }
            (_, Some(to)) if to > at => gaps.push(range(at, before(to))),
            (_, Some(_)) => {}
            (_, None) => gaps.push(range(at, self.range.end)),
        }
        gaps.retain(|gap| gap.start <= gap.end);
        gaps
    }

    /// Goes behind this location.
    pub(crate) fn pass(&mut self, location: AbsoluteLocation) {
        let behind = next(location).filter(|next| *next <= self.range.end);
        self.next = match self.order {
            GroupOrder::NewestFirst if behind.is_none_or(|next| next.group != location.group) => {
                self.group_below(location.group)
            }
            _ => behind,
        };
    }

    /// Goes behind all of these, which begin where the cursor is.
    pub(crate) fn pass_range(&mut self, passed: SubscribeRange) {
        match self.order {
            GroupOrder::NewestFirst => {
                let whole = |group| self.range.start.max(AbsoluteLocation::new(group, 0));
                let Some(at) = self.next else {
                    return;
                };
                // As far down as whole groups are in it.
                let lowest = match passed.start {
                    start if start <= whole(start.group) => start.group,
                    start => start.group.saturating_add(1),
                };
                if passed.end < self.range.end.min(end_of_group(at.group)) {
                    self.pass(passed.end);
                } else {
                    self.next = self.group_below(lowest.min(at.group));
                }
            }
            _ => self.pass(passed.end),
        }
    }

    fn group_below(&self, group: u64) -> Option<AbsoluteLocation> {
        let below = AbsoluteLocation::new(group.checked_sub(1)?, 0);
        (below.group >= self.range.start.group).then(|| below.max(self.range.start))
    }
}

/// The location that a FETCH of this range visits first.
pub(crate) fn first_in(range: SubscribeRange, order: GroupOrder) -> AbsoluteLocation {
    match order {
        GroupOrder::NewestFirst if range.start.group != range.end.group => {
            AbsoluteLocation::new(range.end.group, 0)
        }
        _ => range.start,
    }
}

/// The one that it visits last.
pub(crate) fn last_in(range: SubscribeRange, order: GroupOrder) -> AbsoluteLocation {
    match order {
        GroupOrder::NewestFirst if range.start.group != range.end.group => {
            end_of_group(range.start.group)
        }
        _ => range.end,
    }
}
