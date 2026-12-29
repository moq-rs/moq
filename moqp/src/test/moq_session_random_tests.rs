//! Two sessions, and two applications that do whatever comes to their mind. The
//! harness checks what always holds (`Invariants`): one end for each request and
//! each stream, and nothing behind it.

use std::collections::BTreeMap;
use std::time::Duration;

use rstest::rstest;
use sansio::Protocol;

use super::moq_session_test_common::*;
use crate::*;

use ControlMessage as Message;
use Role::{Client, Server};
use Version::{Draft18, Draft22};

const PER_STREAM: usize = 1_500;
const PER_SESSION: usize = 4_000;
/// The transport hands over this much at once, at most.
const MAX_PIECE: usize = 60;

#[derive(Default)]
struct Counts {
    objects: usize,
    datagrams: usize,
    done: usize,
    errors: usize,
    cancelled: usize,
    updates: usize,
    paused: usize,
    late: usize,
    blocked: usize,
    dropped: usize,
}

struct Random {
    pair: Pair,
    choices: Choices,
    /// For new names. Each is used once.
    next_id: u64,
    /// The group of each stream that we send, and its next object.
    streams: BTreeMap<DataStreamId, (u64, u64)>,
}

impl Random {
    fn new(version: Version, seed: u64) -> Self {
        let mut settings = MoQSettings::default();
        settings.setup_timeout = Duration::from_secs(10_000);
        settings.events.stats = true;
        settings.events.frames = true;
        let thresholds = &mut settings.buffering_thresholds;
        thresholds.per_stream_receive = PER_STREAM;
        thresholds.per_session_receive = PER_SESSION;
        thresholds.per_stream_send = PER_STREAM;
        thresholds.per_session_send = PER_SESSION;
        let mut choices = Choices::random(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15));
        let mut credit = || [choices.next(4) as u64, choices.next(4) as u64];
        let options = Options {
            settings,
            uni_credit: credit(),
            bidi_credit: credit(),
            ..Options::default()
        };
        let mut pair = Pair::new(version, options);
        pair.split = 1 + choices.next(MAX_PIECE);
        pair.window = [0, 100, 2_000, u64::MAX][choices.next(4)];
        pair.late_written = choices.next(2) == 0;
        pair.hold_acknowledgements = choices.next(8) == 0;
        Self {
            pair,
            choices,
            next_id: 0,
            streams: BTreeMap::new(),
        }
    }

    fn new_id(&mut self) -> u64 {
        self.next_id += 1;
        self.next_id
    }

    fn pick<T: Copy>(&mut self, items: &[T]) -> Option<T> {
        if items.is_empty() {
            return None;
        }
        Some(items[self.choices.next(items.len())])
    }

    fn location(&mut self) -> AbsoluteLocation {
        let group = self.choices.next(4) as u64;
        AbsoluteLocation::new(group, self.choices.next(4) as u64)
    }

    fn filter(&mut self) -> Option<LocationFilter> {
        let (one, two) = (self.location(), self.location());
        let (start, end) = (one.min(two), one.max(two));
        Some(match self.choices.next(10) {
            0 => LocationFilter::NextObject,
            1 => LocationFilter::RelativeStart(self.choices.next(3) as u64),
            2 => LocationFilter::AbsoluteStart(start),
            3 => LocationFilter::AbsoluteStartGroupEnd {
                start,
                end_group: end.group,
            },
            4 => LocationFilter::AbsoluteRange { start, end },
            _ => return None,
        })
    }

    fn largest(&mut self) -> Option<AbsoluteLocation> {
        (self.choices.next(2) == 0).then(|| self.location())
    }

    fn forward(&mut self) -> Option<bool> {
        [None, None, Some(true), Some(false)][self.choices.next(4)]
    }

    /// Most have none.
    fn timeout(&mut self) -> Option<Duration> {
        let millis = [0, 50, 500, 5_000].get(self.choices.next(12))?;
        Some(Duration::from_millis(*millis))
    }

    fn priority(&mut self) -> Option<u8> {
        [None, None, Some(1), Some(2)][self.choices.next(4)]
    }

    /// Of a track, or of the first object of a subgroup.
    fn timeout_properties(&mut self) -> Extensions {
        let timeouts = [
            (property::OBJECT_DELIVERY_TIMEOUT, self.timeout()),
            (property::SUBGROUP_DELIVERY_TIMEOUT, self.timeout()),
        ];
        let properties = timeouts.into_iter().filter_map(|(key, timeout)| {
            let millis = timeout?.as_millis() as u64;
            Some((key, PropertyValue::Integer(millis)))
        });
        encode_properties(properties).unwrap()
    }

    fn track(&mut self) -> FullTrackName {
        track(["a", "b", "c"][self.choices.next(3)])
    }

    /// One thing that an application does. Much of it is wrong, and then it has
    /// no effect.
    fn act(&mut self, role: Role) {
        let open = self.pair.end(role).open();
        match self.choices.next(40) {
            0 => {
                let mut subscribe = SubscribeRequest::new(self.track());
                subscribe.params.filter = self.filter();
                subscribe.params.forward = self.forward();
                subscribe.params.priority = self.priority();
                subscribe.params.object_delivery_timeout = self.timeout();
                subscribe.params.subgroup_delivery_timeout = self.timeout();
                let id = RequestId::Local(self.new_id());
                let _ = self.pair.control(role, id, Message::Subscribe(subscribe));
            }
            1 => {
                let mut publish = PublishRequest::new(self.track());
                publish.largest = self.largest();
                publish.params.forward = self.forward();
                if self.pair.version == Draft22 {
                    publish.params.filter = self.filter();
                }
                let id = RequestId::Local(self.new_id());
                let _ = self.pair.control(role, id, Message::Publish(publish));
            }
            2..8 => {
                if let Some((id, kind)) = self.pick(&open) {
                    let answer = self.answer(kind);
                    let _ = self.pair.control(role, id, answer);
                }
            }
            8 if self.choices.next(3) == 0 => {
                if let Some((id, _)) = self.pick(&open) {
                    let _ = self.pair.cancel(role, id);
                }
            }
            9 | 10 => {
                if let Some((existing, _)) = self.pick(&open) {
                    let mut params = RequestUpdateParameters::default();
                    params.filter = self.filter();
                    params.forward = self.forward();
                    params.priority = self.priority();
                    params.object_delivery_timeout = self.timeout();
                    params.subgroup_delivery_timeout = self.timeout();
                    let update = RequestUpdate::new(existing, params);
                    let id = RequestId::Local(self.new_id());
                    let _ = self.pair.control(role, id, Message::RequestUpdate(update));
                }
            }
            11 | 12 => {
                if let Some((request_id, _)) = self.pick(&open) {
                    let states = [FlowControlState::Blocked, FlowControlState::Unblocked];
                    let state = states[self.choices.next(2)];
                    let command = Command::FlowControl { request_id, state };
                    let _ = self.pair.command(role, command);
                }
            }
            13 => {
                let sending = self.pair.end(role).sending();
                if let Some((request_id, data_stream_id)) = self.pick(&sending) {
                    let complete = Command::SubgroupComplete {
                        request_id,
                        data_stream_id,
                        at: self.pair.now,
                    };
                    self.pair.command(role, complete).unwrap();
                }
            }
            _ => self.write(role, &open),
        }
    }

    fn answer(&mut self, kind: Kind) -> Message {
        if self.choices.next(8) == 0 {
            return refused(RequestErrorCode::UNAUTHORIZED);
        }
        let largest = self.largest();
        match kind {
            Kind::Publisher => {
                let mut ok = SubscribeOk::default();
                ok.largest = largest;
                ok.extensions = self.timeout_properties();
                Message::SubscribeOk(ok)
            }
            Kind::Subscriber => {
                let mut ok = PublishOk::default();
                ok.params.filter = self.filter();
                ok.params.forward = self.forward();
                ok.params.priority = self.priority();
                ok.params.object_delivery_timeout = self.timeout();
                Message::PublishOk(ok)
            }
            Kind::Update => {
                let mut ok = RequestUpdateOk::default();
                ok.largest = largest;
                Message::RequestUpdateOk(ok)
            }
        }
    }

    fn write(&mut self, role: Role, open: &[(RequestId, Kind)]) {
        let now = self.pair.now;
        let sending = self.pair.end(role).sending();
        let location = self.location();
        let choice = self.choices.next(12);
        if choice < 3 {
            let Some((id, _)) = self.pick(open) else {
                return;
            };
            let stream = DataStreamId::new(self.new_id());
            let item = match (choice, self.choices.next(4)) {
                (0, 0) => track_ended(),
                (0, _) => datagram(location.group, location.object, "datagram", now),
                _ => {
                    self.streams.insert(stream, (location.group, 0));
                    begin(stream, location.group)
                }
            };
            let _ = self.pair.write(role, id, item);
            return;
        }
        let Some((id, stream)) = self.pick(&sending) else {
            return;
        };
        match choice {
            3 if self.choices.next(2) == 0 => {
                let _ = self.pair.write(role, id, end_of_subgroup(stream));
            }
            4 if self.choices.next(4) == 0 => {
                let reset = TrackItem::Reset {
                    data_stream_id: stream,
                    code: CANCELLED,
                };
                let _ = self.pair.write(role, id, reset);
            }
            _ => {
                let length = self.choices.next(300);
                let Some((group, next)) = self.streams.get_mut(&stream) else {
                    return;
                };
                *next += 1 + self.choices.next(8) as u64 / 7;
                let (group, object_id) = (*group, *next - 1);
                // Some objects come late.
                let age = [0, 0, 0, 20, 200][self.choices.next(5)];
                let at = now.checked_sub(Duration::from_millis(age)).unwrap();
                let mut item = object(stream, group, object_id, length as u64, at);
                if let TrackItem::BeginObject { header, .. } = &mut item
                    && self.choices.next(4) == 0
                {
                    header.extensions = self.timeout_properties();
                }
                if self.pair.write(role, id, item).is_ok() {
                    // Now and then, the object stays incomplete.
                    let is_complete = self.choices.next(16) > 0;
                    let len = if is_complete { length } else { length / 2 };
                    let payload = payload(stream, &vec![b'x'; len]);
                    let _ = self.pair.write(role, id, payload);
                }
            }
        }
    }

    fn step(&mut self) {
        let role = self.pick(&ROLES).unwrap();
        match self.choices.next(40) {
            0..14 => self.act(role),
            14 => self.pair.give_credit(role, 2),
            15 => self.pair.give_bidi_credit(role, 1),
            16 => {
                let reads = self.choices.next(3) > 0;
                self.pair.set_reads(role, reads);
            }
            17 => {
                self.pair.lose_datagram(role);
                self.pair.window = [0, 100, 2_000, u64::MAX][self.choices.next(4)];
            }
            18 => {
                let time = [10, 100, 3_000][self.choices.next(3)];
                self.pair.wait(Duration::from_millis(time));
                for end in &mut self.pair.ends {
                    let timeout = end.session.poll_timeout();
                    assert!(timeout.is_none_or(|timeout| timeout > self.pair.now));
                }
            }
            _ => {
                self.pair.step(&mut self.choices);
            }
        }
        for end in &self.pair.ends {
            let (unsent, received) = end.session.buffered_bytes();
            assert!(unsent <= PER_SESSION, "{unsent}");
            // A stream with nothing in front of the application may always read
            // one piece. In the worst case, that is all small objects.
            let streams = 60;
            let limit = PER_SESSION + streams * MAX_PIECE * 64 / 2;
            assert!(received <= limit, "{received}");
        }
    }

    fn count(&mut self, counts: &mut Counts) {
        for end in &self.pair.ends {
            for data in &end.data {
                match &data.item {
                    TrackItem::BeginObject { .. } => counts.objects += 1,
                    TrackItem::Datagram { .. } => counts.datagrams += 1,
                    TrackItem::PublishDone(_) => counts.done += 1,
                    _ => {}
                }
            }
            for event in &end.optional {
                if let Event::PublisherStats {
                    event: MoQStatsEvent::DatagramDropped,
                    ..
                } = event
                {
                    counts.dropped += 1;
                }
            }
            for event in &end.events {
                match event {
                    Event::Control { message, .. } => match message {
                        Message::RequestError(_) => counts.errors += 1,
                        Message::RequestUpdateOk(_) => counts.updates += 1,
                        _ => {}
                    },
                    Event::Cancel { .. } => counts.cancelled += 1,
                    Event::DeliveryCancelled { code, .. }
                        if *code == ResetStreamErrorCode::DELIVERY_TIMEOUT =>
                    {
                        counts.late += 1;
                    }
                    Event::FlowControl {
                        state: FlowControlState::Blocked,
                        ..
                    } => counts.blocked += 1,
                    _ => {}
                }
            }
        }
    }
}

#[rstest]
fn random_applications(
    #[values(Draft18, Draft22)] version: Version,
    #[values(0, 1, 2, 3)] part: u64,
) {
    let rounds = std::env::var("MOQP_FUZZ_ROUNDS").map_or(400, |rounds| rounds.parse().unwrap());
    let mut counts = Counts::default();
    for round in 0..rounds {
        let mut random = Random::new(version, 4 * round + part + 1);
        for _ in 0..800 {
            random.step();
        }
        for role in ROLES {
            random.pair.set_reads(role, true);
        }
        random.pair.window = u64::MAX;
        random.pair.hold_acknowledgements = false;
        let closes = random.choices.next(4) == 0;
        if closes {
            // With everything open.
            let close = Command::Close {
                code: SessionCloseErrorCode::INTERNAL_ERROR,
                reason: String::new(),
            };
            random.pair.command(Client, close).unwrap();
            random.pair.run(&mut random.choices);
            for end in &random.pair.ends {
                assert!(end.closed().is_some());
                assert_eq!(end.session.leftovers(), []);
            }
        } else {
            // Nobody has broken a rule, so everything can be brought to its end.
            for role in ROLES {
                random.pair.give_credit(role, 1_000);
                random.pair.give_bidi_credit(role, 1_000);
            }
            random.pair.run(&mut random.choices);
            for role in [Server, Client] {
                // Everything is through, so nobody has to wait any more.
                let end = random.pair.end(role);
                for (id, stream) in end.sending() {
                    assert!(end.is_unblocked(id, stream), "{id:?} {stream:?}");
                }
                for (id, kind) in random.pair.end(role).open() {
                    if kind != Kind::Update {
                        random.pair.cancel(role, id).unwrap();
                    }
                }
                for (id, stream) in random.pair.end(role).sending() {
                    let reset = TrackItem::Reset {
                        data_stream_id: stream,
                        code: CANCELLED,
                    };
                    random.pair.write(role, id, reset).unwrap();
                }
            }
            for _ in 0..3 {
                random.pair.run(&mut random.choices);
                random.pair.wait(Duration::from_secs(2));
            }
            random.pair.assert_clean();
            for end in &mut random.pair.ends {
                assert_eq!(end.session.poll_timeout(), None);
            }
        }
        random.count(&mut counts);
        counts.paused += random.pair.pauses;
    }
    // The test is worth something only if all of it has happened.
    let Counts {
        objects,
        datagrams,
        done,
        errors,
        cancelled,
        updates,
        paused,
        late,
        blocked,
        dropped,
    } = counts;
    let rounds = rounds as usize;
    let all = [
        objects, datagrams, done, errors, cancelled, updates, paused, late, blocked, dropped,
    ];
    assert!(all.iter().all(|count| *count > rounds / 20), "{all:?}");
    assert!(objects > 8 * rounds, "{objects}");
}
