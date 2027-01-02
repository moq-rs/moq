//! Live tracks from the server to the client, and what became of each object.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use bytes::Bytes;
use moqt::proto::code::PublishDoneStatusCode;
use moqt::proto::message::{PublishDone, RequestUpdateOk, SubscribeOk, SubscribeRequest};
use moqt::proto::object::{
    BeginSubgroupOptions, DataStreamId, ObjectHeader, SubgroupIdFormat, TrackItem,
};
use moqt::proto::parameter::{RequestUpdateParameters, SubscribeParameters};
use moqt::proto::track::{FullTrackName, TrackNamespace};
use moqt::proto::{Event, RequestId};
use moqt::{
    Error, IncomingRequest, MoQTSession, Request, Runtime, StreamPublisher, SubscriptionHandle,
};

use super::runtime::{Either, Slot, TestRuntime, select};
use crate::simulation::{Options, Simulation};

#[derive(Debug, Clone)]
pub struct Track {
    pub name: &'static str,
    pub params: SubscribeParameters,
    pub interval: Duration,
    pub object_size: usize,
    pub objects_per_group: u64,
    /// Which second of the show it begins with.
    pub begin: Duration,
}

impl Track {
    /// Kilobits per second.
    pub fn new(name: &'static str, priority: u8, kbps: u64, objects_per_second: u64) -> Self {
        let params = SubscribeParameters::default().with_priority(priority);
        Self {
            name,
            params,
            interval: Duration::from_nanos(1_000_000_000 / objects_per_second),
            object_size: usize::try_from(kbps * 1000 / 8 / objects_per_second).unwrap(),
            objects_per_group: objects_per_second,
            begin: Duration::ZERO,
        }
    }
}

pub fn full_track_name(name: &'static str) -> FullTrackName {
    FullTrackName::new(TrackNamespace::new(["live"]), name)
}

/// When an object was made, and how long it took to arrive as a whole.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Arrival {
    pub group: u64,
    pub object: u64,
    pub made_at: Duration,
    pub latency: Duration,
}

/// What a show has led to.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Report {
    pub arrivals: BTreeMap<&'static str, Vec<Arrival>>,
    pub made: BTreeMap<&'static str, u64>,
    pub done: BTreeMap<&'static str, PublishDoneStatusCode>,
    pub delivered: Vec<(RequestId, DataStreamId, Duration)>,
    pub lost_packets: u64,
    pub delivered_bytes: u64,
}

impl Report {
    pub fn drop_made_before(&mut self, time: Duration) {
        for arrivals in self.arrivals.values_mut() {
            arrivals.retain(|arrival| arrival.made_at >= time);
        }
    }

    /// The latency that this many percent of the objects that arrived had at most.
    pub fn latency(&self, name: &str, percent: usize) -> Duration {
        let mut latencies: Vec<_> = self.arrivals[name].iter().map(|a| a.latency).collect();
        latencies.sort();
        latencies[(latencies.len() * percent / 100).min(latencies.len() - 1)]
    }
}

/// Everything that the tasks of a show share.
struct Stage {
    runtime: TestRuntime,
    start: Instant,
    end: Instant,
    report: Mutex<Report>,
}

/// For the reader of a track.
#[derive(Debug)]
enum Order {
    Pause,
    Resume,
    Update(Box<RequestUpdateParameters>),
}

pub struct Show {
    pub simulation: Simulation,
    pub client: MoQTSession,
    pub server: MoQTSession,
    stage: Arc<Stage>,
    tracks: Vec<Track>,
    orders: BTreeMap<&'static str, Arc<Slot<Order>>>,
}

impl Show {
    /// Subscribes to all tracks and runs for `duration`, and then until everything
    /// has arrived.
    pub fn run(options: &Options, tracks: &[Track], duration: Duration) -> Report {
        let show = Self::begin(options, tracks, duration);
        show.play();
        show.finish()
    }

    pub fn begin(options: &Options, tracks: &[Track], duration: Duration) -> Self {
        let simulation = Simulation::new(options);
        let (client, server) = simulation.sessions();
        let runtime = simulation.runtime.clone();
        let start = runtime.now() + Duration::from_millis(200);
        let stage = Arc::new(Stage {
            runtime: runtime.clone(),
            start,
            end: start + duration,
            report: Mutex::default(),
        });
        let publish = publish(stage.clone(), server.clone(), tracks.to_vec());
        runtime.spawn(Box::pin(publish));
        runtime.spawn(Box::pin(listen(stage.clone(), server.clone())));
        let mut orders = BTreeMap::new();
        for track in tracks {
            let order = Arc::new(Slot::default());
            orders.insert(track.name, order.clone());
            let client = client.clone();
            let subscribe = subscribe(stage.clone(), client, track.clone(), order);
            runtime.spawn(Box::pin(subscribe));
        }
        Self {
            simulation,
            client,
            server,
            stage,
            tracks: tracks.to_vec(),
            orders,
        }
    }

    pub fn report<T>(&self, action: impl FnOnce(&Report) -> T) -> T {
        action(&self.stage.report.lock().unwrap())
    }

    /// How many objects have arrived.
    pub fn arrived(&self, name: &str) -> usize {
        self.report(|report| report.arrivals.get(name).map_or(0, Vec::len))
    }

    /// The application reads nothing of this track any more.
    pub fn pause(&self, name: &str) {
        self.orders[name].set(Order::Pause);
    }

    pub fn resume(&self, name: &str) {
        self.orders[name].set(Order::Resume);
    }

    pub fn update(&self, name: &str, params: RequestUpdateParameters) {
        self.orders[name].set(Order::Update(Box::new(params)));
    }

    /// Until every track is done, or nothing has happened for long.
    pub fn play(&self) {
        let until = self.stage.end + Duration::from_secs(120);
        while self.report(|report| report.done.len()) < self.tracks.len() {
            let done = self.report(|report| report.done.clone());
            let now = self.simulation.runtime.now();
            assert!(now < until, "the tracks did not end: {done:?}");
            self.simulation.runtime.run_for(Duration::from_millis(10));
        }
    }

    /// Until this time of the show.
    pub fn play_until(&self, time: Duration) {
        let runtime = &self.simulation.runtime;
        runtime.block_on(runtime.sleep_until(self.stage.start + time));
    }

    /// Everything has to end by itself when the application has dropped its handles.
    pub fn finish(self) -> Report {
        // What the server still learns about the last streams.
        self.simulation.runtime.run_for(Duration::from_millis(500));
        let mut report = std::mem::take(&mut *self.stage.report.lock().unwrap());
        report.lost_packets = self.simulation.up(|up| up.lost);
        report.lost_packets += self.simulation.down(|down| down.lost);
        report.delivered_bytes = self.simulation.down(|down| down.delivered_bytes);
        let simulation = self.simulation;
        drop((self.client, self.server));
        simulation.finish();
        report
    }
}

// --- The publisher

async fn listen(stage: Arc<Stage>, server: MoQTSession) {
    while let Ok(Some(event)) = server.next_event().await {
        let Event::Delivered {
            request_id,
            data_stream_id,
            latency,
        } = event
        else {
            panic!("not expected at the server: {event:?}");
        };
        let mut report = stage.report.lock().unwrap();
        let delivered = &mut report.delivered;
        delivered.push((request_id, data_stream_id, latency));
    }
}

async fn publish(stage: Arc<Stage>, server: MoQTSession, tracks: Vec<Track>) {
    while let Ok(Some(request)) = server.next_request().await {
        let Request::Subscribe(request) = request else {
            panic!("not expected at the server: {request:?}");
        };
        let mut wanted = tracks.iter();
        let track = wanted.find(|track| full_track_name(track.name) == request.full_track_name);
        let publish = publish_track(stage.clone(), request, track.unwrap().clone());
        stage.runtime.spawn(Box::pin(publish));
    }
}

impl Track {
    fn made_at(&self, object: u64) -> Duration {
        self.begin + self.interval * u32::try_from(object).unwrap()
    }
}

async fn publish_track(
    stage: Arc<Stage>,
    request: IncomingRequest<SubscribeRequest>,
    track: Track,
) {
    let runtime = &stage.runtime;
    let mut publisher = request.accept(SubscribeOk::default()).unwrap();
    let mut updates = publisher.take_updates().unwrap();
    for group in 0.. {
        let first = group * track.objects_per_group;
        let at = stage.start + track.made_at(first);
        if at >= stage.end {
            break;
        }
        let begin = async {
            runtime.sleep_until(at).await;
        };
        let mut begin = std::pin::pin!(begin);
        while let Either::Second(update) = select(&mut begin, updates.next()).await {
            match update {
                Ok(Some(update)) => update.accept(RequestUpdateOk::default()).unwrap(),
                Ok(None) | Err(_) => return,
            }
        }
        let options = BeginSubgroupOptions::default();
        let begin = publisher.begin_subgroup(group, SubgroupIdFormat::Zero, None, options);
        let Ok(stream) = begin.await else {
            return;
        };
        let (stage, track) = (stage.clone(), track.clone());
        runtime.clone().spawn(Box::pin(async move {
            // It is late, or nobody wants it any more.
            if let Err(error) = publish_group(&stage, stream, &track, group).await {
                assert!(matches!(
                    error,
                    Error::DeliveryCancelled(_) | Error::Closed { .. } | Error::Transport(_)
                ));
            }
        }));
    }
    let made = (0..).take_while(|object| stage.start + track.made_at(*object) < stage.end);
    let made = made.count() as u64;
    stage.report.lock().unwrap().made.insert(track.name, made);
    // It goes out after the streams.
    let done = PublishDone::new(PublishDoneStatusCode::TRACK_ENDED, "");
    let _ = publisher.publish_done(done);
}

async fn publish_group(
    stage: &Stage,
    mut stream: StreamPublisher,
    track: &Track,
    group: u64,
) -> Result<(), Error> {
    for object in 0..track.objects_per_group {
        let at = stage.start + track.made_at(group * track.objects_per_group + object);
        if at >= stage.end {
            break;
        }
        stage.runtime.sleep_until(at).await;
        let header = ObjectHeader::new(group, object).with_subgroup(0);
        // It may have been made long before there is room for it.
        stream
            .begin_object(header, track.object_size as u64, at)
            .await?;
        let mut left = track.object_size;
        while left > 0 {
            let len = left.min(8 << 10);
            left -= len;
            stream.object_payload(Bytes::from(vec![0; len])).await?;
        }
    }
    stream.end_of_subgroup()
}

// --- The subscriber

async fn subscribe(stage: Arc<Stage>, client: MoQTSession, track: Track, orders: Arc<Slot<Order>>) {
    let request =
        SubscribeRequest::new(full_track_name(track.name)).with_params(track.params.clone());
    let mut subscription = client.subscribe(request).await.unwrap();
    drop(client);
    let mut receiver = Receiver::new(&stage, &track);
    let mut is_paused = false;
    loop {
        let next = next(&mut subscription, is_paused);
        match select(orders.get(), next).await {
            Either::First(Order::Pause) => is_paused = true,
            Either::First(Order::Resume) => is_paused = false,
            Either::First(Order::Update(params)) => {
                subscription.request_update(*params).await.unwrap();
            }
            Either::Second(Ok(Some(item))) => receiver.on_item(item),
            Either::Second(Ok(None) | Err(_)) => return,
        }
    }
}

async fn next(
    subscription: &mut SubscriptionHandle,
    is_paused: bool,
) -> Result<Option<TrackItem>, Error> {
    if is_paused {
        std::future::pending::<()>().await;
    }
    subscription.next().await
}

struct Receiving {
    group: u64,
    object: Option<(u64, u64)>, // Its ID, and the bytes that are missing.
}

struct Receiver<'a> {
    stage: &'a Stage,
    track: &'a Track,
    streams: BTreeMap<DataStreamId, Receiving>,
}

impl<'a> Receiver<'a> {
    fn new(stage: &'a Stage, track: &'a Track) -> Self {
        Self {
            stage,
            track,
            streams: BTreeMap::new(),
        }
    }

    fn on_item(&mut self, item: TrackItem) {
        let stream = item.data_stream_id();
        let mut report = self.stage.report.lock().unwrap();
        match item {
            TrackItem::BeginSubgroup { group, .. } => {
                let receiving = Receiving {
                    group,
                    object: None,
                };
                self.streams.insert(stream.unwrap(), receiving);
            }
            TrackItem::BeginObject { header, length, .. } => {
                let receiving = self.streams.get_mut(&stream.unwrap()).unwrap();
                receiving.object = Some((header.id, length));
            }
            TrackItem::ObjectPayload { payload, .. } => {
                let receiving = self.streams.get_mut(&stream.unwrap()).unwrap();
                let (object, missing) = receiving.object.as_mut().unwrap();
                *missing -= payload.len() as u64;
                if *missing == 0 {
                    let index = receiving.group * self.track.objects_per_group + *object;
                    let made_at = self.track.made_at(index);
                    let arrival = Arrival {
                        group: receiving.group,
                        object: *object,
                        made_at,
                        latency: self.stage.runtime.now() - (self.stage.start + made_at),
                    };
                    let arrivals = report.arrivals.entry(self.track.name).or_default();
                    arrivals.push(arrival);
                }
            }
            TrackItem::EndOfSubgroup { .. } | TrackItem::Reset { .. } => {
                self.streams.remove(&stream.unwrap());
            }
            TrackItem::PublishDone(done) => {
                report.done.insert(self.track.name, done.status_code);
            }
            other => panic!("not expected at the client: {other:?}"),
        }
    }
}
