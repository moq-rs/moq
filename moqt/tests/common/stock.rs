//! A track whose publisher keeps all objects, and subscribers that want them. It works on any
//! runtime: also the tests on real sockets have it.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};

use bytes::Bytes;
use event_listener::Event;
use moqt::proto::code::{PublishDoneStatusCode, RequestErrorCode};
use moqt::proto::filter::{LocationFilter, SubscribeRange, to_fetch_range};
use moqt::proto::message::{
    Fetch, FetchOk, PublishDone, RequestError, SubscribeOk, SubscribeRequest, TrackStatusOk,
};
use moqt::proto::object::{
    BeginSubgroupOptions, DataStreamId, ObjectHeader, SubgroupIdFormat, TrackItem,
};
use moqt::proto::parameter::{FillParameters, GroupOrder, SubscribeParameters};
use moqt::proto::track::{AbsoluteLocation, FullTrackName};
use moqt::{
    Error, FetchStreamPublisher, IncomingRequest, MoQTSession, Request, Runtime,
    SubscriptionHandle, TrackPublisher,
};

type Objects = BTreeMap<AbsoluteLocation, Bytes>;

/// The track. Whoever has it may add objects while others get them.
#[derive(Default)]
pub struct Stock {
    /// Also whether these are all.
    objects: Mutex<(Objects, bool)>,
    changed: Event,
}

fn header(location: AbsoluteLocation) -> ObjectHeader {
    ObjectHeader::new(location.group, location.object).with_subgroup(0)
}

fn largest(objects: &Objects) -> Option<AbsoluteLocation> {
    objects.last_key_value().map(|(location, _)| *location)
}

impl Stock {
    pub fn push(&self, group: u64, object: u64, payload: impl Into<Bytes>) {
        let location = AbsoluteLocation::new(group, object);
        let mut objects = self.objects.lock().unwrap();
        assert!(largest(&objects.0).is_none_or(|largest| largest < location));
        objects.0.insert(location, payload.into());
        self.changed.notify(usize::MAX);
    }

    pub fn finish(&self) {
        self.objects.lock().unwrap().1 = true;
        self.changed.notify(usize::MAX);
    }

    pub fn objects(&self) -> Objects {
        self.objects.lock().unwrap().0.clone()
    }

    /// Answers everything that the peer asks about this track. Each request has a task.
    pub async fn serve(
        self: Arc<Self>,
        runtime: Arc<dyn Runtime>,
        session: MoQTSession,
    ) -> Result<(), Error> {
        while let Some(request) = session.next_request().await? {
            let this = self.clone();
            runtime.spawn(Box::pin(async move {
                let result = match request {
                    Request::Subscribe(request) => this.serve_subscribe(request).await,
                    Request::Fetch(request) => this.serve_fetch(request).await,
                    Request::TrackStatus(request) => {
                        let mut ok = TrackStatusOk::default();
                        ok.largest = largest(&this.objects());
                        request.accept(ok)
                    }
                    other => panic!("{other:?}"),
                };
                // The peer may go whenever it likes.
                if let Err(error) = result {
                    log::debug!("a request has ended: {error}");
                }
            }));
        }
        Ok(())
    }

    async fn serve_subscribe(
        &self,
        request: IncomingRequest<SubscribeRequest>,
    ) -> Result<(), Error> {
        let fill = request.params.fill.clone();
        let (mut track, largest) = {
            // What comes after this answer is live.
            let objects = self.objects.lock().unwrap();
            let mut ok = SubscribeOk::default();
            ok.largest = largest(&objects.0);
            let largest = ok.largest;
            (request.accept(ok)?, largest)
        };
        let range = fill.as_ref().and_then(|fill| {
            let filter = fill.filter.expect("the tests always say which one");
            to_fetch_range(filter, largest)
        });
        let stream = match range {
            Some(_) => Some(track.begin_fill(None).await?),
            None => None,
        };
        let fill = async {
            if let (Some(stream), Some(range)) = (stream, range) {
                let order = fill.and_then(|fill| fill.group_order);
                self.write_range(stream, range, order).await?;
            }
            Ok::<_, Error>(())
        };
        let (fill, live) = both(fill, self.serve_live(&mut track, largest)).await;
        live?;
        track.publish_done(PublishDone::new(PublishDoneStatusCode::TRACK_ENDED, ""))?;
        fill
    }

    /// Everything behind `last`, as it comes. A stream for each group.
    async fn serve_live(
        &self,
        track: &mut TrackPublisher,
        mut last: Option<AbsoluteLocation>,
    ) -> Result<(), Error> {
        let mut open = None;
        loop {
            event_listener::listener!(self.changed => changed);
            let (next, is_all) = {
                let objects = self.objects.lock().unwrap();
                let mut new = objects.0.iter();
                let next = new.find(|(location, _)| last.is_none_or(|last| **location > last));
                let next = next.map(|(location, payload)| (*location, payload.clone()));
                (next, objects.1)
            };
            let Some((location, payload)) = next else {
                if is_all {
                    break;
                }
                changed.await;
                continue;
            };
            let mut stream = match open.take() {
                Some((group, stream)) if group == location.group => stream,
                before => {
                    if let Some((_, stream)) = before {
                        moqt::StreamPublisher::end_of_subgroup(stream)?;
                    }
                    let (zero, options) = (SubgroupIdFormat::Zero, BeginSubgroupOptions::default());
                    let begin = track.begin_subgroup(location.group, zero, None, options);
                    begin.await?
                }
            };
            stream.object(header(location), payload).await?;
            open = Some((location.group, stream));
            last = Some(location);
        }
        open.map_or(Ok(()), |(_, stream)| stream.end_of_subgroup())
    }

    async fn serve_fetch(&self, request: IncomingRequest<Fetch>) -> Result<(), Error> {
        let filter = request.params.filter.unwrap_or(LocationFilter::None);
        let order = request.params.group_order;
        let (objects, is_all) = self.objects.lock().unwrap().clone();
        let largest = largest(&objects);
        let Some(range) = to_fetch_range(filter, largest) else {
            let code = RequestErrorCode::INVALID_RANGE;
            return request.reject(RequestError::new(code, "there is nothing"));
        };
        let end_of_track = is_all && largest == Some(range.end);
        let mut fetch = request.accept(FetchOk::new(range.end, end_of_track))?;
        let stream = fetch.begin_fetch().await?;
        self.write_range(stream, range, order).await
    }

    pub async fn write_range(
        &self,
        mut stream: FetchStreamPublisher,
        range: SubscribeRange,
        order: Option<GroupOrder>,
    ) -> Result<(), Error> {
        let objects = self.objects();
        let mut objects: Vec<_> = objects.range(range.start..=range.end).collect();
        if order == Some(GroupOrder::NewestFirst) {
            objects.sort_by_key(|(at, _)| (std::cmp::Reverse(at.group), at.object));
        }
        for (location, payload) in objects {
            stream.object(header(*location), payload.clone()).await?;
        }
        stream.end_of_fetch()
    }
}

/// Both to their end.
async fn both<A, B>(a: impl Future<Output = A>, b: impl Future<Output = B>) -> (A, B) {
    let mut a = std::pin::pin!(a);
    let mut b = std::pin::pin!(b);
    let (mut first, mut second) = (None, None);
    std::future::poll_fn(|cx| {
        use std::task::Poll;
        if first.is_none()
            && let Poll::Ready(result) = a.as_mut().poll(cx)
        {
            first = Some(result);
        }
        if second.is_none()
            && let Poll::Ready(result) = b.as_mut().poll(cx)
        {
            second = Some(result);
        }
        if first.is_some() && second.is_some() {
            Poll::Ready(())
        } else {
            Poll::Pending
        }
    })
    .await;
    (first.unwrap(), second.unwrap())
}

/// Puts the pieces of all streams together. It panics if anything comes twice or incomplete.
#[derive(Debug, Default)]
pub struct Collector {
    /// In the order in which they were complete.
    pub order: Vec<AbsoluteLocation>,
    pub objects: Objects,
    /// Those that are not complete, with what is missing.
    open: HashMap<DataStreamId, (AbsoluteLocation, Vec<u8>, u64)>,
    /// `BeginFetch`, the ends of ranges, and all other items without an object.
    pub others: Vec<TrackItem>,
}

impl Collector {
    pub fn take(&mut self, item: TrackItem) {
        match item {
            TrackItem::BeginObject {
                data_stream_id,
                header,
                length,
                ..
            } => {
                let location = AbsoluteLocation::new(header.group, header.id);
                let object = (location, Vec::new(), length);
                assert!(self.open.insert(data_stream_id, object).is_none());
                self.check(data_stream_id);
            }
            TrackItem::ObjectPayload {
                data_stream_id,
                payload,
            } => {
                let object = self.open.get_mut(&data_stream_id).unwrap();
                object.1.extend_from_slice(&payload);
                object.2 -= payload.len() as u64;
                self.check(data_stream_id);
            }
            TrackItem::Reset { data_stream_id, .. } => {
                self.open.remove(&data_stream_id);
                self.others.push(item);
            }
            other => {
                if let Some(data_stream_id) = other.data_stream_id() {
                    assert!(!self.open.contains_key(&data_stream_id), "{other:?}");
                }
                self.others.push(other);
            }
        }
    }

    fn check(&mut self, data_stream_id: DataStreamId) {
        if self.open[&data_stream_id].2 == 0 {
            let (location, payload, _) = self.open.remove(&data_stream_id).unwrap();
            self.order.push(location);
            let before = self.objects.insert(location, payload.into());
            assert!(before.is_none(), "{location:?} came twice");
        }
    }
}

/// Everything until the end of the subscription.
pub async fn collect(subscription: &mut SubscriptionHandle) -> Result<Collector, Error> {
    let mut collector = Collector::default();
    while let Some(item) = subscription.next().await? {
        collector.take(item);
    }
    Ok(collector)
}

/// Each object exactly once: those from `start` on that are published already in a fill, and
/// the others live. It is the same for both drafts.
pub fn from_the_past(name: FullTrackName, start: LocationFilter) -> SubscribeRequest {
    let fill = FillParameters::default().with_filter(start);

    SubscribeRequest::new(name).with_params(
        SubscribeParameters::default()
            .with_filter(LocationFilter::NextObject)
            .with_fill(fill),
    )
}
