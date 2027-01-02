//! What two sessions cost without a network: a publisher and a subscriber that hand everything to
//! each other. Both sides count.
//!
//! `cargo bench -p moqp --bench session -- [filter] [--runs N]`, for example `draft22/1/`. All
//! workloads once are one run, so the runs of a workload are spread over the whole time.
//!
//! `pieces/100000/1200` is different: one object of 100,000 bytes for each stream arrives in pieces
//! of 1,200 bytes, and an `ObjectReceiver` puts it together.

use std::hint::black_box;
use std::time::{Duration, Instant};

use bytes::Bytes;
use moqp::message::{ControlMessage, Setup, SubscribeOk, SubscribeRequest};
use moqp::object::{
    BeginSubgroupOptions, DataStreamId, ObjectHeader, ObjectReceiver, SubgroupIdFormat,
    TrackConsumer, TrackItem,
};
use moqp::settings::MoQSettings;
use moqp::track::{FullTrackName, TrackNamespace};
use moqp::transport::{StreamId, TransportAction, TransportInput, TransportType};
use moqp::{Command, MoQSession, RequestId, Role, Timed, TrackData, Version};
use sansio::Protocol;

const MEASURE: Duration = Duration::from_millis(500);

fn main() {
    let (mut filter, mut runs) = (String::new(), 1);
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--runs" => runs = args.next().and_then(|n| n.parse().ok()).expect("a number"),
            // From Cargo.
            "--bench" => {}
            _ => filter = arg,
        }
    }
    println!("draft/tracks/objects per stream/bytes per object");
    for _ in 0..runs {
        for (draft, version) in [("draft18", Version::Draft18), ("draft22", Version::Draft22)] {
            for tracks in [1, 100] {
                for objects_per_stream in [1, 1000] {
                    for size in [100, 1200, 16_000] {
                        let name = format!("{draft}/{tracks}/{objects_per_stream}/{size}");
                        if name.contains(&filter) {
                            let pair = Pair::new(version, tracks);
                            report(&name, pair, tracks, objects_per_stream, size);
                        }
                    }
                }
            }
        }
        for size in [10_000, 100_000, 1_000_000] {
            for piece in [1, 10, 100, 1200, 16_000, usize::MAX] {
                let piece_name = match piece {
                    usize::MAX => "whole".to_owned(),
                    piece => piece.to_string(),
                };
                let name = format!("pieces/{size}/{piece_name}");
                if name.contains(&filter) {
                    let mut pair = Pair::new(Version::Draft22, 1);
                    pair.piece = piece;
                    pair.receiver = Some(ObjectReceiver::default());
                    report(&name, pair, 1, 1, size);
                }
            }
        }
    }
}

fn report(name: &str, pair: Pair, tracks: u64, objects_per_stream: u64, size: usize) {
    let (objects, time) = measure(pair, tracks, objects_per_stream, size);
    let each = time.as_nanos() / u128::from(objects);
    let speed = (objects * size as u64 * 8) as f64 / time.as_nanos() as f64;
    println!("{name:24} {each:6} ns per object, {speed:7.1} Gbit/s");
}

#[allow(clippy::disallowed_methods)] // The core never does this, but here we are outside.
fn clock() -> Instant {
    Instant::now()
}

fn measure(mut pair: Pair, tracks: u64, objects_per_stream: u64, size: usize) -> (u64, Duration) {
    let payload = Bytes::from(vec![7; size]);
    let start = clock();
    let mut objects = 0;
    for group in 0.. {
        for track in 0..tracks {
            pair.publish(track, group, objects_per_stream, &payload);
            objects += objects_per_stream;
        }
        if clock() - start > MEASURE {
            break;
        }
    }
    let time = clock() - start;
    assert_eq!(pair.received, objects);
    (objects, time)
}

struct Pair {
    now: Instant,
    /// The subscriber and the publisher.
    sides: [MoQSession; 2],
    received: u64,
    /// The most bytes in which data arrives.
    piece: usize,
    receiver: Option<ObjectReceiver>,
}

fn other(stream_id: StreamId) -> StreamId {
    match stream_id {
        StreamId::Local(id) => StreamId::Peer(id),
        StreamId::Peer(id) => StreamId::Local(id),
        _ => unreachable!("there are only two sides"),
    }
}

impl Pair {
    fn new(version: Version, tracks: u64) -> Self {
        let now = clock();
        let sides = [Role::Client, Role::Server].map(|role| {
            let (setup, settings) = (Setup::default(), MoQSettings::default());
            let quic = TransportType::Quic;
            MoQSession::new(now, version, role, quic, setup, settings).unwrap()
        });
        let mut pair = Self {
            now,
            sides,
            received: 0,
            piece: usize::MAX,
            receiver: None,
        };
        for side in [0, 1] {
            let additional = 1000;
            pair.input(side, TransportInput::UniStreamCredit { additional });
            pair.input(side, TransportInput::BidiStreamCredit { additional });
        }
        pair.run();
        assert!(pair.sides.iter().all(|side| side.version() == version));
        for track in 0..tracks {
            let name = track.to_string().into_bytes();
            let name = FullTrackName::new(TrackNamespace::new(["bench"]), name);
            let subscribe = ControlMessage::Subscribe(SubscribeRequest::new(name));
            pair.control(0, RequestId::Local(track), subscribe);
            pair.run();
            let ok = ControlMessage::SubscribeOk(SubscribeOk::default());
            pair.control(1, RequestId::Peer(track), ok);
            pair.run();
        }
        pair
    }

    fn input(&mut self, side: usize, input: TransportInput) {
        let input = Timed::new(self.now, input);
        self.sides[side].handle_read(input).unwrap();
    }

    fn control(&mut self, side: usize, request_id: RequestId, message: ControlMessage) {
        let command = Command::Control {
            request_id,
            message,
        };
        let command = Timed::new(self.now, command);
        self.sides[side].handle_event(command).unwrap();
    }

    fn write(&mut self, track: u64, item: TrackItem) {
        let data = TrackData::new(RequestId::Peer(track), item);
        let data = Timed::new(self.now, data);
        self.sides[1].handle_write(data).unwrap();
    }

    fn publish(&mut self, track: u64, group: u64, objects: u64, payload: &Bytes) {
        let data_stream_id = DataStreamId::new(group);
        self.write(
            track,
            TrackItem::BeginSubgroup {
                data_stream_id,
                group,
                subgroup: SubgroupIdFormat::Zero,
                priority: None,
                options: BeginSubgroupOptions::default(),
            },
        );
        for id in 0..objects {
            let header = ObjectHeader::new(group, id).with_subgroup(0);
            self.write(
                track,
                TrackItem::BeginObject {
                    data_stream_id,
                    header,
                    length: payload.len() as u64,
                    at: self.now,
                },
            );
            self.write(
                track,
                TrackItem::ObjectPayload {
                    data_stream_id,
                    payload: payload.clone(),
                },
            );
            self.run();
        }
        self.write(track, TrackItem::EndOfSubgroup { data_stream_id });
        self.run();
    }

    /// Until nobody has anything to say.
    fn run(&mut self) {
        while self.carry(0) | self.carry(1) {}
        while let Some(event) = self.sides[1].poll_event() {
            black_box(event);
        }
        while let Some(event) = self.sides[0].poll_event() {
            black_box(event);
        }
        self.read();
    }

    /// What the subscriber has got.
    fn read(&mut self) {
        while let Some(data) = self.sides[0].poll_read() {
            if let TrackItem::BeginObject { .. } = data.message.item {
                self.received += 1;
            }
            let Some(receiver) = &mut self.receiver else {
                black_box(data);
                continue;
            };
            let TrackData {
                request_id, item, ..
            } = data.message;
            receiver.consume(request_id, item).unwrap();
            while let Some(item) = receiver.poll_read() {
                black_box(item);
            }
        }
    }

    fn carry(&mut self, side: usize) -> bool {
        let mut has_worked = false;
        while let Some(action) = self.sides[side].poll_write() {
            has_worked = true;
            match action.message {
                TransportAction::CreateUniStream { stream_id, .. } => {
                    let stream_id = other(stream_id);
                    self.input(1 - side, TransportInput::NewUniStream { stream_id });
                }
                TransportAction::CreateBidiStream { stream_id, .. } => {
                    let stream_id = other(stream_id);
                    self.input(1 - side, TransportInput::NewBidiStream { stream_id });
                }
                TransportAction::WriteStreamData {
                    stream_id,
                    mut data,
                    fin,
                } => {
                    while data.len() > self.piece {
                        let (stream_id, piece) = (other(stream_id), data.split_to(self.piece));
                        let input = TransportInput::StreamData {
                            stream_id,
                            data: piece,
                            fin: false,
                        };
                        self.input(1 - side, input);
                        self.read();
                    }
                    self.input(
                        1 - side,
                        TransportInput::StreamData {
                            stream_id: other(stream_id),
                            data,
                            fin,
                        },
                    );
                    // More than was ever written: all of it.
                    let total = u64::MAX;
                    self.input(side, TransportInput::Written { stream_id, total });
                    if fin {
                        self.input(side, TransportInput::Finished { stream_id });
                        let additional = 1;
                        self.input(side, TransportInput::UniStreamCredit { additional });
                    }
                }
                _ => {}
            }
        }
        has_worked
    }
}
