//! Many sessions that do anything at any time. What the tracks contain is known from the start,
//! so whatever comes out of the relay can be compared with it.
//!
//! To search longer: `MOQR_RANDOM_SEEDS=100000 cargo test --release -p moqr random`

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::time::Duration;

use bytes::Bytes;
use moqp::Version::{Draft18, Draft22};
use moqp::code::{RequestErrorCode, ResetStreamErrorCode};
use moqp::filter::{LocationFilter, RangeFilter, RangeFilters, SubscribeRange, to_fetch_range};
use moqp::message::ControlMessage as M;
use moqp::message::{
    Fetch, FetchOk, PublishNamespace, PublishOk, PublishRequest, RequestError, RequestUpdate,
    RequestUpdateOk, SubscribeOk, SubscribeRequest, SubscribeTracks, TrackStatusOk,
};
use moqp::object::{BeginSubgroupOptions, DataStreamId, ObjectHeader, SubgroupIdFormat, TrackItem};
use moqp::parameter::{FillParameters, GroupOrder, RequestUpdateParameters, SubscribeParameters};
use moqp::track::{AbsoluteLocation, FullTrackName, TrackNamespace};
use moqp::{Error, Event, MoQPublishError, RequestId};

use super::Random;
use super::relay_net::{Net, Record, waiting_bytes};
use crate::location_ranges::range;
use crate::{CacheSettings, RelaySettings};

const TRACKS: u64 = 3;

// --- What there is

fn mix(track: u64, group: u64, id: u64) -> u64 {
    let mixed = (track + 1) * 0x9E37_79B9 + (group + 1) * 0x85EB_CA77 + (id + 1) * 0xC2B2_AE3D;
    (mixed ^ (mixed >> 15)).wrapping_mul(0x2545_F491_4F6C_DD1D) >> 32
}

fn size_of_group(track: u64, group: u64) -> u64 {
    1 + mix(track, group, 1000) % 5
}

/// The last one of a group always does.
fn exists(track: u64, at: AbsoluteLocation) -> bool {
    let size = size_of_group(track, at.group);
    at.object + 1 == size
        || (at.object < size && !mix(track, at.group, at.object).is_multiple_of(4))
}

fn text(track: u64, at: AbsoluteLocation) -> Bytes {
    let len = 1 + mix(track, at.group, at.object + 77) % 300;
    let byte = b'a' + (mix(track, at.group, at.object + 99) % 26) as u8;
    Bytes::from(vec![byte; len as usize])
}

fn all_in(track: u64, range: SubscribeRange, order: GroupOrder) -> VecDeque<AbsoluteLocation> {
    let mut groups: Vec<_> = (range.start.group..=range.end.group).collect();
    if order == GroupOrder::NewestFirst {
        groups.reverse();
    }
    let locations = groups.into_iter().flat_map(|group| {
        let ids = 0..size_of_group(track, group);
        ids.map(move |id| AbsoluteLocation::new(group, id))
    });
    let is_there =
        |at: &AbsoluteLocation| (range.start..=range.end).contains(at) && exists(track, *at);
    locations.filter(is_there).collect()
}

fn header(at: AbsoluteLocation) -> ObjectHeader {
    ObjectHeader::new(at.group, at.object).with_subgroup(0)
}

fn name(track: u64) -> FullTrackName {
    FullTrackName::new(TrackNamespace::new(["a".to_owned()]), format!("{track}"))
}

fn track_of(name: &FullTrackName) -> u64 {
    String::from_utf8_lossy(&name.track_name).parse().unwrap()
}

// --- Who does something

/// A subscription that a client serves.
struct Served {
    track: u64,
    forward: bool,
    group: Option<u64>,
}

/// One that it has.
struct Subscribed {
    track: u64,
    /// It gets everything behind it.
    after: Option<Option<AbsoluteLocation>>,
    /// It has not been paused, and wants all.
    is_complete: bool,
    fill: Option<(LocationFilter, GroupOrder)>,
    filters: RangeFilters,
}

struct Fetching {
    track: u64,
    filter: LocationFilter,
    order: GroupOrder,
    end: Option<AbsoluteLocation>,
    filters: RangeFilters,
}

fn passes(filters: &RangeFilters, at: AbsoluteLocation) -> bool {
    filters.passes_object(&header(at), None)
}

#[derive(Default)]
struct Client {
    has_filters: bool,
    /// Of its SUBSCRIBE_TRACKS, one after the other.
    for_tracks: Vec<RangeFilters>,
    is_gone: bool,
    /// Requests of the relay that wait for an answer.
    todo: Vec<(RequestId, M)>,
    served: BTreeMap<RequestId, Served>,
    /// PUBLISHes that have no answer yet.
    publishing: BTreeMap<RequestId, u64>,
    writing: Vec<(RequestId, VecDeque<TrackItem>)>,
    subscribed: BTreeMap<RequestId, Subscribed>,
    fetching: BTreeMap<RequestId, Fetching>,
    all: BTreeSet<RequestId>,
}

struct World {
    net: Net,
    random: Random,
    clients: Vec<Client>,
    heads: [Option<AbsoluteLocation>; TRACKS as usize],
    next_stream: u64,
    /// Nothing fails, so everything has to arrive.
    is_calm: bool,
}

impl World {
    fn new(seed: u64) -> Self {
        let mut random = Random(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
        for _ in 0..4 {
            random.below(2);
        }
        let mut settings = RelaySettings::default();
        let cache = CacheSettings {
            max_cached_tracks: random.below(5) as usize,
            max_cached_groups_per_track: 1 + random.below(5) as usize,
            max_cached_bytes: [1024, 200, 5000][random.below(3) as usize]
                + random.below(500) as usize,
        };
        settings.cache = (random.below(5) > 0).then_some(cache);
        settings.max_fetch_bytes = 200 + random.below(2000) as usize;
        Self {
            net: Net::with(settings),
            is_calm: random.below(2) == 0,
            random,
            clients: Vec::new(),
            heads: [
                Some(AbsoluteLocation::new(0, size_of_group(0, 0) - 1)),
                None,
                None,
            ],
            next_stream: 0,
        }
    }

    fn stream(&mut self) -> DataStreamId {
        self.next_stream += 1;
        DataStreamId::new(self.next_stream)
    }

    fn connect(&mut self) {
        let version = [Draft18, Draft22][self.random.below(2) as usize];
        self.net.connect(version);
        self.clients.push(Client {
            has_filters: version == Draft22,
            ..Client::default()
        });
        let link = self.clients.len() - 1;
        if link == 0 || self.random.below(3) > 0 {
            let namespace = TrackNamespace::new(["a".to_owned()]);
            let request = M::PublishNamespace(PublishNamespace::new(namespace));
            let id = self.net.request(link, request);
            self.clients[link].all.insert(id);
        }
    }

    // --- What a publisher does

    /// The next object of a track, from everybody who serves it.
    fn publish_object(&mut self, track: u64) {
        let head = &mut self.heads[track as usize];
        let mut at = *head;
        let at = loop {
            let next = match at {
                None => AbsoluteLocation::new(0, 0),
                Some(at) if at.object + 1 < size_of_group(track, at.group) => {
                    AbsoluteLocation::new(at.group, at.object + 1)
                }
                Some(at) => AbsoluteLocation::new(at.group + 1, 0),
            };
            if exists(track, next) {
                break next;
            }
            at = Some(next);
        };
        *head = Some(at);
        for link in 0..self.clients.len() {
            let served = self.clients[link].served.iter();
            let served = served.filter(|(_, served)| served.track == track && served.forward);
            let served: Vec<_> = served.map(|(id, _)| *id).collect();
            for id in served {
                self.write_live(link, id, track, at);
            }
        }
    }

    fn write_live(&mut self, link: usize, id: RequestId, track: u64, at: AbsoluteLocation) {
        // One stream for each group.
        let stream = DataStreamId::new(1_000_000 + at.group);
        let payload = text(track, at);
        let Some(served) = self.clients[link].served.get_mut(&id) else {
            return;
        };
        let mut items = Vec::new();
        if served.group != Some(at.group) {
            let mut options = BeginSubgroupOptions::default().with_contains_last_in_group(true);
            let mut before = (0..at.object).map(|id| AbsoluteLocation::new(at.group, id));
            options.begins_with_first_object = !before.any(|at| exists(track, at));
            items.push(TrackItem::BeginSubgroup {
                data_stream_id: stream,
                group: at.group,
                subgroup: SubgroupIdFormat::Zero,
                priority: None,
                options,
            });
            served.group = Some(at.group);
        }
        items.push(TrackItem::BeginObject {
            data_stream_id: stream,
            header: header(at),
            length: payload.len() as u64,
            at: self.net.now,
        });
        items.push(TrackItem::ObjectPayload {
            data_stream_id: stream,
            payload,
        });
        if at.object + 1 == size_of_group(track, at.group) {
            items.push(TrackItem::EndOfSubgroup {
                data_stream_id: stream,
            });
        }
        for item in items {
            // If it has been cancelled, an event says so.
            let _ = self.net.try_write(link, id, item);
        }
        self.look(link);
    }

    fn answer_one(&mut self, link: usize, mut index: usize) {
        let todo = &mut self.clients[link].todo;
        if let M::RequestUpdate(update) = &todo[index].1 {
            // Updates of one request count in their order.
            let of_request = update.existing_request_id;
            let mut others = todo.iter();
            let first = others.position(|(_, message)| {
                matches!(message, M::RequestUpdate(update)
                    if update.existing_request_id == of_request)
            });
            index = first.unwrap();
        }
        let (id, message) = todo.remove(index);
        self.answer(link, id, message);
    }

    fn answer(&mut self, link: usize, id: RequestId, message: M) {
        let client = &mut self.clients[link];
        client.all.insert(id);
        let can_fail = !self.is_calm;
        let (track, is_fetch) = match &message {
            M::Subscribe(request) => (track_of(&request.full_track_name), false),
            M::Fetch(request) => (track_of(&request.full_track_name), true),
            M::TrackStatus(request) => (track_of(&request.full_track_name), false),
            M::RequestUpdate(update) => {
                let served = client.served.get_mut(&update.existing_request_id);
                let mut ok = RequestUpdateOk::default();
                if let Some(served) = served {
                    served.forward = update.params.forward.unwrap_or(served.forward);
                    let track = served.track;
                    ok.largest = self.heads[track as usize];
                    let overtaking = self.random.below(8).saturating_sub(4);
                    self.net.delay_answers(link, overtaking > 0);
                    let _ = self.net.try_send(link, id, M::RequestUpdateOk(ok));
                    for _ in 0..overtaking {
                        self.publish_object(track);
                    }
                    self.net.delay_answers(link, false);
                    return self.look(link);
                }
                let _ = self.net.try_send(link, id, M::RequestUpdateOk(ok));
                return self.look(link);
            }
            M::Publish(_) => {
                let answer = if can_fail && self.random.below(5) == 0 {
                    M::RequestError(RequestError::new(RequestErrorCode::UNINTERESTED, "no"))
                } else {
                    M::PublishOk(PublishOk::default())
                };
                let _ = self.net.try_send(link, id, answer);
                return self.look(link);
            }
            other => panic!("{other:?}"),
        };
        if can_fail && self.random.below(6) == 0 {
            let error = RequestError::new(RequestErrorCode::INTERNAL_ERROR, "no");
            let _ = self.net.try_send(link, id, M::RequestError(error));
            return self.look(link);
        }
        let head = self.heads[track as usize];
        let result = match message {
            M::Subscribe(request) => {
                let mut ok = SubscribeOk::default();
                ok.largest = head;
                let served = Served {
                    track,
                    forward: request.params.forward.unwrap_or(true),
                    group: None,
                };
                client.served.insert(id, served);
                self.net.try_send(link, id, M::SubscribeOk(ok))
            }
            M::TrackStatus(_) => {
                let mut ok = TrackStatusOk::default();
                ok.largest = head;
                self.net.try_send(link, id, M::TrackStatusOk(ok))
            }
            M::Fetch(request) if is_fetch => {
                let filter = request.params.filter.unwrap_or(LocationFilter::None);
                let order = request.params.group_order.unwrap_or_default();
                match to_fetch_range(filter, head) {
                    None => {
                        let error = RequestError::new(RequestErrorCode::INVALID_RANGE, "no");
                        self.net.try_send(link, id, M::RequestError(error))
                    }
                    Some(range) => {
                        let ok = FetchOk::new(range.end, false);
                        let early = self.random.below(40).saturating_sub(20);
                        self.net.delay_answers(link, early > 0);
                        let sent = self.net.try_send(link, id, M::FetchOk(ok));
                        if sent.is_ok() {
                            self.begin_fetch(link, id, track, range, order);
                            self.write_early(link, id, early);
                        }
                        self.net.delay_answers(link, false);
                        sent
                    }
                }
            }
            other => panic!("{other:?}"),
        };
        if result.is_err() {
            self.clients[link].served.remove(&id);
        }
        self.look(link);
    }

    fn begin_fetch(
        &mut self,
        link: usize,
        id: RequestId,
        track: u64,
        range: SubscribeRange,
        order: GroupOrder,
    ) {
        let data_stream_id = self.stream();
        let mut items = VecDeque::from([TrackItem::BeginFetch { data_stream_id }]);
        for at in all_in(track, range, order) {
            let payload = text(track, at);
            items.push_back(TrackItem::BeginObject {
                data_stream_id,
                header: header(at),
                length: payload.len() as u64,
                at: self.net.now,
            });
            items.push_back(TrackItem::ObjectPayload {
                data_stream_id,
                payload,
            });
        }
        items.push_back(TrackItem::EndOfFetch { data_stream_id });
        if !self.is_calm && self.random.below(6) == 0 {
            items.truncate(1 + self.random.below(items.len() as u64) as usize);
            let code = ResetStreamErrorCode::INTERNAL_ERROR;
            items.push_back(TrackItem::Reset {
                data_stream_id,
                code,
            });
        }
        self.clients[link].writing.push((id, items));
    }

    /// Data of the last FETCH that overtakes its answer. The answer may also come too late, or
    /// never.
    fn write_early(&mut self, link: usize, id: RequestId, count: u64) {
        if count == 0 {
            return;
        }
        let last = self.clients[link].writing.len() - 1;
        self.write_fetch(link, last, count);
        if self.is_calm {
            return;
        }
        match self.random.below(6) {
            0 => {
                let _ = self.net.try_cancel(link, id);
                self.clients[link]
                    .writing
                    .retain(|(writing, _)| *writing != id);
            }
            1 => self.net.wait(Duration::from_millis(200)),
            _ => {}
        }
    }

    /// Goes on with one FETCH. `true`: something has moved.
    fn write_fetch(&mut self, link: usize, index: usize, count: u64) -> bool {
        let mut has_moved = false;
        for _ in 0..count {
            let Some((id, items)) = self.clients[link].writing.get_mut(index) else {
                break;
            };
            let (id, Some(item)) = (*id, items.front().cloned()) else {
                self.clients[link].writing.remove(index);
                return true;
            };
            match self.net.try_write(link, id, item) {
                Ok(()) => {
                    items.pop_front();
                    has_moved = true;
                }
                Err(Error::MoQPublishError(MoQPublishError::TooFarBehind)) => break,
                Err(_) => {
                    self.clients[link].writing.remove(index);
                    return true;
                }
            }
        }
        has_moved
    }

    // --- What a subscriber does

    fn some_filter(&mut self, track: u64) -> LocationFilter {
        let head = self.heads[track as usize].unwrap_or_default().group + 1;
        let start = AbsoluteLocation::new(self.random.below(head), self.random.below(5));
        match self.random.below(5) {
            0 => LocationFilter::None,
            1 => LocationFilter::RelativeStart(self.random.below(4)),
            2 => LocationFilter::AbsoluteStart(start),
            3 => LocationFilter::AbsoluteStartGroupEnd {
                start,
                end_group: start.group + self.random.below(3),
            },
            _ => LocationFilter::AbsoluteRange {
                start,
                end: AbsoluteLocation::new(start.group + 1 + self.random.below(3), 2),
            },
        }
    }

    /// Of objects. Half of the requests have none.
    fn some_range_filters(&mut self, link: usize) -> Vec<RangeFilter> {
        if !self.clients[link].has_filters || self.random.below(2) == 0 {
            return Vec::new();
        }
        let start = self.random.below(4);
        let one = RangeFilter::object_id(0, [start..=start, start + 2..=start + 2]);
        let mut filters = vec![one.unwrap()];
        if self.random.below(3) == 0 {
            let start = self.random.below(5);
            let other = RangeFilter::object_id(1, [start..=start + 1, 100..=u64::MAX]);
            filters.push(other.unwrap());
        }
        filters
    }

    fn some_order(&mut self) -> GroupOrder {
        [GroupOrder::OldestFirst, GroupOrder::NewestFirst][self.random.below(2) as usize]
    }

    fn some_timeout(&mut self) -> Option<Duration> {
        let is_there = !self.is_calm && self.random.below(3) == 0;
        is_there.then(|| Duration::from_millis(self.random.below(3) * 100))
    }

    fn subscribe(&mut self, link: usize, track: u64) {
        let mut request = SubscribeRequest::new(name(track))
            .with_params(SubscribeParameters::default().with_filter(LocationFilter::NextObject));
        let is_paused = self.random.below(4) == 0;
        if is_paused {
            request.params.forward = Some(false);
        }
        if self.random.below(2) == 0 {
            request.params.rendezvous_timeout = Some(Duration::from_millis(300));
        }
        let range_filters = self.some_range_filters(link);
        let filters = RangeFilters::try_from(&range_filters[..]).unwrap();
        request.params.range_filters = range_filters;
        let mut fill = None;
        if self.random.below(2) == 0 && !is_paused {
            let (filter, order) = (self.some_filter(track), self.some_order());
            let mut params = FillParameters::default();
            params.filter = Some(filter);
            params.group_order = Some(order);
            params.fill_timeout = self.some_timeout();
            request.params.fill = Some(params);
            fill = Some((filter, order));
        }
        let subscribed = Subscribed {
            track,
            after: None,
            is_complete: !is_paused,
            fill,
            filters,
        };
        if let Some(id) = self.try_request(link, M::Subscribe(request)) {
            self.clients[link].subscribed.insert(id, subscribed);
        }
        self.look(link);
    }

    fn fetch(&mut self, link: usize, track: u64) {
        let (filter, order) = (self.some_filter(track), self.some_order());
        let mut request = Fetch::new(name(track));
        request.params.filter = Some(filter);
        request.params.group_order = Some(order);
        request.params.fill_timeout = self.some_timeout();
        let range_filters = self.some_range_filters(link);
        let filters = RangeFilters::try_from(&range_filters[..]).unwrap();
        request.params.range_filters = range_filters;
        let fetching = Fetching {
            track,
            filter,
            order,
            end: None,
            filters,
        };
        if let Some(id) = self.try_request(link, M::Fetch(request)) {
            self.clients[link].fetching.insert(id, fetching);
        }
        self.look(link);
    }

    /// `None`: this draft cannot say it, or it has such a request already.
    fn try_request(&mut self, link: usize, message: M) -> Option<RequestId> {
        let id = self.net.next_request(link);
        match self.net.try_send(link, id, message) {
            Ok(()) => {
                self.clients[link].all.insert(id);
                Some(id)
            }
            Err(Error::NotSupported(_) | Error::MoQPublishError(MoQPublishError::ApiError(_))) => {
                None
            }
            Err(error) => panic!("{error:?}"),
        }
    }

    // --- What happens to them

    fn look_at_all(&mut self) {
        for link in 0..self.clients.len() {
            self.look(link);
        }
    }

    fn look(&mut self, link: usize) {
        let client = &mut self.clients[link];
        for event in std::mem::take(&mut self.net.links[link].events) {
            let (request_id, message) = match event {
                Event::Control {
                    request_id,
                    message,
                } => (request_id, message),
                Event::Cancel { request_id, .. } => {
                    client.served.remove(&request_id);
                    client.todo.retain(|(id, _)| *id != request_id);
                    client.writing.retain(|(id, _)| *id != request_id);
                    continue;
                }
                Event::Closed { .. } => {
                    assert!(client.is_gone, "the relay has broken the rules: {event:?}");
                    continue;
                }
                _ => continue,
            };
            match message {
                M::Subscribe(_) | M::Fetch(_) | M::TrackStatus(_) | M::RequestUpdate(_) => {
                    client.todo.push((request_id, message));
                }
                M::Publish(request) => {
                    // After a new SUBSCRIBE_TRACKS, it may still be for the old one.
                    let filters = client.for_tracks.last().unwrap().clone();
                    let is_known = client.for_tracks.iter().all(|other| *other == filters);
                    let subscribed = Subscribed {
                        track: track_of(&request.full_track_name),
                        after: Some(request.largest),
                        is_complete: request.params.forward != Some(false) && is_known,
                        fill: None,
                        filters,
                    };
                    client.subscribed.insert(request_id, subscribed);
                    client.todo.push((request_id, M::Publish(request)));
                }
                M::PublishOk(ok) => {
                    let track = client.publishing.remove(&request_id).unwrap();
                    let served = Served {
                        track,
                        forward: ok.params.forward.unwrap_or(true),
                        group: None,
                    };
                    client.served.insert(request_id, served);
                }
                M::SubscribeOk(ok) => {
                    let subscribed = client.subscribed.get_mut(&request_id).unwrap();
                    assert!(subscribed.after.replace(ok.largest).is_none());
                }
                M::FetchOk(ok) => {
                    let fetching = client.fetching.get_mut(&request_id).unwrap();
                    assert!(fetching.end.replace(ok.end_location).is_none());
                }
                M::RequestError(error) => {
                    // Not an update of a subscription that has ended.
                    let is_known = client.publishing.remove(&request_id).is_some()
                        || client.subscribed.remove(&request_id).is_some()
                        || client.fetching.remove(&request_id).is_some();
                    let is_fault = error.error_code == RequestErrorCode::INTERNAL_ERROR;
                    assert!(!(self.is_calm && is_known && is_fault), "{error:?}");
                }
                _ => {}
            }
        }
    }

    // --- One step

    fn step(&mut self) {
        let link = self.random.below(self.clients.len() as u64) as usize;
        let track = self.random.below(TRACKS);
        if self.clients[link].is_gone {
            return;
        }
        let choice = self.random.below(24);
        if self.is_calm && link == 0 && choice >= 15 {
            return; // There is always one that others can ask.
        }
        match choice {
            0..=6 => self.publish_object(track),
            7..=11 => {
                let len = self.clients[link].todo.len() as u64;
                if len > 0 {
                    let index = self.random.below(len) as usize;
                    self.answer_one(link, index);
                }
            }
            12..=14 => {
                let count = 1 + self.random.below(10);
                self.write_fetch(link, 0, count);
            }
            15 | 16 => self.subscribe(link, track),
            17 | 18 => self.fetch(link, track),
            19 => {
                let mut ids = self.clients[link].served.values();
                if ids.all(|served| served.track != track)
                    && self.clients[link].publishing.is_empty()
                {
                    let mut request = PublishRequest::new(name(track));
                    request.largest = self.heads[track as usize];
                    let id = self.net.next_request(link);
                    self.clients[link].publishing.insert(id, track);
                    if self.net.try_send(link, id, M::Publish(request)).is_err() {
                        self.clients[link].publishing.remove(&id);
                    }
                }
            }
            20 => {
                let namespace = TrackNamespace::new(["a".to_owned()]);
                let mut request = SubscribeTracks::new(namespace);
                let range_filters = self.some_range_filters(link);
                let filters = RangeFilters::try_from(&range_filters[..]).unwrap();
                request.params.range_filters = range_filters;
                if self
                    .try_request(link, M::SubscribeTracks(request))
                    .is_some()
                {
                    self.clients[link].for_tracks.push(filters);
                    self.look(link);
                }
            }
            21 => {
                // A pause, or its end.
                let ids: Vec<_> = self.clients[link].subscribed.keys().copied().collect();
                if !ids.is_empty() {
                    let id = ids[self.random.below(ids.len() as u64) as usize];
                    let params = RequestUpdateParameters::default()
                        .with_forward(self.random.below(2) == 0)
                        .with_range_filters(self.some_range_filters(link));
                    let update = M::RequestUpdate(RequestUpdate::new(id, params));
                    let update_id = self.net.next_request(link);
                    if self.net.try_send(link, update_id, update).is_ok() {
                        self.clients[link]
                            .subscribed
                            .get_mut(&id)
                            .unwrap()
                            .is_complete = false;
                    }
                }
            }
            22 => {
                let client = &self.clients[link];
                let mut ids: Vec<_> = client.all.iter().copied().collect();
                if self.is_calm {
                    // A publisher does not go away then.
                    let is_own = |id: &_| {
                        client.subscribed.contains_key(id) || client.fetching.contains_key(id)
                    };
                    ids.retain(is_own);
                }
                if !ids.is_empty() {
                    let id = ids[self.random.below(ids.len() as u64) as usize];
                    let _ = self.net.try_cancel(link, id);
                    let client = &mut self.clients[link];
                    client.all.remove(&id);
                    client.subscribed.remove(&id);
                    client.fetching.remove(&id);
                    client.served.remove(&id);
                    client.writing.retain(|(writing, _)| *writing != id);
                }
            }
            _ if self.is_calm => {}
            _ => match self.random.below(6) {
                0 => {
                    self.clients[link].is_gone = true;
                    self.net.disconnect(link);
                    self.connect();
                }
                1 | 2 => {
                    let is_stalled = self.random.below(2) == 0;
                    self.net.stall(link, is_stalled);
                }
                _ => self.net.wait(Duration::from_millis(self.random.below(150))),
            },
        }
        self.look_at_all();
    }

    /// Everybody does what is left to do.
    fn settle(&mut self) {
        for link in 0..self.clients.len() {
            self.net.stall(link, false);
        }
        self.net.wait(Duration::from_secs(1));
        for round in 0.. {
            assert!(round < 1000, "it does not end");
            self.look_at_all();
            let mut has_moved = false;
            for link in 0..self.clients.len() {
                if self.clients[link].is_gone {
                    continue;
                }
                while !self.clients[link].todo.is_empty() {
                    has_moved = true;
                    self.answer_one(link, 0);
                }
                for index in (0..self.clients[link].writing.len()).rev() {
                    has_moved |= self.write_fetch(link, index, 1000);
                }
            }
            if !has_moved {
                return;
            }
        }
    }

    // --- Whether all is right

    fn check(&self) {
        for (link, client) in self.clients.iter().enumerate() {
            let mut streams = BTreeMap::<(RequestId, DataStreamId), Vec<&TrackItem>>::new();
            let mut ended = BTreeSet::new();
            for data in &self.net.links[link].data {
                match data.item.data_stream_id() {
                    Some(id) => streams
                        .entry((data.request_id, id))
                        .or_default()
                        .push(&data.item),
                    None => drop(ended.insert(data.request_id)),
                }
            }
            for (id, fetching) in &client.fetching {
                if client.is_gone {
                    continue;
                }
                let end = fetching
                    .end
                    .unwrap_or_else(|| panic!("no answer to {link} {id:?}"));
                let range = to_fetch_range(fetching.filter, Some(end)).unwrap();
                let mut items = streams.iter().filter(|((request, _), _)| request == id);
                let (_, items) = items
                    .next()
                    .unwrap_or_else(|| panic!("no data: {link} {id:?}"));
                let filters = &fetching.filters;
                self.check_fetch(fetching.track, range, fetching.order, filters, items);
            }
            for (id, subscribed) in &client.subscribed {
                let mut seen = BTreeSet::new();
                let mut filled = false;
                let of_request = streams.iter().filter(|((request, _), _)| request == id);
                for (_, items) in of_request {
                    if let (TrackItem::BeginFill { .. }, false) = (items[0], client.is_gone) {
                        let (filter, order) = subscribed.fill.unwrap();
                        match to_fetch_range(filter, subscribed.after.unwrap()) {
                            Some(range) => {
                                let filters = &subscribed.filters;
                                self.check_fetch(subscribed.track, range, order, filters, items);
                            }
                            // At draft 18, it is a FETCH of whole groups, so there may be a stream
                            // without objects.
                            None => assert!(items.len() <= 2, "{items:?}"),
                        }
                        filled = true;
                    }
                    if let TrackItem::BeginSubgroup { .. } = items[0] {
                        for at in objects(subscribed.track, items) {
                            assert!(seen.insert(at), "{at:?} twice");
                        }
                    }
                }
                if client.is_gone || ended.contains(id) {
                    continue;
                }
                let after = subscribed
                    .after
                    .unwrap_or_else(|| panic!("no answer: {link} {id:?}"));
                // A reset may come before the header, so that nobody knows what the stream was.
                if let (Some((filter, _)), true) = (subscribed.fill, self.is_calm) {
                    let is_empty = to_fetch_range(filter, after).is_none();
                    assert!(filled || is_empty, "{filter:?}");
                }
                let Some(head) = self.heads[subscribed.track as usize] else {
                    continue;
                };
                if self.is_calm && subscribed.is_complete {
                    let all = range(AbsoluteLocation::new(0, 0), head);
                    let mut expected = all_in(subscribed.track, all, GroupOrder::OldestFirst);
                    expected.retain(|at| Some(*at) > after && passes(&subscribed.filters, *at));
                    assert!(
                        expected.iter().eq(&seen),
                        "{link} {id:?}: {expected:?} {seen:?}"
                    );
                }
            }
        }
    }

    /// All objects of the range that pass are there, or it says which it does not know. A gap
    /// may have some that do not pass, but not if it says that they do not exist.
    fn check_fetch(
        &self,
        track: u64,
        range: SubscribeRange,
        order: GroupOrder,
        filters: &RangeFilters,
        items: &[&TrackItem],
    ) {
        let is_reset = matches!(items.last(), Some(TrackItem::Reset { .. }));
        assert!(!(is_reset && self.is_calm), "{items:?}");
        objects(track, items);
        let mut expected = all_in(track, range, order);
        let is_up_to = |at: &AbsoluteLocation, end: &AbsoluteLocation| match order {
            GroupOrder::NewestFirst if at.group != end.group => at.group > end.group,
            _ => at <= end,
        };
        for item in items {
            match item {
                TrackItem::BeginObject { header, .. } => {
                    let at = AbsoluteLocation::new(header.group, header.id);
                    while expected.front().is_some_and(|at| !passes(filters, *at)) {
                        expected.pop_front();
                    }
                    assert_eq!(
                        expected.pop_front(),
                        Some(at),
                        "{range:?} {order:?} {items:?}"
                    );
                }
                TrackItem::EndOfNonExistentRange { end, .. } => {
                    assert!(expected.front().is_none_or(|at| !is_up_to(at, end)));
                }
                TrackItem::EndOfUnknownRange { end, .. }
                | TrackItem::EndOfTimedOutRange { end, .. } => {
                    assert!(!self.is_calm || !filters.is_empty(), "{items:?}");
                    while expected.front().is_some_and(|at| is_up_to(at, end)) {
                        let at = expected.pop_front().unwrap();
                        assert!(!self.is_calm || !passes(filters, at), "{at:?} {items:?}");
                    }
                }
                TrackItem::EndOfFetch { .. } => {
                    assert!(
                        expected.iter().all(|at| !passes(filters, *at)),
                        "{expected:?}"
                    );
                }
                _ => {}
            }
        }
        let is_whole = matches!(
            items.last(),
            Some(TrackItem::EndOfFetch { .. } | TrackItem::Reset { .. })
        );
        assert!(is_whole, "it does not end: {items:?}");
    }
}

/// Those of one stream, and they are what they should be.
fn objects(track: u64, items: &[&TrackItem]) -> Vec<AbsoluteLocation> {
    let mut found = Vec::new();
    let mut payload = Vec::new();
    for item in items {
        match item {
            TrackItem::BeginObject { header, length, .. } => {
                let at = AbsoluteLocation::new(header.group, header.id);
                assert!(exists(track, at), "{at:?}");
                assert_eq!(*length, text(track, at).len() as u64);
                found.push(at);
                payload.clear();
            }
            TrackItem::ObjectPayload { payload: more, .. } => {
                payload.extend_from_slice(more);
                assert!(text(track, *found.last().unwrap()).starts_with(&payload));
            }
            _ => {}
        }
    }
    found
}

/// The same input gives the same output. This also compares two versions of the crate, for changes
/// that must not change what it does: with `MOQR_RECORD`, the first run writes the hashes to this
/// file, and the runs after it compare theirs. `MOQR_RANDOM_SEEDS` is how many there are.
#[test]
fn the_output_only_depends_on_the_input() {
    let seeds = std::env::var("MOQR_RANDOM_SEEDS");
    let seeds: u64 = seeds.map_or(100, |seeds| seeds.parse().unwrap());
    let record = |seed| {
        let mut world = World::new(seed);
        world.net.record = Some(Record::new(world.net.now));
        for _ in 0..4 {
            world.connect();
        }
        for _ in 0..150 {
            world.step();
        }
        world.settle();
        let record = world.net.record.take().unwrap();
        assert!(record.entries > 20);
        record.hash
    };
    let mut all = String::new();
    for seed in 0..seeds {
        let hash = record(seed);
        if seed < 100 {
            assert_eq!(hash, record(seed), "{seed}");
        }
        all += &format!("{seed} {hash:x}\n");
    }
    let Ok(path) = std::env::var("MOQR_RECORD") else {
        return;
    };
    match std::fs::read_to_string(&path) {
        Ok(before) => {
            let mut lines = before.lines().zip(all.lines());
            assert_eq!(lines.find(|(one, two)| one != two), None);
            assert_eq!(before.len(), all.len());
        }
        Err(_) => std::fs::write(&path, all).unwrap(),
    }
}

#[test]
fn whatever_happens_the_right_objects_arrive() {
    let seeds = std::env::var("MOQR_RANDOM_SEEDS");
    let seeds = seeds.map_or(400, |seeds| seeds.parse().unwrap());
    let first = std::env::var("MOQR_RANDOM_FIRST");
    let first: u64 = first.map_or(0, |first| first.parse().unwrap());
    for seed in first..first + seeds {
        let run = || {
            let mut world = World::new(seed);
            world.net.asks_data_first = seed % 4 == 3;
            for _ in 0..4 {
                world.connect();
            }
            world.look_at_all();
            for _ in 0..150 {
                world.step();
            }
            world.settle();
            world.check();
            assert_eq!(waiting_bytes(&world.net.relay), 0, "nobody waits");
            world.net.finish();
        };
        if let Err(panic) = std::panic::catch_unwind(run) {
            eprintln!("this was seed {seed}");
            std::panic::resume_unwind(panic);
        }
    }
}
