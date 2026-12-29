use std::collections::HashMap;
use std::time::Duration;

use anyhow::{Context, Result};
use bytes::{Bytes, BytesMut};
use moqt::proto::{
    AbsoluteLocation, BeginSubgroupOptions, DataStreamId, Extensions, FullTrackName, ObjectHeader,
    ObjectStatus, PublishDone, PublishDoneStatusCode, RequestUpdateOk, ResetStreamErrorCode,
    SubgroupIdFormat, TrackItem, TrackNamespace,
};
use moqt::{Error, StreamPublisher, SubscriptionHandle, TrackPublisher};
use tokio::time::sleep;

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

/// Publishes the objects like a live track, one every `interval`: time goes on while the
/// subscriber has paused. But it begins when `forward` is on for the first time.
pub async fn publish(
    track: TrackPublisher,
    objects: Vec<Object>,
    forward: bool,
    interval: Duration,
) -> Result<Published, Error> {
    publish_some(track, objects, |_| true, forward, interval).await
}

/// The same, but only with the objects that the subscriber's filter lets through.
pub async fn publish_some(
    mut track: TrackPublisher,
    objects: Vec<Object>,
    is_wanted: impl Fn(&Object) -> bool,
    mut forward: bool,
    interval: Duration,
) -> Result<Published, Error> {
    let objects = with_places(objects, is_wanted);
    let mut published = Published {
        sent: Vec::new(),
        is_cancelled: false,
        updates: 0,
    };
    let result = publish_objects(&mut track, objects, &mut forward, interval, &mut published);
    match result.await {
        Ok(()) if published.is_cancelled => {}
        Err(Error::DeliveryCancelled(_)) => published.is_cancelled = true,
        Err(error) => return Err(error),
        Ok(()) => {
            track.publish_done(PublishDone::new(PublishDoneStatusCode::TRACK_ENDED, "end"))?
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
    track: &mut TrackPublisher,
    objects: Vec<(Object, Place)>,
    forward: &mut bool,
    interval: Duration,
    published: &mut Published,
) -> Result<(), Error> {
    let mut has_begun = *forward;
    let mut open: HashMap<(u64, u64), StreamPublisher> = HashMap::new();
    for (object, place) in objects {
        let mut next = std::pin::pin!(sleep(interval));
        loop {
            tokio::select! {
                () = &mut next, if has_begun => break,
                update = track.next_update() => {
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
        let mut header = ObjectHeader::new(object.group, object.id);
        header.subgroup = object.subgroup;
        header.status = object.status;
        header.priority = object.priority;
        header.extensions = object.extensions.clone();
        let payload = object.payload.clone();
        let (group, subgroup, priority) = (object.group, object.subgroup, object.priority);
        published.sent.push(object);
        let Some(subgroup) = subgroup else {
            track.datagram(header, payload, place.is_last_in_group)?;
            continue;
        };
        let mut stream = match open.remove(&(group, subgroup)) {
            Some(stream) => stream,
            None => {
                let mut options = BeginSubgroupOptions::default();
                options.begins_with_first_object = place.is_first_in_subgroup;
                options.contains_last_in_group = place.is_with_last_in_group;
                let subgroup = SubgroupIdFormat::Present(subgroup);
                let stream = track.begin_subgroup(group, subgroup, priority, options);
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

/// Puts the pieces of the objects together.
#[derive(Debug)]
pub struct Receiver {
    subscription: SubscriptionHandle,
    open: HashMap<DataStreamId, (Object, u64, BytesMut)>,
    done: Option<PublishDone>,
}

impl Receiver {
    pub fn new(subscription: SubscriptionHandle) -> Self {
        Self {
            subscription,
            open: HashMap::new(),
            done: None,
        }
    }

    pub fn subscription(&mut self) -> &mut SubscriptionHandle {
        &mut self.subscription
    }

    /// Why the track has ended.
    pub fn done(&self) -> Option<&PublishDone> {
        self.done.as_ref()
    }

    /// `None`: there are no more. If the future is dropped, nothing is lost.
    pub async fn next(&mut self) -> Result<Option<Object>, Error> {
        while let Some(item) = self.subscription.next().await? {
            match item {
                TrackItem::BeginObject {
                    data_stream_id,
                    header,
                    length,
                    ..
                } => {
                    let object = object(header, Bytes::new());
                    if length == 0 {
                        return Ok(Some(object));
                    }
                    let open = (object, length, BytesMut::new());
                    self.open.insert(data_stream_id, open);
                }
                TrackItem::ObjectPayload {
                    data_stream_id,
                    payload,
                } => {
                    let Some((_, length, bytes)) = self.open.get_mut(&data_stream_id) else {
                        continue;
                    };
                    bytes.extend_from_slice(&payload);
                    if bytes.len() as u64 == *length
                        && let Some((mut object, _, bytes)) = self.open.remove(&data_stream_id)
                    {
                        object.payload = bytes.freeze();
                        return Ok(Some(object));
                    }
                }
                TrackItem::Datagram {
                    header, payload, ..
                } => return Ok(Some(object(header, payload))),
                TrackItem::PublishDone(done) => self.done = Some(done),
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
