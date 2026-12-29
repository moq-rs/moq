//! Live tracks from the server to the client, and what became of each object.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::time::{Duration, Instant};

use bytes::Bytes;
use moqt::SessionId;
use moqt::proto::{
    BeginSubgroupOptions, Command, ControlMessage, DataStreamId, Error, Event, FlowControlState,
    FullTrackName, MoQPublishError, ObjectHeader, PublishDone, PublishDoneStatusCode, RequestId,
    RequestUpdateOk, SubgroupIdFormat, SubscribeOk, SubscribeParameters, SubscribeRequest,
    TrackData, TrackItem, TrackNamespace,
};

use crate::simulation::{Options, Output, Simulation};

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
        let mut params = SubscribeParameters::default();
        params.priority = Some(priority);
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

struct Publisher {
    track: Track,
    next_object: u64,
    /// The stream of the group.
    stream: Option<DataStreamId>,
}

#[derive(Default)]
struct Outbox {
    items: VecDeque<TrackItem>,
    is_unblocked: bool,
}

struct Receiving {
    group: u64,
    object: Option<(u64, u64)>, // Its ID, and the bytes that are missing.
}

pub struct Show {
    pub simulation: Simulation,
    session_id: SessionId,
    tracks: Vec<Track>,
    publishers: BTreeMap<RequestId, Publisher>,
    outboxes: HashMap<(RequestId, DataStreamId), Outbox>,
    next_stream: u64,
    receiving: HashMap<(RequestId, DataStreamId), Receiving>,
    show_start: Instant,
    end: Instant,
    pub report: Report,
}

impl Show {
    /// Subscribes to all tracks and runs for `duration`, and then until everything
    /// has arrived.
    pub fn run(options: &Options, tracks: &[Track], duration: Duration) -> Report {
        let mut show = Self::begin(options, tracks, duration);
        show.play();
        show.finish()
    }

    pub fn begin(options: &Options, tracks: &[Track], duration: Duration) -> Self {
        let mut simulation = Simulation::new(options);
        let session_id = simulation.connect();
        for (id, track) in (0..).zip(tracks) {
            let mut subscribe = SubscribeRequest::new(full_track_name(track.name));
            subscribe.params = track.params.clone();
            let command = Command::Control {
                request_id: RequestId::Local(id),
                message: ControlMessage::Subscribe(subscribe),
            };
            simulation.client_command(command).unwrap();
        }
        let show_start = simulation.now + Duration::from_millis(200);
        Self {
            session_id,
            tracks: tracks.to_vec(),
            publishers: BTreeMap::new(),
            outboxes: HashMap::new(),
            next_stream: 0,
            receiving: HashMap::new(),
            show_start,
            end: show_start + duration,
            report: Report::default(),
            simulation,
        }
    }

    /// Until every track is done, or nothing has happened for long.
    pub fn play(&mut self) {
        while self.report.done.len() < self.tracks.len() {
            let until = self.end + Duration::from_secs(120);
            let Some(output) = self.simulation.next(until) else {
                panic!("the tracks did not end: {:?}", self.report.done);
            };
            self.on_output(output);
        }
    }

    /// Until this time of the show.
    pub fn play_until(&mut self, time: Duration) {
        while let Some(output) = self.simulation.next(self.show_start + time) {
            self.on_output(output);
        }
    }

    pub fn finish(mut self) -> Report {
        // What the server still learns about the last streams.
        let until = self.simulation.now + Duration::from_millis(500);
        while let Some(output) = self.simulation.next(until) {
            self.on_output(output);
        }
        self.report.lost_packets = self.simulation.up.lost + self.simulation.down.lost;
        self.report.delivered_bytes = self.simulation.down.delivered_bytes;
        self.report
    }

    pub fn on_output(&mut self, output: Output) {
        match output {
            Output::Server(_, event) => self.on_publisher_event(event),
            Output::ClientData(data) => self.on_data(data),
            Output::Client(Event::Control { message, .. }) => {
                assert!(matches!(
                    message,
                    ControlMessage::SubscribeOk(_) | ControlMessage::RequestUpdateOk(_)
                ));
            }
            Output::Client(event) => panic!("not expected at the client: {event:?}"),
            Output::ServerData(_, data) => panic!("not expected at the server: {data:?}"),
            Output::Wake => self.make_objects(),
        }
    }

    // --- The publisher

    fn on_publisher_event(&mut self, event: Event) {
        match event {
            Event::Control {
                request_id,
                message: ControlMessage::Subscribe(subscribe),
            } => {
                let name = subscribe.full_track_name;
                let track = self.tracks.iter();
                let track = track
                    .clone()
                    .find(|track| full_track_name(track.name) == name)
                    .unwrap();
                let publisher = Publisher {
                    track: track.clone(),
                    next_object: 0,
                    stream: None,
                };
                self.simulation.wake_at(self.show_start + track.begin);
                self.publishers.insert(request_id, publisher);
                let ok = ControlMessage::SubscribeOk(SubscribeOk::default());
                self.command(Command::Control {
                    request_id,
                    message: ok,
                });
            }
            Event::Control {
                request_id,
                message: ControlMessage::RequestUpdate(_),
            } => {
                let ok = ControlMessage::RequestUpdateOk(RequestUpdateOk::default());
                self.command(Command::Control {
                    request_id,
                    message: ok,
                });
            }
            Event::FlowControl {
                request_id,
                data_stream_id,
                state,
            } => {
                let outbox = self.outboxes.get_mut(&(request_id, data_stream_id));
                if let Some(outbox) = outbox {
                    outbox.is_unblocked = state == FlowControlState::Unblocked;
                    self.write(request_id, data_stream_id);
                }
            }
            Event::DeliveryCancelled {
                request_id,
                data_stream_id,
                ..
            } => {
                self.outboxes.remove(&(request_id, data_stream_id));
                self.finish_track(request_id);
            }
            Event::Delivered {
                request_id,
                data_stream_id,
                latency,
            } => self
                .report
                .delivered
                .push((request_id, data_stream_id, latency)),
            other => panic!("not expected at the server: {other:?}"),
        }
    }

    fn command(&mut self, command: Command) {
        self.simulation
            .server_command(self.session_id, command)
            .unwrap();
    }

    fn make_objects(&mut self) {
        let (now, end) = (self.simulation.now, self.end);
        let mut to_write = Vec::new();
        for (&request_id, publisher) in &mut self.publishers {
            let track = &publisher.track;
            loop {
                let index = publisher.next_object;
                let at =
                    self.show_start + track.begin + track.interval * u32::try_from(index).unwrap();
                if at > now || at >= end {
                    if at < end {
                        self.simulation.wake_at(at);
                    } else if let Some(stream) = publisher.stream.take() {
                        if let Some(outbox) = self.outboxes.get_mut(&(request_id, stream)) {
                            outbox.items.push_back(TrackItem::EndOfSubgroup {
                                data_stream_id: stream,
                            });
                        }
                        to_write.push((request_id, stream));
                    }
                    break;
                }
                publisher.next_object += 1;
                *self.report.made.entry(track.name).or_default() += 1;
                let (group, object) = (
                    index / track.objects_per_group,
                    index % track.objects_per_group,
                );
                if object == 0 {
                    let data_stream_id = DataStreamId::new(self.next_stream);
                    self.next_stream += 1;
                    let begin = TrackItem::BeginSubgroup {
                        data_stream_id,
                        group,
                        subgroup: SubgroupIdFormat::Zero,
                        priority: None,
                        options: BeginSubgroupOptions::default(),
                    };
                    publisher.stream = Some(data_stream_id);
                    let mut outbox = Outbox::default();
                    outbox.items.push_back(begin);
                    self.outboxes.insert((request_id, data_stream_id), outbox);
                }
                let data_stream_id = publisher.stream.unwrap();
                // Not there: it was cancelled.
                if let Some(outbox) = self.outboxes.get_mut(&(request_id, data_stream_id)) {
                    let mut header = ObjectHeader::new(group, object);
                    header.subgroup = Some(0);
                    outbox.items.push_back(TrackItem::BeginObject {
                        data_stream_id,
                        header,
                        length: track.object_size as u64,
                        at,
                    });
                    let mut left = track.object_size;
                    while left > 0 {
                        let len = left.min(8 << 10);
                        left -= len;
                        outbox.items.push_back(TrackItem::ObjectPayload {
                            data_stream_id,
                            payload: Bytes::from(vec![0; len]),
                        });
                    }
                    if object + 1 == track.objects_per_group {
                        outbox
                            .items
                            .push_back(TrackItem::EndOfSubgroup { data_stream_id });
                        publisher.stream = None;
                    }
                    to_write.push((request_id, data_stream_id));
                }
            }
        }
        for (request_id, data_stream_id) in to_write {
            self.write(request_id, data_stream_id);
        }
        let request_ids: Vec<_> = self.publishers.keys().copied().collect();
        for request_id in request_ids {
            self.finish_track(request_id);
        }
    }

    /// As much of a stream as the session takes.
    fn write(&mut self, request_id: RequestId, data_stream_id: DataStreamId) {
        let key = (request_id, data_stream_id);
        while let Some(outbox) = self.outboxes.get_mut(&key) {
            let Some(item) = outbox.items.front() else {
                return;
            };
            // The first item opens the stream, and the last one needs no room.
            let is_free = matches!(
                item,
                TrackItem::BeginSubgroup { .. } | TrackItem::EndOfSubgroup { .. }
            );
            if !outbox.is_unblocked && !is_free {
                return;
            }
            let data = TrackData::new(request_id, item.clone());
            match self.simulation.server_write(self.session_id, data) {
                Ok(()) => {}
                Err(Error::MoQPublishError(MoQPublishError::TooFarBehind)) => return,
                Err(error) => panic!("{error}"),
            }
            let written = outbox.items.pop_front();
            if let Some(TrackItem::EndOfSubgroup { .. }) = written {
                self.outboxes.remove(&key);
                self.finish_track(request_id);
            }
        }
    }

    /// Sends PUBLISH_DONE if the track is through.
    fn finish_track(&mut self, request_id: RequestId) {
        let Some(publisher) = self.publishers.get(&request_id) else {
            return;
        };
        let next = publisher.track.interval * u32::try_from(publisher.next_object).unwrap();
        let is_through = self.show_start + publisher.track.begin + next >= self.end;
        if is_through
            && publisher.stream.is_none()
            && !self.outboxes.keys().any(|(id, _)| *id == request_id)
        {
            self.publishers.remove(&request_id);
            let done = PublishDone::new(PublishDoneStatusCode::TRACK_ENDED, "");
            let data = TrackData::new(request_id, TrackItem::PublishDone(done));
            self.simulation.server_write(self.session_id, data).unwrap();
        }
    }

    // --- The subscriber

    fn on_data(&mut self, data: TrackData) {
        let RequestId::Local(index) = data.request_id else {
            panic!("not a request of the client");
        };
        let track = &self.tracks[usize::try_from(index).unwrap()];
        let key = data.item.data_stream_id().map(|id| (data.request_id, id));
        match data.item {
            TrackItem::BeginSubgroup { group, .. } => {
                let receiving = Receiving {
                    group,
                    object: None,
                };
                self.receiving.insert(key.unwrap(), receiving);
            }
            TrackItem::BeginObject { header, length, .. } => {
                let receiving = self.receiving.get_mut(&key.unwrap()).unwrap();
                receiving.object = Some((header.id, length));
            }
            TrackItem::ObjectPayload { payload, .. } => {
                let receiving = self.receiving.get_mut(&key.unwrap()).unwrap();
                let (object, missing) = receiving.object.as_mut().unwrap();
                *missing -= payload.len() as u64;
                if *missing == 0 {
                    let index = receiving.group * track.objects_per_group + *object;
                    let made_at = track.begin + track.interval * u32::try_from(index).unwrap();
                    let arrival = Arrival {
                        group: receiving.group,
                        object: *object,
                        made_at,
                        latency: self.simulation.now - (self.show_start + made_at),
                    };
                    let arrivals = self.report.arrivals.entry(track.name).or_default();
                    arrivals.push(arrival);
                }
            }
            TrackItem::EndOfSubgroup { .. } | TrackItem::Reset { .. } => {
                self.receiving.remove(&key.unwrap());
            }
            TrackItem::PublishDone(done) => {
                self.report.done.insert(track.name, done.status_code);
            }
            other => panic!("not expected at the client: {other:?}"),
        }
    }
}
