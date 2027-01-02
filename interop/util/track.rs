use std::collections::HashMap;
use std::time::Duration;

use anyhow::{Context, Result};
use bytes::Bytes;
use moqt::proto::RequestId;
use moqt::proto::code::{PublishDoneStatusCode, RequestErrorCode, ResetStreamErrorCode};
use moqt::proto::filter::{LocationFilter, SubscribeRange, to_fetch_range};
use moqt::proto::message::{Fetch, FetchOk, PublishDone, RequestError, RequestUpdateOk};
use moqt::proto::object::{
    BeginSubgroupOptions, DataStreamId, ObjectHeader, ObjectStatus, ReceivedItem, SubgroupIdFormat,
    TrackConsumer, TrackItem,
};
use moqt::proto::property::Extensions;
use moqt::proto::track::{AbsoluteLocation, FullTrackName, TrackNamespace};
use moqt::{
    Error, FetchHandle, FetchStreamPublisher, IncomingRequest, RequestUpdates, StreamPublisher,
    SubscriptionHandle, TrackPublisher,
};
use tokio::time::sleep;

use moqx::forwarder::Forwarder;

/// Of each group. Then the group ends.
const OBJECTS_PER_GROUP: u64 = 5;

/// How the objects travel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Mode {
    /// Stream per group
    Spg,
    /// Stream per object
    Spo,
    Datagram,
}

impl Mode {
    /// As the options of the peers have it.
    pub fn name(self) -> &'static str {
        match self {
            Self::Spg => "spg",
            Self::Spo => "spo",
            Self::Datagram => "datagram",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Object {
    pub group: u64,
    pub id: u64,
    /// `None`: it came in a datagram.
    pub subgroup: Option<u64>,
    pub status: ObjectStatus,
    pub payload: Bytes,
    /// `None`: that of the track.
    pub priority: Option<u8>,
    /// Its properties, encoded.
    pub extensions: Extensions,
}

impl Object {
    /// Without properties, and with the priority of the track.
    pub fn new(
        group: u64,
        id: u64,
        subgroup: Option<u64>,
        status: ObjectStatus,
        payload: Bytes,
    ) -> Self {
        Self {
            group,
            id,
            subgroup,
            status,
            payload,
            priority: None,
            extensions: Extensions::new(),
        }
    }

    pub fn location(&self) -> AbsoluteLocation {
        AbsoluteLocation::new(self.group, self.id)
    }

    fn header(&self) -> ObjectHeader {
        let mut header = ObjectHeader::new(self.group, self.id);
        header.subgroup = self.subgroup;
        header.status = self.status;
        header.priority = self.priority;
        header.extensions = self.extensions.clone();
        header
    }
}

/// The track of QUICHE's `raw_moqt` when nobody says another one, so everybody uses it.
pub fn track_name() -> FullTrackName {
    FullTrackName::new(TrackNamespace::new(["moq-date"]), "date")
}

/// The same objects as `raw_moqt` publishes: "g1-o0" to "g1-o4", then the end of the
/// group. Every object 2 has at least `big` bytes.
pub fn test_track(mode: Mode, groups: u64, big: usize) -> Vec<Object> {
    let locations =
        (0..groups).flat_map(|group| (0..=OBJECTS_PER_GROUP).map(move |id| (group, id)));
    let object = |(group, id)| {
        let subgroup = match mode {
            Mode::Spg => Some(0),
            Mode::Spo => Some(id),
            Mode::Datagram => None,
        };
        if id == OBJECTS_PER_GROUP {
            return Object::new(group, id, subgroup, ObjectStatus::EndOfGroup, Bytes::new());
        }
        let mut payload = format!("g{group}-o{id}").into_bytes();
        if id == 2 {
            payload.resize(big.max(payload.len()), b'.');
        }
        Object::new(group, id, subgroup, ObjectStatus::Normal, payload.into())
    };
    locations.map(object).collect()
}

/// So many streams with one object of 3,000 bytes each. If nobody reads them, they do not all fit
/// into the buffers.
pub fn many_streams(count: u64) -> Vec<Object> {
    let objects = (0..count).map(|group| {
        let payload = vec![b'0' + (group % 10) as u8; 3000];
        Object::new(group, 0, Some(0), ObjectStatus::Normal, payload.into())
    });
    objects.collect()
}

/// What became of a track that we have published.
#[derive(Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Published {
    pub sent: Vec<Object>,
    /// The subscriber did not want the rest.
    pub is_cancelled: bool,
    /// How often the subscriber has changed `forward`.
    pub updates: u64,
}

/// A track of ours, and what the subscriber wants to change.
#[derive(Debug)]
pub struct OpenTrack {
    publisher: TrackPublisher,
    pub updates: RequestUpdates,
}

impl From<TrackPublisher> for OpenTrack {
    fn from(mut publisher: TrackPublisher) -> Self {
        let updates = publisher.take_updates().expect("nobody has taken them");
        Self { publisher, updates }
    }
}

/// How long a publisher waits before an object. A [`Duration`] is for all of them.
#[derive(Debug, Clone, Copy)]
pub struct Pace {
    pub interval: Duration,
    /// Before the first object of a group, but not of the first one.
    pub before_group: Duration,
}

impl From<Duration> for Pace {
    fn from(interval: Duration) -> Self {
        Self {
            interval,
            before_group: interval,
        }
    }
}

/// Publishes the objects like a live track, one every `interval`: time goes on while the
/// subscriber has paused. But it begins when `forward` is on for the first time.
pub async fn publish(
    track: impl Into<OpenTrack>,
    objects: Vec<Object>,
    forward: bool,
    pace: impl Into<Pace>,
) -> Result<Published, Error> {
    publish_some(track, objects, |_| true, forward, pace).await
}

/// The same, with a pause between the last object and PUBLISH_DONE. Otherwise PUBLISH_DONE may
/// overtake the object, and moxygen's relay then does not send that on to a subscriber which has
/// no stream of the subgroup yet, nor to anybody after GOAWAY.
pub async fn publish_and_pause(
    track: impl Into<OpenTrack>,
    objects: Vec<Object>,
    forward: bool,
    interval: Duration,
) -> Result<Published, Error> {
    let objects = with_places(objects, |_| true);
    publish_until_end(
        track.into(),
        objects,
        forward,
        interval.into(),
        Duration::from_millis(100),
    )
    .await
}

/// The same, but only with the objects that the subscriber's filter lets through.
pub async fn publish_some(
    track: impl Into<OpenTrack>,
    objects: Vec<Object>,
    is_wanted: impl Fn(&Object) -> bool,
    forward: bool,
    pace: impl Into<Pace>,
) -> Result<Published, Error> {
    let objects = with_places(objects, is_wanted);
    publish_until_end(track.into(), objects, forward, pace.into(), Duration::ZERO).await
}

async fn publish_until_end(
    mut track: OpenTrack,
    objects: Vec<(Object, Place)>,
    mut forward: bool,
    pace: Pace,
    before_end: Duration,
) -> Result<Published, Error> {
    let mut published = Published {
        sent: Vec::new(),
        is_cancelled: false,
        updates: 0,
    };
    let result = publish_objects(&mut track, objects, &mut forward, pace, &mut published);
    match result.await {
        Ok(()) if published.is_cancelled => {}
        Err(Error::DeliveryCancelled(_)) => published.is_cancelled = true,
        Err(error) => return Err(error),
        Ok(()) => {
            if !before_end.is_zero() {
                sleep(before_end).await;
            }
            let done = PublishDone::new(PublishDoneStatusCode::TRACK_ENDED, "end");
            track.publisher.publish_done(done)?
        }
    }
    Ok(published)
}

/// Where an object is in its group and in its subgroup.
#[derive(Debug, Clone, Copy)]
struct Place {
    is_first_in_subgroup: bool,
    /// Of those that are sent.
    is_last_in_subgroup: bool,
    /// The last one of the group has the same subgroup, and is sent.
    is_with_last_in_group: bool,
    is_last_in_group: bool,
}

/// Leaves out what is not wanted.
fn with_places(objects: Vec<Object>, is_wanted: impl Fn(&Object) -> bool) -> Vec<(Object, Place)> {
    let subgroup = |object: &Object| (object.group, object.subgroup);
    let mut first_in_subgroup = HashMap::new();
    let mut last_in_subgroup = HashMap::new();
    let mut last_in_group = HashMap::new();
    for object in &objects {
        let id = object.id;
        first_in_subgroup.entry(subgroup(object)).or_insert(id);
        if is_wanted(object) {
            last_in_subgroup.insert(subgroup(object), id);
        }
        last_in_group.insert(object.group, (id, object.subgroup, is_wanted(object)));
    }
    let with_place = |object: Object| {
        let (last, last_subgroup, is_sent) = last_in_group[&object.group];
        let place = Place {
            is_first_in_subgroup: first_in_subgroup[&subgroup(&object)] == object.id,
            is_last_in_subgroup: last_in_subgroup[&subgroup(&object)] == object.id,
            is_with_last_in_group: is_sent && last_subgroup == object.subgroup,
            is_last_in_group: last == object.id,
        };
        (object, place)
    };
    objects
        .into_iter()
        .filter(&is_wanted)
        .map(with_place)
        .collect()
}

async fn publish_objects(
    track: &mut OpenTrack,
    objects: Vec<(Object, Place)>,
    forward: &mut bool,
    pace: Pace,
    published: &mut Published,
) -> Result<(), Error> {
    let mut has_begun = *forward;
    let mut open: HashMap<(u64, u64), StreamPublisher> = HashMap::new();
    let mut last_group = None;
    for (object, place) in objects {
        let last = last_group.replace(object.group);
        let begins_group = last.is_some_and(|last| last != object.group);
        let wait = match begins_group {
            true => pace.before_group,
            false => pace.interval,
        };
        let mut next = std::pin::pin!(sleep(wait));
        loop {
            tokio::select! {
                () = &mut next, if has_begun => break,
                update = track.updates.next() => {
                    let Some(update) = update? else {
                        published.is_cancelled = true;
                        return Ok(());
                    };
                    if let Some(wanted) = update.params.forward {
                        published.updates += u64::from(wanted != *forward);
                        *forward = wanted;
                    }
                    has_begun |= *forward;
                    let mut ok = RequestUpdateOk::default();
                    ok.largest = published.sent.last().map(Object::location);
                    update.accept(ok)?;
                }
            }
        }
        if !*forward {
            for (_, stream) in open.drain() {
                stream.reset(ResetStreamErrorCode::CANCELLED)?;
            }
            continue;
        }
        let header = object.header();
        let payload = object.payload.clone();
        let (group, subgroup, priority) = (object.group, object.subgroup, object.priority);
        published.sent.push(object);
        let Some(subgroup) = subgroup else {
            track
                .publisher
                .datagram(header, payload, place.is_last_in_group)?;
            continue;
        };
        let mut stream = match open.remove(&(group, subgroup)) {
            Some(stream) => stream,
            None => {
                let options = BeginSubgroupOptions::default()
                    .with_begins_with_first_object(place.is_first_in_subgroup)
                    .with_contains_last_in_group(place.is_with_last_in_group);
                let subgroup = SubgroupIdFormat::Present(subgroup);
                let publisher = &mut track.publisher;
                let stream = publisher.begin_subgroup(group, subgroup, priority, options);
                stream.await?
            }
        };
        stream.object(header, payload).await?;
        if place.is_last_in_subgroup {
            stream.end_of_subgroup()?;
        } else {
            open.insert((group, subgroup), stream);
        }
    }
    Ok(())
}

/// Publishes the objects, one every `interval`, to whoever subscribes to the forwarder.
pub async fn publish_to(
    forwarder: &Forwarder,
    objects: Vec<Object>,
    interval: Duration,
) -> Result<(), Error> {
    const SOURCE: RequestId = RequestId::Local(0);
    let mut streams = HashMap::new();
    for (next_id, (object, place)) in (0..).zip(with_places(objects, |_| true)) {
        sleep(interval).await;
        let header = object.header();
        let (group, payload) = (object.group, object.payload.clone());
        forwarder.with(|forwarder, now| {
            let mut forwarder = forwarder.at(now);
            let Some(subgroup) = object.subgroup else {
                let item = TrackItem::Datagram {
                    header,
                    payload,
                    last_in_group: place.is_last_in_group,
                    at: now,
                };
                return forwarder.consume(SOURCE, item);
            };
            if place.is_first_in_subgroup {
                let options = BeginSubgroupOptions::default()
                    .with_begins_with_first_object(true)
                    .with_contains_last_in_group(place.is_with_last_in_group);
                let data_stream_id = DataStreamId::new(next_id);
                streams.insert((group, subgroup), data_stream_id);
                let item = TrackItem::BeginSubgroup {
                    data_stream_id,
                    group,
                    subgroup: SubgroupIdFormat::Present(subgroup),
                    priority: object.priority,
                    options,
                };
                forwarder.consume(SOURCE, item)?;
            }
            let data_stream_id = streams[&(group, subgroup)];
            forwarder.object(SOURCE, data_stream_id, header, payload, now)?;
            if place.is_last_in_subgroup {
                forwarder.end_of_subgroup(SOURCE, data_stream_id)?;
            }
            Ok(())
        })?;
    }
    let done = PublishDone::new(PublishDoneStatusCode::TRACK_ENDED, "end");
    let done = TrackItem::PublishDone(done);
    forwarder.with(|forwarder, now| forwarder.at(now).consume(SOURCE, done))?;
    Ok(())
}

/// Gives a track of the peer to whoever subscribes to the forwarder, until it ends.
pub async fn forward(
    forwarder: &Forwarder,
    subscription: &mut SubscriptionHandle,
) -> Result<(), Error> {
    let request_id = subscription.request_id();
    while let Some(item) = subscription.next().await? {
        forwarder.with(|forwarder, now| forwarder.at(now).consume(request_id, item))?;
    }
    Ok(())
}

/// The objects of a subscription.
#[derive(Debug)]
pub struct Receiver {
    subscription: SubscriptionHandle,
    done: Option<PublishDone>,
    fills: usize,
}

impl Receiver {
    pub fn new(subscription: SubscriptionHandle) -> Self {
        Self {
            subscription,
            done: None,
            fills: 0,
        }
    }

    pub fn subscription(&mut self) -> &mut SubscriptionHandle {
        &mut self.subscription
    }

    /// Why the track has ended.
    pub fn done(&self) -> Option<&PublishDone> {
        self.done.as_ref()
    }

    /// How many fills have come to their end.
    pub fn fills(&self) -> usize {
        self.fills
    }

    /// `None`: there are no more. If the future is dropped, nothing is lost.
    pub async fn next(&mut self) -> Result<Option<Object>, Error> {
        while let Some(item) = self.subscription.next_object().await? {
            match item {
                ReceivedItem::Object(received) => {
                    return Ok(Some(object(received.header, received.payload)));
                }
                ReceivedItem::Other(TrackItem::PublishDone(done)) => self.done = Some(done),
                ReceivedItem::Other(TrackItem::EndOfFetch { .. }) => self.fills += 1,
                _ => {}
            }
        }
        Ok(None)
    }

    /// So many objects, as they come.
    pub async fn take(&mut self, count: usize) -> Result<Vec<Object>> {
        let mut objects = Vec::new();
        while objects.len() < count {
            objects.push(
                self.next()
                    .await?
                    .context("the track has ended too early")?,
            );
        }
        Ok(objects)
    }

    /// The rest, until the track ends, in the order of the track: streams overtake each
    /// other.
    pub async fn rest(&mut self) -> Result<Vec<Object>, Error> {
        let mut objects = Vec::new();
        while let Some(object) = self.next().await? {
            objects.push(object);
        }
        objects.sort_by_key(Object::location);
        Ok(objects)
    }
}

/// All objects of a FETCH, in the order in which they came.
pub async fn fetch_all(fetch: &mut FetchHandle) -> Result<Vec<Object>> {
    let mut objects = Vec::new();
    while let Some(item) = fetch.next_object().await? {
        match item {
            ReceivedItem::Object(received) => {
                objects.push(object(received.header, received.payload));
            }
            ReceivedItem::Other(TrackItem::Reset { code, .. }) => {
                anyhow::bail!("reset with {code:?} after {} objects", objects.len());
            }
            _ => {}
        }
    }
    Ok(objects)
}

/// Those that a FETCH can have: it says nothing of the ends of groups.
pub fn fetchable(objects: &[Object]) -> Vec<Object> {
    let is_normal = |object: &&Object| object.status == ObjectStatus::Normal;
    objects.iter().filter(is_normal).cloned().collect()
}

/// Answers a FETCH from a track that has all of `objects`. `before_end`: see `write_range`.
pub async fn serve_fetch(
    request: IncomingRequest<Fetch>,
    objects: &[Object],
    extensions: Extensions,
    before_end: Duration,
) -> Result<(), Error> {
    let filter = request.params.filter.unwrap_or(LocationFilter::None);
    let largest = objects.last().map(Object::location);
    let Some(range) = to_fetch_range(filter, largest) else {
        let code = RequestErrorCode::INVALID_RANGE;
        return request.reject(RequestError::new(code, "nothing is there"));
    };
    let ok = FetchOk::new(range.end, Some(range.end) == largest).with_extensions(extensions);
    let mut fetch = request.accept(ok)?;
    let stream = fetch.begin_fetch().await?;
    write_range(stream, objects, range, before_end).await
}

/// The objects that are in the range, for a FETCH or a fill. The stream ends `before_end` after
/// the last one.
pub async fn write_range(
    mut stream: FetchStreamPublisher,
    objects: &[Object],
    range: SubscribeRange,
    before_end: Duration,
) -> Result<(), Error> {
    for object in fetchable(objects) {
        let location = object.location();
        if range.start <= location && location <= range.end {
            stream.object(object.header(), object.payload).await?;
        }
    }
    if !before_end.is_zero() {
        sleep(before_end).await;
    }
    stream.end_of_fetch()
}

fn object(header: ObjectHeader, payload: Bytes) -> Object {
    Object {
        group: header.group,
        id: header.id,
        subgroup: header.subgroup,
        status: header.status,
        payload,
        priority: header.priority,
        extensions: header.extensions,
    }
}
