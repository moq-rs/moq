//! What a relay remembers of the tracks that go through it (section 7.1).

use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::time::{Duration, Instant};

use bytes::Bytes;
use moqp::filter::SubscribeRange;
use moqp::object::{DataStreamId, ObjectHeader, ObjectStatus, TrackItem};
use moqp::parameter::GroupOrder;
use moqp::property::{Extensions, Properties, PropertyValue, TrackProperties};
use moqp::track::{AbsoluteLocation, FullTrackName};
use moqp::{MoQPublishError, property};

use crate::location_ranges::{
    END, FetchCursor, LocationRanges, end_of_group, next, previous, range,
};

/// What an object takes at least, so that empty ones count as well.
const OBJECT_BYTES: usize = 256;
/// Of a track. If there are more, the oldest ones are forgotten.
const MAX_RANGES: usize = 1024;
/// Where neither the publisher nor the track says something else (9.20.7).
const DEFAULT_PRIORITY: u8 = 128;

/// How much a [`MoQCache`] keeps.
///
/// Whatever is above a limit is thrown away, beginning with what was not used for the longest time.
/// If a limit is zero, the relay has no cache, as without these settings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct CacheSettings {
    /// How many tracks to keep. The default is 100.
    pub max_cached_tracks: usize,
    /// How many groups of each track to keep. The default is 3.
    pub max_cached_groups_per_track: usize,
    /// How many bytes to keep of all tracks together, with the objects that are still arriving. The
    /// default is 16 MiB.
    ///
    /// Each object counts with its payload, its properties, and 256 bytes more. An object that does
    /// not fit goes to the subscribers all the same.
    ///
    /// Not in this number: the buffer of an object that is still arriving, which can be twice as large as
    /// what has come of it. And what the cache knows besides objects: about 2 KiB for each group, and for
    /// each track its name, its properties, and up to 2,048 ranges of objects that do not exist, with 32
    /// bytes each.
    pub max_cached_bytes: usize,
}

impl Default for CacheSettings {
    fn default() -> Self {
        Self {
            max_cached_tracks: 100,
            max_cached_groups_per_track: 3,
            max_cached_bytes: 16 << 20,
        }
    }
}

impl CacheSettings {
    /// Sets [`max_cached_tracks`](Self::max_cached_tracks).
    #[must_use]
    pub fn with_max_cached_tracks(mut self, max_cached_tracks: usize) -> Self {
        self.max_cached_tracks = max_cached_tracks;
        self
    }

    /// Sets [`max_cached_groups_per_track`](Self::max_cached_groups_per_track).
    #[must_use]
    pub fn with_max_cached_groups_per_track(mut self, max_cached_groups_per_track: usize) -> Self {
        self.max_cached_groups_per_track = max_cached_groups_per_track;
        self
    }

    /// Sets [`max_cached_bytes`](Self::max_cached_bytes).
    #[must_use]
    pub fn with_max_cached_bytes(mut self, max_cached_bytes: usize) -> Self {
        self.max_cached_bytes = max_cached_bytes;
        self
    }

    /// Whether there is room for anything.
    pub(crate) fn is_on(&self) -> bool {
        self.max_cached_tracks > 0
            && self.max_cached_groups_per_track > 0
            && self.max_cached_bytes > 0
    }
}

/// An object in a [`MoQCache`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct CachedObject {
    /// The header of the object.
    pub header: ObjectHeader,
    /// The whole payload.
    pub payload: Bytes,
    /// When the object has begun to arrive.
    pub at: Instant,
}

/// What there is for a FETCH at the place where it is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum CacheStep {
    Object(CachedObject),
    /// The next object is arriving right now.
    InProgress,
    /// Somebody else has to tell about all of these.
    Unknown(SubscribeRange),
    End,
}

/// What to do with an object of the subscription.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Verdict {
    Forward,
    /// It is known that it does not exist, so nobody gets it, and no payload of it (7.1).
    Skip,
}

/// Who writes an object that comes in pieces.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Writer {
    /// The subscription, of which a track has one.
    Live(DataStreamId),
    Fetch(u64),
}

/// The objects of many tracks, each one complete, and what is known to be missing.
///
/// The [`MoQRelay`](crate::MoQRelay) fills it from its subscriptions and FETCHes, and answers from
/// it. From outside it can be looked at, with [`MoQRelay::cache`](crate::MoQRelay::cache).
///
/// It also finds tracks that are malformed (section 12.1), as far as it remembers them. The relay
/// then ends such a track.
#[derive(Debug)]
pub struct MoQCache {
    settings: CacheSettings,
    names: HashMap<FullTrackName, u64>,
    tracks: BTreeMap<u64, Track>,
    /// The groups, by when they were used last.
    used: BTreeMap<u64, (u64, u64)>,
    /// Of all objects.
    bytes: usize,
    /// Of those that are not complete.
    partial_bytes: usize,
    /// For tracks and for uses.
    next_id: u64,
}

#[derive(Debug, Default)]
struct Track {
    extensions: Extensions,
    properties: TrackProperties,
    groups: BTreeMap<u64, Group>,
    /// Said by the publisher. An object in there makes the track malformed.
    stated_missing: LocationRanges,
    /// Found with a FETCH. An object may still come late.
    found_missing: LocationRanges,
    largest: Option<AbsoluteLocation>,

    writers: BTreeMap<Writer, Stream>,
    /// Which objects the subscription is about to complete.
    in_progress: BTreeSet<AbsoluteLocation>,
    used: u64,
}

#[derive(Debug, Default)]
struct Group {
    objects: BTreeMap<u64, CachedObject>,
    subgroups: BTreeMap<u64, Subgroup>,
    /// What its objects say about the groups before it.
    prior_group_gap: Option<u64>,
    bytes: usize,
    used: u64,
}

#[derive(Debug)]
struct Subgroup {
    priority: u8,
    largest: u64,
    /// With this object, it is complete.
    last: Option<u64>,
}

#[derive(Debug, Default)]
struct Stream {
    contains_last_in_group: bool,
    /// The group, the subgroup and the last object.
    position: Option<(u64, u64, u64)>,
    object: Option<Partial>,
}

#[derive(Debug)]
struct Partial {
    header: ObjectHeader,
    at: Instant,
    missing: u64,
    /// All pieces in one buffer. They may be tiny, so each of them alone could take much more than
    /// its bytes.
    payload: Vec<u8>,
    bytes: usize,
}

impl Partial {
    /// The publisher has only promised the rest. So there is never room for more than twice of what has
    /// come, and in the end there is exactly enough.
    fn push(&mut self, piece: &[u8]) {
        self.missing = self.missing.saturating_sub(piece.len() as u64);
        self.bytes += piece.len();
        let len = self.payload.len() + piece.len();
        if self.payload.capacity() < len {
            let missing = usize::try_from(self.missing).unwrap_or(usize::MAX);
            self.payload.reserve_exact(piece.len() + missing.min(len));
        }
        self.payload.extend_from_slice(piece);
    }
}

fn malformed(reason: &'static str) -> MoQPublishError {
    MoQPublishError::MalformedTrack(reason)
}

fn location_of(header: &ObjectHeader) -> AbsoluteLocation {
    AbsoluteLocation::new(header.group, header.id)
}

/// PRIOR_GROUP_ID_GAP and PRIOR_OBJECT_ID_GAP (10.8, 10.9). Those that relays must not change
/// are nested.
fn gaps_of(extensions: &Extensions) -> Result<(Option<u64>, Option<u64>), MoQPublishError> {
    fn set(gap: &mut Option<u64>, value: u64) -> Result<(), MoQPublishError> {
        if gap.replace(value).is_some() {
            return Err(malformed("an object has the same gap twice"));
        }
        Ok(())
    }
    fn read(
        extensions: Extensions,
        gaps: &mut (Option<u64>, Option<u64>),
    ) -> Result<Option<Bytes>, MoQPublishError> {
        let mut immutable = None;
        for (key, value) in Properties::new(extensions).map_while(Result::ok) {
            match (key, value) {
                (property::PRIOR_GROUP_ID_GAP, PropertyValue::Integer(gap)) => {
                    set(&mut gaps.0, gap)?;
                }
                (property::PRIOR_OBJECT_ID_GAP, PropertyValue::Integer(gap)) => {
                    set(&mut gaps.1, gap)?;
                }
                (property::IMMUTABLE_PROPERTIES, PropertyValue::Bytes(nested)) => {
                    immutable = Some(nested);
                }
                _ => {}
            }
        }
        Ok(immutable)
    }
    let mut gaps = (None, None);
    if !extensions.is_empty()
        && let Some(immutable) = read(extensions.clone(), &mut gaps)?
    {
        read(immutable, &mut gaps)?;
    }
    Ok(gaps)
}

/// Without the rest of the packets that it has come in, which would stay as well.
fn compact(bytes: &Bytes) -> Bytes {
    Bytes::copy_from_slice(bytes)
}

// ---------------------------------------------------------------------------
// One track

impl Track {
    fn priority_of(&self, header: &ObjectHeader) -> u8 {
        let default = self.properties.default_publisher_priority;
        header.priority.or(default).unwrap_or(DEFAULT_PRIORITY)
    }

    fn is_expired(&self, object: &CachedObject, now: Instant) -> bool {
        let max = self.properties.max_cache_duration;
        max.is_some_and(|max| now.saturating_duration_since(object.at) >= max)
    }

    fn missing(&self, location: AbsoluteLocation) -> Option<SubscribeRange> {
        let stated = self.stated_missing.find(location);
        stated.or_else(|| self.found_missing.find(location))
    }

    /// The publisher says that these do not exist.
    fn state_missing(
        &mut self,
        start: AbsoluteLocation,
        end: AbsoluteLocation,
    ) -> Result<(), MoQPublishError> {
        if start > end {
            return Ok(());
        }
        let mut groups = self.groups.range(start.group..=end.group);
        let has_object = groups.any(|(id, group)| {
            let first = if *id == start.group { start.object } else { 0 };
            let last = if *id == end.group {
                end.object
            } else {
                u64::MAX
            };
            first <= last && group.objects.range(first..=last).next().is_some()
        });
        if has_object || self.in_progress.range(start..=end).next().is_some() {
            return Err(malformed("an object is said not to exist"));
        }
        self.stated_missing.insert(start, end);
        while self.stated_missing.len() > MAX_RANGES {
            self.stated_missing.remove_first();
        }
        Ok(())
    }

    /// Checks an object against all that is known, and remembers what it says.
    fn check(&mut self, header: &ObjectHeader) -> Result<Verdict, MoQPublishError> {
        let location = location_of(header);
        let (group, id) = (header.group, header.id);
        match header.status {
            ObjectStatus::EndOfTrack => {
                self.state_missing(location, END)?;
                return Ok(Verdict::Forward);
            }
            ObjectStatus::EndOfGroup => {
                self.state_missing(location, end_of_group(group))?;
                return Ok(Verdict::Forward);
            }
            _ => {}
        }
        if self.stated_missing.find(location).is_some() {
            return Err(malformed("an object that does not exist"));
        }
        let (group_gap, object_gap) = gaps_of(&header.extensions)?;
        if let Some(gap) = object_gap {
            let first = id.checked_sub(gap);
            let first = first.ok_or(malformed("the gap is larger than the Object ID"))?;
            if gap > 0 {
                let start = AbsoluteLocation::new(group, first);
                self.state_missing(start, AbsoluteLocation::new(group, id - 1))?;
            }
        }
        if let Some(gap) = group_gap {
            let first = group.checked_sub(gap);
            let first = first.ok_or(malformed("the gap is larger than the Group ID"))?;
            let known = self.groups.get(&group).and_then(|g| g.prior_group_gap);
            if known.is_some_and(|known| known != gap) {
                return Err(malformed("a group has two gaps in front of it"));
            }
            if gap > 0 {
                self.state_missing(AbsoluteLocation::new(first, 0), end_of_group(group - 1))?;
            }
        }
        if self.found_missing.find(location).is_some() {
            return Ok(Verdict::Skip);
        }
        let priority = self.priority_of(header);
        let Some(known) = self.groups.get_mut(&group) else {
            return Ok(Verdict::Forward);
        };
        known.prior_group_gap = known.prior_group_gap.or(group_gap);
        if let Some(subgroup) = header.subgroup.and_then(|id| known.subgroups.get(&id)) {
            if subgroup.priority != priority {
                return Err(malformed("a subgroup has two priorities"));
            }
            if subgroup.last.is_some_and(|last| last < id) {
                return Err(malformed("an object behind the end of its subgroup"));
            }
        }
        if let Some(object) = known.objects.get(&id) {
            let cached = &object.header;
            if cached.subgroup != header.subgroup {
                return Err(malformed("an object is in two subgroups"));
            }
            let cached = cached.clone();
            if self.priority_of(&cached) != priority {
                return Err(malformed("an object has two priorities"));
            }
        }
        Ok(Verdict::Forward)
    }

    /// The first thing that is known behind this location.
    fn next_known(&self, location: AbsoluteLocation) -> Option<AbsoluteLocation> {
        let same = self.groups.get(&location.group);
        let ids = same.zip(location.object.checked_add(1));
        let same = ids.and_then(|(group, id)| {
            let (id, _) = group.objects.range(id..).next()?;
            Some(AbsoluteLocation::new(location.group, *id))
        });
        let later = || {
            let from = location.group.checked_add(1)?;
            let mut groups = self.groups.range(from..);
            groups.find_map(|(id, group)| {
                let (object, _) = group.objects.first_key_value()?;
                Some(AbsoluteLocation::new(*id, *object))
            })
        };
        let behind = next(location);
        [
            same.or_else(later),
            self.stated_missing.next_start(location),
            self.found_missing.next_start(location),
            behind.and_then(|behind| self.in_progress.range(behind..).next().copied()),
        ]
        .into_iter()
        .flatten()
        .min()
    }

    /// The last group before this one of which anything is known.
    fn known_group_before(&self, group: u64) -> Option<u64> {
        let start = AbsoluteLocation::new(group, 0);
        let mut groups = self.groups.range(..group).rev();
        [
            groups
                .find(|(_, g)| !g.objects.is_empty())
                .map(|(id, _)| *id),
            self.stated_missing.last_before(start).map(|end| end.group),
            self.found_missing.last_before(start).map(|end| end.group),
            self.in_progress
                .range(..start)
                .next_back()
                .map(|at| at.group),
        ]
        .into_iter()
        .flatten()
        .max()
    }
}

// ---------------------------------------------------------------------------
// The cache

impl MoQCache {
    /// Creates an empty cache.
    pub fn new(settings: CacheSettings) -> Self {
        Self {
            settings,
            names: HashMap::new(),
            tracks: BTreeMap::new(),
            used: BTreeMap::new(),
            bytes: 0,
            partial_bytes: 0,
            next_id: 0,
        }
    }

    /// Returns the size of all objects, with those that are still arriving.
    pub fn cached_bytes(&self) -> usize {
        self.bytes + self.partial_bytes
    }

    /// Returns the number of tracks of which it knows anything.
    pub fn num_cached_tracks(&self) -> usize {
        self.tracks.len()
    }

    /// Forgets a track.
    pub fn remove_track(&mut self, full_track_name: &FullTrackName) {
        if let Some(key) = self.names.remove(full_track_name)
            && let Some(track) = self.tracks.remove(&key)
        {
            for group in track.groups.values() {
                self.bytes -= group.bytes;
                self.used.remove(&group.used);
            }
            for partial in track.writers.values().filter_map(|w| w.object.as_ref()) {
                self.partial_bytes -= partial.bytes;
            }
        }
    }

    /// Forgets everything.
    pub fn clear(&mut self) {
        *self = Self::new(self.settings);
    }

    /// Returns an object if it is there, complete, and not too old.
    pub fn get(
        &self,
        full_track_name: &FullTrackName,
        location: AbsoluteLocation,
        now: Instant,
    ) -> Option<&CachedObject> {
        let track = self.tracks.get(self.names.get(full_track_name)?)?;
        let object = track
            .groups
            .get(&location.group)?
            .objects
            .get(&location.object)?;
        (!track.is_expired(object, now)).then_some(object)
    }

    fn track(&self, full_track_name: &FullTrackName) -> Option<&Track> {
        self.tracks.get(self.names.get(full_track_name)?)
    }

    /// The largest object that it has had. `None`: it knows nothing.
    pub(crate) fn largest(&self, full_track_name: &FullTrackName) -> Option<AbsoluteLocation> {
        self.track(full_track_name)?.largest
    }

    pub(crate) fn extensions(&self, full_track_name: &FullTrackName) -> Extensions {
        let track = self.track(full_track_name);
        track
            .map(|track| track.extensions.clone())
            .unwrap_or_default()
    }

    /// Whether nothing exists behind this location.
    pub(crate) fn is_end_of_track(
        &self,
        full_track_name: &FullTrackName,
        location: AbsoluteLocation,
    ) -> bool {
        let missing = |track: &Track| track.missing(next(location)?);
        let track = self.track(full_track_name);
        track
            .and_then(missing)
            .is_some_and(|range| range.end == END)
    }

    fn next_id(&mut self) -> u64 {
        self.next_id += 1;
        self.next_id
    }

    /// The key of the track, which is there from now on.
    fn open(&mut self, full_track_name: &FullTrackName) -> u64 {
        let used = self.next_id();
        if let Some(key) = self.names.get(full_track_name) {
            if let Some(track) = self.tracks.get_mut(key) {
                track.used = used;
            }
            return *key;
        }
        while self.tracks.len() >= self.settings.max_cached_tracks {
            let oldest = self.tracks.iter().min_by_key(|(_, track)| track.used);
            let Some(oldest) = oldest.map(|(key, _)| *key) else {
                break;
            };
            let names = self.names.iter();
            let name = names
                .filter(|(_, key)| **key == oldest)
                .map(|(name, _)| name.clone());
            for name in name.collect::<Vec<_>>() {
                self.remove_track(&name);
            }
        }
        let track = Track {
            used,
            ..Track::default()
        };
        self.names.insert(full_track_name.clone(), used);
        self.tracks.insert(used, track);
        used
    }

    /// The properties of the track, from whoever has just told us. Without this, nothing expires.
    pub(crate) fn set_extensions(&mut self, full_track_name: &FullTrackName, new: &Extensions) {
        let key = self.open(full_track_name);
        if let Some(track) = self.tracks.get_mut(&key)
            && track.extensions != *new
        {
            track.extensions = new.clone();
            // The session has checked them already.
            track.properties = TrackProperties::try_from(new).unwrap_or_default();
        }
    }

    // --- Reading

    /// What comes next for a FETCH. Skips what does not exist.
    pub(crate) fn read(
        &mut self,
        full_track_name: &FullTrackName,
        cursor: &mut FetchCursor,
        now: Instant,
    ) -> CacheStep {
        let key = self.names.get(full_track_name).copied();
        loop {
            let (Some(at), Some(rest)) = (cursor.next(), cursor.rest_of_group()) else {
                return CacheStep::End;
            };
            let track = key.and_then(|key| Some((key, self.tracks.get(&key)?)));
            let Some((key, track)) = track else {
                return CacheStep::Unknown(unknown_from(cursor, at, None, None));
            };
            if track.in_progress.contains(&at) {
                return CacheStep::InProgress;
            }
            let group = track.groups.get(&at.group);
            if let Some(object) = group.and_then(|group| group.objects.get(&at.object)) {
                if track.is_expired(object, now) {
                    self.remove_object(key, at);
                    continue;
                }
                let object = object.clone();
                self.touch(key, at.group);
                return CacheStep::Object(object);
            }
            if let Some(missing) = track.missing(at) {
                cursor.pass_range(missing);
                continue;
            }
            // An object that is too old does not count.
            let mut known = track.next_known(at);
            while let Some(location) = known
                && let Some(object) = track
                    .groups
                    .get(&location.group)
                    .and_then(|group| group.objects.get(&location.object))
                && track.is_expired(object, now)
            {
                known = track.next_known(location);
            }
            let below = (known.is_none_or(|known| known > rest.end))
                .then(|| track.known_group_before(at.group))
                .flatten();
            return CacheStep::Unknown(unknown_from(cursor, at, known, below));
        }
    }

    fn touch(&mut self, key: u64, group: u64) {
        let used = self.next_id();
        if let Some(track) = self.tracks.get_mut(&key) {
            track.used = used;
            if let Some(entry) = track.groups.get_mut(&group) {
                self.used.remove(&entry.used);
                entry.used = used;
                self.used.insert(used, (key, group));
            }
        }
    }

    fn remove_object(&mut self, key: u64, location: AbsoluteLocation) {
        let track = self.tracks.get_mut(&key);
        if let Some(group) = track.and_then(|track| track.groups.get_mut(&location.group))
            && let Some(object) = group.objects.remove(&location.object)
        {
            let bytes = bytes_of(&object);
            group.bytes -= bytes;
            self.bytes -= bytes;
        }
    }

    // --- Making room

    fn remove_group(&mut self, key: u64, group: u64) {
        if let Some(track) = self.tracks.get_mut(&key)
            && let Some(removed) = track.groups.remove(&group)
        {
            self.bytes -= removed.bytes;
            self.used.remove(&removed.used);
        }
    }

    /// Whether there is room for so much more. Groups that were not used for a long time make it,
    /// but only if that is enough.
    fn reserve(&mut self, bytes: usize) -> bool {
        let max = self.settings.max_cached_bytes;
        if self.partial_bytes.saturating_add(bytes) > max {
            return false;
        }
        while self.cached_bytes() + bytes > max
            && let Some((_, (key, group))) = self.used.first_key_value()
        {
            self.remove_group(*key, *group);
        }
        true
    }

    /// The group is there from now on, and used last.
    fn open_group(&mut self, key: u64, id: u64) {
        let used = self.next_id();
        let Some(track) = self.tracks.get_mut(&key) else {
            return;
        };
        if let Entry::Vacant(entry) = track.groups.entry(id) {
            entry.insert(Group {
                used,
                ..Group::default()
            });
            self.used.insert(used, (key, id));
            if track.groups.len() > self.settings.max_cached_groups_per_track {
                let oldest = track.groups.iter().min_by_key(|(_, group)| group.used);
                if let Some(oldest) = oldest.map(|(id, _)| *id) {
                    self.remove_group(key, oldest);
                }
            }
        }
        self.touch(key, id);
    }

    // --- Writing

    /// One item of the subscription. An error: the track is malformed.
    pub(crate) fn write_live(
        &mut self,
        full_track_name: &FullTrackName,
        item: &TrackItem,
        now: Instant,
    ) -> Result<Verdict, MoQPublishError> {
        let key = self.open(full_track_name);
        match item {
            TrackItem::BeginSubgroup {
                data_stream_id,
                options,
                ..
            } => {
                let stream = Stream {
                    contains_last_in_group: options.contains_last_in_group,
                    ..Stream::default()
                };
                if let Some(track) = self.tracks.get_mut(&key) {
                    track.writers.insert(Writer::Live(*data_stream_id), stream);
                }
            }
            TrackItem::BeginObject {
                data_stream_id,
                header,
                length,
                at,
            } => {
                let writer = Writer::Live(*data_stream_id);
                return self.begin_object(key, writer, header, *length, *at, now);
            }
            TrackItem::ObjectPayload {
                data_stream_id,
                payload,
            } => self.write_payload(key, Writer::Live(*data_stream_id), payload, now)?,
            TrackItem::EndOfSubgroup { data_stream_id } => {
                self.end_subgroup(key, Writer::Live(*data_stream_id))?;
            }
            TrackItem::Reset { data_stream_id, .. } => {
                self.drop_writer(key, Writer::Live(*data_stream_id));
            }
            TrackItem::Datagram {
                header,
                payload,
                last_in_group,
                at,
            } => {
                let track = self.tracks.get_mut(&key);
                let verdict = track.map_or(Ok(Verdict::Forward), |track| track.check(header))?;
                if verdict == Verdict::Forward {
                    self.complete(key, header, compact(payload), *at, now)?;
                }
                if *last_in_group && let Some(track) = self.tracks.get_mut(&key) {
                    state_end_of_group(track, header.group, header.id)?;
                }
                return Ok(verdict);
            }
            TrackItem::PublishDone(_) => self.end_live(full_track_name),
            _ => {}
        }
        Ok(Verdict::Forward)
    }

    /// The subscription has ended, or another one takes its place.
    pub(crate) fn end_live(&mut self, full_track_name: &FullTrackName) {
        let Some(key) = self.names.get(full_track_name).copied() else {
            return;
        };
        let writers = self.tracks.get(&key).into_iter();
        let writers = writers.flat_map(|track| track.writers.keys().copied());
        let live = writers.filter(|writer| matches!(writer, Writer::Live(_)));
        for writer in live.collect::<Vec<_>>() {
            self.drop_writer(key, writer);
        }
    }

    /// An object from the response to a FETCH, of which we name each one, or a piece of it.
    pub(crate) fn write_fetched(
        &mut self,
        full_track_name: &FullTrackName,
        fetch: u64,
        item: &TrackItem,
        now: Instant,
    ) -> Result<(), MoQPublishError> {
        let key = self.open(full_track_name);
        let writer = Writer::Fetch(fetch);
        match item {
            TrackItem::BeginObject {
                header, length, at, ..
            } => {
                let track = self.tracks.get_mut(&key);
                track.map(|track| track.writers.entry(writer).or_default());
                self.begin_object(key, writer, header, *length, *at, now)?;
            }
            TrackItem::ObjectPayload { payload, .. } => {
                self.write_payload(key, writer, payload, now)?;
            }
            _ => self.drop_writer(key, writer),
        }
        Ok(())
    }

    pub(crate) fn end_fetched(&mut self, full_track_name: &FullTrackName, fetch: u64) {
        if let Some(key) = self.names.get(full_track_name) {
            self.drop_writer(*key, Writer::Fetch(fetch));
        }
    }

    /// A FETCH has shown that there is nothing. What we have and what is just coming is there all
    /// the same.
    pub(crate) fn found_missing(&mut self, full_track_name: &FullTrackName, range: SubscribeRange) {
        let key = self.open(full_track_name);
        let Some(track) = self.tracks.get_mut(&key) else {
            return;
        };
        let mut start = Some(range.start);
        while let Some(from) = start
            && from <= range.end
        {
            let group = track.groups.get(&from.group);
            let is_there = group.is_some_and(|group| group.objects.contains_key(&from.object))
                || track.in_progress.contains(&from);
            if is_there {
                start = next(from);
                continue;
            }
            let known = track.next_known(from).filter(|known| *known <= range.end);
            let end = known.and_then(previous).unwrap_or(range.end);
            track.found_missing.insert(from, end);
            start = known;
        }
        while track.found_missing.len() > MAX_RANGES {
            track.found_missing.remove_first();
        }
    }

    fn begin_object(
        &mut self,
        key: u64,
        writer: Writer,
        header: &ObjectHeader,
        length: u64,
        at: Instant,
        now: Instant,
    ) -> Result<Verdict, MoQPublishError> {
        let Some(track) = self.tracks.get_mut(&key) else {
            return Ok(Verdict::Forward);
        };
        let verdict = track.check(header)?;
        let Some(stream) = track.writers.get_mut(&writer) else {
            // It has begun before we knew the track.
            return Ok(verdict);
        };
        if let Some(subgroup) = header.subgroup {
            stream.position = Some((header.group, subgroup, header.id));
        }
        if verdict == Verdict::Skip {
            return Ok(verdict);
        }
        if length == 0 {
            self.complete(key, header, Bytes::new(), at, now)?;
            return Ok(verdict);
        }
        // Otherwise it could not stay. But its length is only a promise, which takes no room yet.
        let is_wanted = length <= (self.settings.max_cached_bytes / 2) as u64
            && track.properties.max_cache_duration != Some(Duration::ZERO);
        let bytes = OBJECT_BYTES + header.extensions.len();
        if !is_wanted || !self.reserve(bytes) {
            return Ok(verdict);
        }
        let track = self.tracks.get_mut(&key);
        if let Some(track) = track
            && let Some(stream) = track.writers.get_mut(&writer)
        {
            stream.object = Some(Partial {
                header: header.clone(),
                at,
                missing: length,
                payload: Vec::new(),
                bytes,
            });
            self.partial_bytes += bytes;
            if let Writer::Live(_) = writer {
                track.in_progress.insert(location_of(header));
            }
        }
        Ok(verdict)
    }

    fn write_payload(
        &mut self,
        key: u64,
        writer: Writer,
        payload: &Bytes,
        now: Instant,
    ) -> Result<(), MoQPublishError> {
        if self.partial(key, writer).is_none() {
            return Ok(());
        }
        if !self.reserve(payload.len()) {
            self.take_partial(key, writer);
            return Ok(());
        }
        let Some(partial) = self.partial(key, writer) else {
            return Ok(());
        };
        partial.push(payload);
        let is_complete = partial.missing == 0;
        self.partial_bytes += payload.len();
        if is_complete && let Some(partial) = self.take_partial(key, writer) {
            self.complete(
                key,
                &partial.header,
                partial.payload.into(),
                partial.at,
                now,
            )?;
        }
        Ok(())
    }

    fn partial(&mut self, key: u64, writer: Writer) -> Option<&mut Partial> {
        let track = self.tracks.get_mut(&key)?;
        track.writers.get_mut(&writer)?.object.as_mut()
    }

    fn take_partial(&mut self, key: u64, writer: Writer) -> Option<Partial> {
        let track = self.tracks.get_mut(&key)?;
        let partial = track.writers.get_mut(&writer)?.object.take()?;
        self.partial_bytes -= partial.bytes;
        if let Writer::Live(_) = writer {
            track.in_progress.remove(&location_of(&partial.header));
        }
        Some(partial)
    }

    fn drop_writer(&mut self, key: u64, writer: Writer) {
        self.take_partial(key, writer);
        if let Some(track) = self.tracks.get_mut(&key) {
            track.writers.remove(&writer);
        }
    }

    fn complete(
        &mut self,
        key: u64,
        header: &ObjectHeader,
        payload: Bytes,
        at: Instant,
        now: Instant,
    ) -> Result<(), MoQPublishError> {
        if header.status != ObjectStatus::Normal {
            return Ok(()); // `check` has noted what it says.
        }
        self.open_group(key, header.group);
        let Some(track) = self.tracks.get_mut(&key) else {
            return Ok(());
        };
        let location = location_of(header);
        track.largest = track.largest.max(Some(location));
        let priority = track.priority_of(header);
        let mut object = CachedObject {
            header: header.clone(),
            payload,
            at,
        };
        object.header.extensions = compact(&header.extensions);
        let is_expired = track.is_expired(&object, now);
        let known = track.groups.get(&header.group);
        let known = known.and_then(|group| group.objects.get(&header.id));
        if let Some(known) = known {
            if known.payload != object.payload {
                return Err(malformed("an object has two payloads"));
            }
            if !track.is_expired(known, now) {
                return Ok(());
            }
            self.remove_object(key, location);
        }
        let (group_gap, _) = gaps_of(&header.extensions)?;
        let bytes = bytes_of(&object);
        if is_expired || !self.reserve(bytes) {
            return Ok(());
        }
        // It may have been in the way.
        self.open_group(key, header.group);
        let Some(track) = self.tracks.get_mut(&key) else {
            return Ok(());
        };
        let Some(group) = track.groups.get_mut(&header.group) else {
            return Ok(());
        };
        group.prior_group_gap = group.prior_group_gap.or(group_gap);
        if let Some(id) = header.subgroup {
            let subgroup = group.subgroups.entry(id).or_insert(Subgroup {
                priority,
                largest: header.id,
                last: None,
            });
            subgroup.largest = subgroup.largest.max(header.id);
        }
        group.objects.insert(header.id, object);
        group.bytes += bytes;
        self.bytes += bytes;
        Ok(())
    }

    /// The stream has a FIN, so there are no more objects in its subgroup.
    fn end_subgroup(&mut self, key: u64, writer: Writer) -> Result<(), MoQPublishError> {
        let Some(track) = self.tracks.get_mut(&key) else {
            return Ok(());
        };
        let Some(stream) = track.writers.remove(&writer) else {
            return Ok(());
        };
        let Some((group, subgroup, last)) = stream.position else {
            return Ok(());
        };
        let known = track.groups.get_mut(&group);
        if let Some(known) = known.and_then(|group| group.subgroups.get_mut(&subgroup)) {
            if known.last.is_some_and(|other| other != last) || known.largest > last {
                return Err(malformed("a subgroup has two ends"));
            }
            known.last = Some(last);
        }
        if stream.contains_last_in_group {
            state_end_of_group(track, group, last)?;
        }
        Ok(())
    }
}

fn state_end_of_group(track: &mut Track, group: u64, last: u64) -> Result<(), MoQPublishError> {
    match last.checked_add(1) {
        Some(id) => track.state_missing(AbsoluteLocation::new(group, id), end_of_group(group)),
        None => Ok(()),
    }
}

fn bytes_of(object: &CachedObject) -> usize {
    OBJECT_BYTES + object.payload.len() + object.header.extensions.len()
}

/// All that is unknown in one piece, from where the cursor is.
///
/// `known`: the first thing behind it that is known. `below`: the last group before this one
/// with something like that.
pub(crate) fn unknown_from(
    cursor: &FetchCursor,
    at: AbsoluteLocation,
    known: Option<AbsoluteLocation>,
    below: Option<u64>,
) -> SubscribeRange {
    let all = cursor.range();
    let before = known.and_then(previous).unwrap_or(END);
    if cursor.order() != GroupOrder::NewestFirst {
        return range(at, all.end.min(before));
    }
    let end = all.end.min(end_of_group(at.group)).min(before);
    let begins_group = at.object == 0 || at == all.start;
    let is_whole = begins_group && end == all.end.min(end_of_group(at.group));
    if !is_whole {
        return range(at, end);
    }
    let lowest = below.map_or(0, |below| below + 1);
    let start = AbsoluteLocation::new(lowest.min(at.group), 0);
    range(start.max(all.start), end)
}
