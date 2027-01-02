//! Two sessions, and two applications that do whatever comes to their mind. The
//! harness checks what always holds (`Invariants`): one end for each request and
//! each stream, and nothing behind it.

use std::collections::BTreeMap;
use std::time::Duration;

use rstest::rstest;
use sansio::Protocol;

use super::is_api_error;
use super::moq_session_test_common::*;
use crate::code::{RequestErrorCode, ResetStreamErrorCode, SessionCloseErrorCode};
use crate::filter::{LocationFilter, RangeFilter, RangeFilterType};
use crate::message::{
    ControlMessage, Fetch, FetchOk, Goaway, Namespace, NamespaceDone, PublishBlocked,
    PublishNamespace, PublishNamespaceOk, PublishOk, PublishRequest, PublishStateNotify,
    RequestUpdate, RequestUpdateOk, SubscribeNamespace, SubscribeNamespaceOk, SubscribeOk,
    SubscribeRequest, SubscribeTracks, SubscribeTracksOk, TrackStatus, TrackStatusOk,
};
use crate::object::{DataStreamId, TrackItem};
use crate::parameter::{
    FillParameters, GroupOrder, RequestUpdateParameters, SubscribeTracksParameters,
};
use crate::property::{Extensions, PropertyValue, encode_properties};
use crate::settings::MoQSettings;
use crate::stats::MoQStatsEvent;
use crate::track::{AbsoluteLocation, FullTrackName, TrackNamespace};
use crate::transport::FlowControlState;
use crate::{Command, Event, RequestId, Role, Version, property};

use ControlMessage as Message;
use Role::{Client, Server};
use Version::{Draft18, Draft22};

const PER_STREAM: usize = 1_500;
const PER_SESSION: usize = 4_000;
/// For what has arrived. Above it is the limit of the session, or the other way around.
const PER_TRACK: [usize; 2] = [1_000, 256 << 10];
/// Of messages on a request stream. They are small here.
const PER_REQUEST: [u64; 2] = [60, 10];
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
    fetches: usize,
    fills: usize,
    gaps: usize,
    failed_fetches: usize,
    statuses: usize,
    notifications: usize,
    goaways: usize,
    namespaces: usize,
    namespaces_done: usize,
    blocked_tracks: usize,
    finished: usize,
    given_up: usize,
    behind: usize,
}

pub(super) struct Random {
    pub(super) pair: Pair,
    pub(super) choices: Choices,
    /// The host is slow: a session hears of a timeout long after it was due.
    pub(super) late_timeouts: bool,
    /// The applications do not always ask for events. Only a few may wait.
    may_ignore_events: bool,
    /// For new names. Each is used once.
    next_id: u64,
    /// The group of each stream that we send, and its next object.
    streams: BTreeMap<DataStreamId, (u64, u64)>,
    /// Updates of the peer that ask for a fill, and their subscriptions.
    fills: [Vec<(RequestId, RequestId)>; 2],
    seen: [usize; 2],
    /// Steps after which the messages of a request were above the lower limit.
    behind: usize,
}

impl Random {
    pub(super) fn new(version: Version, seed: u64) -> Self {
        Self::with(version, seed, |_| {})
    }

    fn with(version: Version, seed: u64, change: impl FnOnce(&mut MoQSettings)) -> Self {
        let mut settings = MoQSettings::default().with_setup_timeout(Duration::from_secs(10_000));
        if seed % 8 < 4 {
            settings.max_unread_streams = 0;
            settings.unread_stream_timeout = Duration::from_millis(50);
        }
        settings.events.stats = true;
        settings.events.frames = true;
        let thresholds = &mut settings.buffering_thresholds;
        thresholds.per_stream_receive = PER_STREAM;
        thresholds.per_request_receive = PER_TRACK[seed as usize / 2 % 2];
        thresholds.per_session_receive = PER_SESSION;
        thresholds.per_stream_send = PER_STREAM;
        thresholds.per_session_send = PER_SESSION;
        change(&mut settings);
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
            late_timeouts: false,
            may_ignore_events: false,
            next_id: 0,
            streams: BTreeMap::new(),
            fills: Default::default(),
            seen: [0; 2],
            behind: 0,
        }
    }

    /// Each request has an owner that takes its output.
    pub(super) fn take_by_request(&mut self) {
        for end in &mut self.pair.ends {
            let seed = self.choices.next(1 << 30) as u64;
            end.take_by_request(Choices::random(seed + 1));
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

    /// Of objects. Only draft 22 has them. Most have none.
    fn range_filters(&mut self) -> Vec<RangeFilter> {
        if self.pair.version == Draft18 || self.choices.next(3) > 0 {
            return Vec::new();
        }
        let start = self.choices.next(4) as u64;
        let set_id = self.choices.next(2) as u8;
        let ids = RangeFilter::object_id(set_id, [start..=start + 1, start + 3..=u64::MAX]);
        // Every subgroup here is the first one.
        let subgroups = RangeFilter::subgroup(0, [start / 3..=9]);
        let mut filters = vec![ids.unwrap(), subgroups.unwrap()];
        if self.choices.next(3) == 0 {
            let types = [RangeFilterType::ObjectId, RangeFilterType::Subgroup];
            filters = types.map(RangeFilter::remove).to_vec();
        }
        filters.truncate(1 + self.choices.next(2));
        filters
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

    fn group_order(&mut self) -> Option<GroupOrder> {
        let orders = [GroupOrder::OldestFirst, GroupOrder::NewestFirst];
        orders.get(self.choices.next(4)).copied()
    }

    fn fill(&mut self) -> Option<FillParameters> {
        (self.choices.next(4) > 0).then(|| FillParameters {
            filter: self.filter(),
            priority: self.priority(),
            group_order: self.group_order(),
            range_filters: self.range_filters(),
            ..FillParameters::default()
        })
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

    /// Few of them, so that they often overlap.
    fn namespace(&mut self) -> TrackNamespace {
        let fields = (0..self.choices.next(3)).map(|_| ["a", "b"][self.choices.next(2)]);
        TrackNamespace::new(fields.collect::<Vec<_>>())
    }

    /// One thing that an application does. Much of it is wrong, and then it has
    /// no effect.
    fn act(&mut self, role: Role) {
        let open = self.pair.end(role).open();
        match self.choices.next(44) {
            0 => {
                let mut subscribe = SubscribeRequest::new(self.track());
                subscribe.params.filter = self.filter();
                subscribe.params.forward = self.forward();
                subscribe.params.priority = self.priority();
                subscribe.params.group_order = self.group_order();
                subscribe.params.fill = self.fill();
                subscribe.params.range_filters = self.range_filters();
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
                    let code = (self.choices.next(3) > 0).then_some(CANCELLED);
                    let cancel = Command::Cancel {
                        request_id: id,
                        code,
                    };
                    let _ = self.pair.command(role, cancel);
                }
            }
            9 | 10 => {
                if let Some((existing, _)) = self.pick(&open) {
                    let mut params = RequestUpdateParameters {
                        filter: self.filter(),
                        forward: self.forward(),
                        priority: self.priority(),
                        range_filters: self.range_filters(),
                        ..RequestUpdateParameters::default()
                    };
                    if self.pair.version == Draft22 {
                        params.fill = self.fill();
                    }
                    if self.choices.next(3) == 0 {
                        // Such a one can also change a FETCH.
                        params = RequestUpdateParameters::default();
                        params.priority = self.priority();
                    }
                    params.object_delivery_timeout = self.timeout();
                    params.subgroup_delivery_timeout = self.timeout();
                    if self.choices.next(3) == 0 {
                        params = RequestUpdateParameters::default();
                        params.track_namespace_prefix = Some(self.namespace());
                    }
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
                    // Only a stream of a FETCH cannot be complete.
                    if let Err(error) = self.pair.command(role, complete) {
                        assert!(is_api_error(&error), "{error:?}");
                    }
                }
            }
            14..16 => {
                let mut fetch = Fetch::new(self.track());
                fetch.params.filter = self.filter();
                fetch.params.priority = self.priority();
                fetch.params.group_order = self.group_order();
                fetch.params.range_filters = self.range_filters();
                let id = RequestId::Local(self.new_id());
                let _ = self.pair.control(role, id, Message::Fetch(fetch));
            }
            16 if self.choices.next(2) == 0 => {
                let status = TrackStatus::new(self.track());
                let id = RequestId::Local(self.new_id());
                let _ = self.pair.control(role, id, Message::TrackStatus(status));
            }
            17 => {
                if let Some((id, _)) = self.pick(&open) {
                    let notify = PublishStateNotify {
                        largest: self.largest(),
                        forward: self.forward(),
                        ..PublishStateNotify::default()
                    };
                    let message = Message::PublishStateNotify(notify);
                    let _ = self.pair.control(role, id, message);
                }
            }
            18 if self.choices.next(3) == 0 => {
                if let Some((id, _)) = self.pick(&open) {
                    let goaway = Goaway {
                        timeout: self.timeout(),
                        ..Goaway::default()
                    };
                    let _ = self.pair.control(role, id, Message::Goaway(goaway));
                }
            }
            19 => {
                let namespace = self.namespace();
                let message = match self.choices.next(3) {
                    0 => Message::PublishNamespace(PublishNamespace::new(namespace)),
                    1 => Message::SubscribeNamespace(SubscribeNamespace::new(namespace)),
                    _ => {
                        let subscribe = SubscribeTracks::new(namespace).with_params(
                            SubscribeTracksParameters::default()
                                .with_range_filters(self.range_filters()),
                        );
                        Message::SubscribeTracks(subscribe)
                    }
                };
                let id = RequestId::Local(self.new_id());
                let _ = self.pair.control(role, id, message);
            }
            20..23 => {
                let is_about_namespaces =
                    |kind| matches!(kind, Kind::SubscribeNamespace | Kind::SubscribeTracks);
                let open = open
                    .into_iter()
                    .filter(|(_, kind)| is_about_namespaces(*kind));
                if let Some((id, _)) = self.pick(&open.collect::<Vec<_>>()) {
                    let suffix = self.namespace();
                    for message in [
                        Message::Namespace(Namespace::new(suffix.clone())),
                        Message::NamespaceDone(NamespaceDone::new(suffix.clone())),
                        Message::PublishBlocked(PublishBlocked::new(suffix, "a")),
                    ] {
                        // The second one mostly takes back what is there.
                        if self.choices.next(2) == 0 {
                            let _ = self.pair.control(role, id, message);
                        }
                    }
                    if self.choices.next(8) == 0 {
                        let end = Command::Cancel {
                            request_id: id,
                            code: None,
                        };
                        let _ = self.pair.command(role, end);
                    }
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
                let ok = SubscribeOk {
                    largest,
                    extensions: self.timeout_properties(),
                    ..SubscribeOk::default()
                };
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
                let ok = RequestUpdateOk {
                    largest,
                    ..RequestUpdateOk::default()
                };
                Message::RequestUpdateOk(ok)
            }
            Kind::Fetch | Kind::ServedFetch => {
                Message::FetchOk(FetchOk::new(self.location(), false))
            }
            Kind::TrackStatus => {
                let ok = TrackStatusOk {
                    largest,
                    ..TrackStatusOk::default()
                };
                Message::TrackStatusOk(ok)
            }
            Kind::PublishNamespace => Message::PublishNamespaceOk(PublishNamespaceOk::default()),
            Kind::SubscribeNamespace => {
                Message::SubscribeNamespaceOk(SubscribeNamespaceOk::default())
            }
            Kind::SubscribeTracks => Message::SubscribeTracksOk(SubscribeTracksOk::default()),
        }
    }

    fn write(&mut self, role: Role, open: &[(RequestId, Kind)]) {
        let now = self.pair.now;
        let sending = self.pair.end(role).sending();
        let location = self.location();
        let choice = self.choices.next(12);
        if choice < 3 {
            let Some((id, kind)) = self.pick(open) else {
                return;
            };
            let stream = DataStreamId::new(self.new_id());
            let begin_fetch = match kind {
                Kind::ServedFetch => Some((
                    id,
                    TrackItem::BeginFetch {
                        data_stream_id: stream,
                    },
                )),
                Kind::Publisher if self.choices.next(4) > 0 => {
                    let begin = |update| TrackItem::BeginFill {
                        data_stream_id: stream,
                        update,
                    };
                    // That of the SUBSCRIBE first. Most have none.
                    if self.pair.write(role, id, begin(None)).is_ok() {
                        self.streams.insert(stream, (location.group, 0));
                        return;
                    }
                    let update = self.pick(&self.fills[index(role)].clone());
                    update.map(|(update, request)| (request, begin(Some(update))))
                }
                _ => None,
            };
            if let Some((id, item)) = begin_fetch
                && self.pair.write(role, id, item).is_ok()
            {
                self.streams.insert(stream, (location.group, 0));
                return;
            }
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
                if self.pair.write(role, id, end_of_subgroup(stream)).is_err() {
                    let end = TrackItem::EndOfFetch {
                        data_stream_id: stream,
                    };
                    let _ = self.pair.write(role, id, end);
                }
            }
            5 if self.choices.next(3) == 0 => {
                let gap = match self.choices.next(3) {
                    0 => TrackItem::EndOfNonExistentRange {
                        data_stream_id: stream,
                        end: location,
                    },
                    _ => TrackItem::EndOfUnknownRange {
                        data_stream_id: stream,
                        end: location,
                    },
                };
                if self.pair.write(role, id, gap).is_ok() {
                    self.streams
                        .insert(stream, (location.group, location.object + 1));
                }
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

    pub(super) fn step(&mut self) {
        let role = self.pick(&ROLES).unwrap();
        match self.choices.next(40) {
            0..14 => self.act(role),
            14 => self.pair.give_credit(role, 2),
            15 => self.pair.give_bidi_credit(role, 1),
            16 => {
                let reads = self.choices.next(3) > 0;
                self.pair.set_reads(role, reads);
                if self.may_ignore_events {
                    let takes_events = self.choices.next(3) > 0;
                    self.pair.set_takes_events(role, takes_events);
                }
            }
            17 => {
                self.pair.lose_datagram(role);
                self.pair.window = [0, 100, 2_000, u64::MAX][self.choices.next(4)];
            }
            18 => {
                let time = [10, 100, 3_000][self.choices.next(3)];
                let time = Duration::from_millis(time);
                if self.late_timeouts {
                    return match self.choices.next(3) {
                        0 => self.pair.handle_timeout(role),
                        _ => self.pair.let_time_pass(time),
                    };
                }
                self.pair.wait(time);
                for end in &mut self.pair.ends {
                    let timeout = end.session.poll_timeout();
                    assert!(timeout.is_none_or(|timeout| timeout > self.pair.now));
                }
            }
            _ => {
                self.pair.step(&mut self.choices);
            }
        }
        for role in ROLES {
            // Each event is looked at once.
            let seen = &mut self.seen[index(role)];
            for event in &self.pair.ends[index(role)].events[*seen..] {
                if let Event::Control {
                    request_id,
                    message: Message::RequestUpdate(update),
                } = event
                    && update.params.fill.is_some()
                {
                    self.fills[index(role)].push((*request_id, update.existing_request_id));
                }
            }
            *seen = self.pair.ends[index(role)].events.len();
        }
        self.behind += usize::from(self.pair.check_unwritten() > PER_REQUEST[1]);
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

    /// Nobody has broken a rule, so everything can be brought to its end.
    pub(super) fn end_everything(&mut self) {
        for role in ROLES {
            self.pair.give_credit(role, 1_000);
            self.pair.give_bidi_credit(role, 1_000);
        }
        self.pair.run(&mut self.choices);
        for role in [Server, Client] {
            // Everything is through, so nobody has to wait any more.
            let end = self.pair.end(role);
            for (id, stream) in end.sending() {
                assert!(end.is_unblocked(id, stream), "{id:?} {stream:?}");
            }
            for (id, kind) in self.pair.end(role).open() {
                if kind != Kind::Update {
                    self.pair.cancel(role, id).unwrap();
                }
            }
            for (id, stream) in self.pair.end(role).sending() {
                let reset = TrackItem::Reset {
                    data_stream_id: stream,
                    code: CANCELLED,
                };
                self.pair.write(role, id, reset).unwrap();
            }
        }
        for _ in 0..3 {
            self.pair.run(&mut self.choices);
            self.pair.wait(Duration::from_secs(2));
        }
        self.pair.assert_clean();
        for end in &mut self.pair.ends {
            assert_eq!(end.session.poll_timeout(), None);
        }
    }

    fn count(&mut self, counts: &mut Counts) {
        for end in &self.pair.ends {
            for data in &end.data {
                match &data.item {
                    TrackItem::BeginObject { .. } => counts.objects += 1,
                    TrackItem::Datagram { .. } => counts.datagrams += 1,
                    TrackItem::PublishDone(_) => counts.done += 1,
                    TrackItem::BeginFetch { .. } => counts.fetches += 1,
                    TrackItem::BeginFill { .. } => counts.fills += 1,
                    TrackItem::EndOfUnknownRange { .. }
                    | TrackItem::EndOfNonExistentRange { .. } => counts.gaps += 1,
                    _ => {}
                }
            }
            for event in &end.optional {
                match event {
                    Event::PublisherStats {
                        event: MoQStatsEvent::DatagramDropped,
                        ..
                    } => counts.dropped += 1,
                    Event::SubscriberStats {
                        event: MoQStatsEvent::FetchError(_),
                        ..
                    } => counts.failed_fetches += 1,
                    Event::SubscriberStats {
                        event: MoQStatsEvent::SubgroupReset { .. },
                        ..
                    } => counts.given_up += 1,
                    _ => {}
                }
            }
            for event in &end.events {
                match event {
                    Event::Control { message, .. } => match message {
                        Message::RequestError(_) => counts.errors += 1,
                        Message::Namespace(_) => counts.namespaces += 1,
                        Message::NamespaceDone(_) => counts.namespaces_done += 1,
                        Message::PublishBlocked(_) => counts.blocked_tracks += 1,
                        Message::RequestUpdateOk(_) => counts.updates += 1,
                        Message::TrackStatusOk(_) => counts.statuses += 1,
                        Message::PublishStateNotify(_) => counts.notifications += 1,
                        Message::Goaway(_) => counts.goaways += 1,
                        _ => {}
                    },
                    Event::Cancel { code: None, .. } => counts.finished += 1,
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
        if let Some(max) = PER_REQUEST.get(round as usize % 4) {
            random.pair.limit_unwritten(*max);
        }
        if round / 4 % 2 == 1 {
            random.take_by_request();
        }
        if round / 8 % 2 == 1 {
            random.may_ignore_events = true;
            random.pair.limit_events(4);
            for role in ROLES {
                random.pair.set_takes_events(role, true);
            }
        }
        for _ in 0..1_000 {
            random.step();
        }
        for role in ROLES {
            random.pair.set_reads(role, true);
            if random.may_ignore_events {
                random.pair.set_takes_events(role, true);
            }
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
            random.end_everything();
        }
        random.count(&mut counts);
        counts.paused += random.pair.pauses;
        counts.behind += random.behind;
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
        fetches,
        fills,
        gaps,
        failed_fetches,
        statuses,
        notifications,
        goaways,
        namespaces,
        namespaces_done,
        blocked_tracks,
        finished,
        given_up,
        behind,
    } = counts;
    let rounds = rounds as usize;
    let all = [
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
        fetches,
        fills,
        gaps,
        failed_fetches,
        statuses,
        goaways,
        namespaces,
        namespaces_done,
        blocked_tracks,
        finished,
        given_up,
        behind,
    ];
    assert_eq!(notifications > rounds / 20, version == Draft22);
    assert!(all.iter().all(|count| *count > rounds / 20), "{all:?}");
    assert!(objects > 7 * rounds, "{objects}");
}

/// Nobody waits at all, or for ever. Neither is too much for the clock.
#[rstest]
fn timeouts_of_any_length(
    #[values(Draft18, Draft22)] version: Version,
    #[values(Duration::ZERO, Duration::MAX)] timeout: Duration,
) {
    for seed in 1..=100 {
        let mut random = Random::with(version, seed, |settings| {
            let timeouts = [
                &mut settings.drain_flush_timeout,
                &mut settings.request_timeout,
                &mut settings.unknown_alias_timeout,
                &mut settings.unread_stream_timeout,
                &mut settings.publish_done_stream_count_timeout,
                &mut settings.max_publish_done_timeout,
                &mut settings.joining_fetch_timeout,
            ];
            for each in timeouts {
                *each = timeout;
            }
            if timeout > settings.setup_timeout {
                settings.setup_timeout = timeout; // At zero, there would be no session.
            }
        });
        for _ in 0..1_000 {
            random.step();
        }
        for end in &random.pair.ends {
            assert_eq!(end.closed(), None);
        }
        for role in ROLES {
            random.pair.set_reads(role, true);
        }
        let close = Command::Close {
            code: SessionCloseErrorCode::NO_ERROR,
            reason: String::new(),
        };
        random.pair.command(Client, close).unwrap();
        random.pair.run(&mut random.choices);
        for end in &random.pair.ends {
            assert_eq!(end.session.leftovers(), []);
        }
    }
}
