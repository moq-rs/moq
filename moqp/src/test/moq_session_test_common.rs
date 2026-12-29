//! Two sessions and a transport between them that a test controls: the order of
//! the streams, credit, the size of the pieces, acknowledgements and time.
//!
//! It also checks what every adapter relies on, at every step.

use std::collections::{BTreeMap, VecDeque};
use std::time::{Duration, Instant};

use bytes::{Bytes, BytesMut};
use sansio::Protocol;

use crate::moq_framer::{Frame, StreamContext, write_frame};
use crate::*;

pub(super) const ROLES: [Role; 2] = [Role::Client, Role::Server];

pub(super) fn index(role: Role) -> usize {
    match role {
        Role::Client => 0,
        Role::Server => 1,
    }
}

pub(super) fn other(role: Role) -> Role {
    ROLES[1 - index(role)]
}

pub(super) fn encoded(version: Version, frame: Frame) -> Bytes {
    let mut buf = BytesMut::new();
    write_frame(&mut buf, version, StreamContext::None, frame).unwrap();
    buf.freeze()
}

pub(super) fn subscribe(version: Version, request_id: u64) -> Bytes {
    let name = FullTrackName::new(TrackNamespace::new(["a"]), "b");
    let subscribe = SubscribeRequest::new(name);
    encoded(
        version,
        Frame::Subscribe {
            request_id,
            subscribe,
        },
    )
}

// ---------------------------------------------------------------------------
// Which step comes next

/// Makes the choices of one run. `Orders` goes through all of them.
#[derive(Debug, Default)]
pub(super) struct Choices {
    script: Vec<usize>,
    /// What was chosen, and out of how many.
    made: Vec<(usize, usize)>,
    /// Choose at random, from this state.
    random: Option<u64>,
}

impl Choices {
    pub(super) fn random(seed: u64) -> Self {
        Self {
            random: Some(seed | 1),
            ..Self::default()
        }
    }

    pub(super) fn next(&mut self, count: usize) -> usize {
        assert!(count > 0);
        if let Some(state) = &mut self.random {
            *state ^= *state << 13;
            *state ^= *state >> 7;
            *state ^= *state << 17;
            return (*state % count as u64) as usize;
        }
        let choice = self.script.get(self.made.len()).copied().unwrap_or(0);
        self.made.push((choice, count));
        choice
    }
}

/// Runs a test once for every sequence of choices. Returns how many there were.
pub(super) fn for_every_order(mut test: impl FnMut(&mut Choices)) -> usize {
    let mut choices = Choices::default();
    for run in 1.. {
        assert!(run < 200_000, "too many orders for one test");
        test(&mut choices);
        // The last choice that has another value takes it; what follows restarts.
        let mut made = std::mem::take(&mut choices.made);
        while made
            .last()
            .is_some_and(|(choice, count)| choice + 1 == *count)
        {
            made.pop();
        }
        let Some((last, _)) = made.last_mut() else {
            return run;
        };
        *last += 1;
        choices.script = made.iter().map(|(choice, _)| *choice).collect();
    }
    unreachable!()
}

// ---------------------------------------------------------------------------
// One side

#[derive(Debug)]
pub(super) struct Endpoint {
    pub(super) session: MoQSession,
    /// All but the optional ones, which are in `optional`.
    pub(super) events: Vec<Event>,
    pub(super) optional: Vec<Event>,
    /// What we asked the transport to close with.
    pub(super) close: Option<(SessionCloseErrorCode, String)>,
    pub(super) uni_credit: u64,
    last_output: Instant,
}

impl Endpoint {
    pub(super) fn new(session: MoQSession, now: Instant) -> Self {
        Self {
            session,
            events: Vec::new(),
            optional: Vec::new(),
            close: None,
            uni_credit: 0,
            last_output: now,
        }
    }

    pub(super) fn closed(&self) -> Option<(SessionCloseErrorCode, bool)> {
        match self.events.last() {
            Some(Event::Closed { code, by_peer }) => Some((*code, *by_peer)),
            _ => None,
        }
    }

    fn check_time(&mut self, now: Instant, present: Instant) {
        assert!(self.last_output <= now && now <= present, "{now:?}");
        self.last_output = now;
    }

    /// Everything that waits: actions, and events in `events` and `optional`.
    pub(super) fn poll(&mut self, present: Instant) -> Vec<TransportAction> {
        let mut actions = Vec::new();
        while let Some(action) = self.session.poll_write() {
            assert!(self.close.is_none(), "an action after CloseSession");
            assert!(self.last_output <= action.now && action.now <= present);
            match &action.message {
                TransportAction::CloseSession { code, reason } => {
                    self.close = Some((*code, reason.clone()));
                }
                TransportAction::CreateUniStream { .. } => {
                    self.uni_credit = self.uni_credit.checked_sub(1).expect("no credit");
                }
                _ => {}
            }
            actions.push(action.message);
        }
        while let Some(event) = self.session.poll_event() {
            assert_eq!(self.closed(), None, "{event:?} after `Closed`");
            self.check_time(event.now, present);
            match event.message {
                Event::PublisherStats { .. }
                | Event::SubscriberStats { .. }
                | Event::Frame { .. }
                | Event::Lost { .. } => self.optional.push(event.message),
                message => self.events.push(message),
            }
        }
        assert_eq!(self.session.poll_read(), None);
        actions
    }
}

// ---------------------------------------------------------------------------
// The pair

/// One direction of a stream, on its way.
#[derive(Debug, Default)]
struct Half {
    data: VecDeque<u8>,
    fin: bool,
    reset: Option<ResetStreamErrorCode>,
    stop: Option<ResetStreamErrorCode>,
    /// The receiver stopped reading.
    paused: bool,
    /// FIN or reset was sent.
    ended: bool,
    /// FIN or reset has arrived, or the receiver does not want more.
    done: bool,
    acknowledge: bool,
}

#[derive(Debug)]
struct Stream {
    opener: Role,
    bidi: bool,
    /// The name of the stream on the side that opened it.
    local: StreamId,
    announced: bool,
    /// By the side that sends.
    halves: [Half; 2],
}

/// Something that may happen next.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Step {
    Data(u64, Role),
    Reset(u64, Role),
    /// STOP_SENDING for the half that this side sends.
    Stop(u64, Role),
    Acknowledge(u64, Role),
    /// This side learns that the connection is closed.
    End(Role),
}

pub(super) struct Pair {
    pub(super) version: Version,
    pub(super) now: Instant,
    pub(super) ends: [Endpoint; 2],
    streams: BTreeMap<u64, Stream>,
    end: Option<(Role, SessionCloseErrorCode)>,
    /// Bytes that arrive at once. 0: all that there are.
    pub(super) split: usize,
    pub(super) hold_acknowledgements: bool,
}

#[derive(Debug, Clone, Copy)]
pub(super) struct Options {
    pub(super) settings: MoQSettings,
    pub(super) transport_type: TransportType,
    /// For the client and the server, at the start.
    pub(super) uni_credit: [u64; 2],
}

impl Default for Options {
    fn default() -> Self {
        Self {
            settings: MoQSettings::default(),
            transport_type: TransportType::Quic,
            uni_credit: [10, 10],
        }
    }
}

impl Pair {
    pub(super) fn new(version: Version, options: Options) -> Self {
        let now = Instant::now();
        let ends = ROLES.map(|role| {
            let session = MoQSession::new(
                now,
                version,
                role,
                options.transport_type,
                Setup::default(),
                options.settings,
            );
            Endpoint::new(session.unwrap(), now)
        });
        let mut pair = Self {
            version,
            now,
            ends,
            streams: BTreeMap::new(),
            end: None,
            split: 0,
            hold_acknowledgements: false,
        };
        for role in ROLES {
            pair.give_credit(role, options.uni_credit[index(role)]);
        }
        pair
    }

    /// Both sides have finished the setup.
    pub(super) fn connected(version: Version, options: Options) -> Self {
        let mut pair = Self::new(version, options);
        pair.run(&mut Choices::default());
        for end in &pair.ends {
            assert!(matches!(end.events[..], [Event::Setup(_)]));
            assert_eq!(end.close, None);
        }
        pair
    }

    pub(super) fn end(&mut self, role: Role) -> &mut Endpoint {
        &mut self.ends[index(role)]
    }

    pub(super) fn give_credit(&mut self, role: Role, additional: u64) {
        self.end(role).uni_credit += additional;
        if additional > 0 {
            self.input(role, TransportInput::UniStreamCredit { additional });
        }
    }

    pub(super) fn input(&mut self, role: Role, input: TransportInput) {
        let input = Timed::new(self.now, input);
        self.end(role).session.handle_read(input).unwrap();
        self.collect(role);
    }

    pub(super) fn command(&mut self, role: Role, command: Command) -> Result<(), Error> {
        let command = Timed::new(self.now, command);
        let result = self.end(role).session.handle_event(command);
        self.collect(role);
        result
    }

    /// Time passes for both.
    pub(super) fn wait(&mut self, time: Duration) {
        self.now += time;
        for role in ROLES {
            let now = self.now;
            self.end(role).session.handle_timeout(now).unwrap();
            self.collect(role);
        }
    }

    /// A stream that the session of this side knows nothing of. It cannot make
    /// requests yet, and never does anything wrong.
    pub(super) fn open_raw(&mut self, role: Role, bidi: bool, data: &[u8], fin: bool) -> u64 {
        let id = self.streams.len() as u64;
        let local = StreamId::Local(1000 + id);
        self.open(role, bidi, local);
        self.write_raw(id, role, data, fin);
        id
    }

    pub(super) fn write_raw(&mut self, id: u64, role: Role, data: &[u8], fin: bool) {
        let half = self.half(id, role);
        assert!(!half.ended);
        half.data.extend(data);
        half.fin |= fin;
        half.ended |= fin;
    }

    /// What this side sent on the stream, and whether it ended it.
    pub(super) fn unread(&mut self, id: u64, role: Role) -> (Vec<u8>, bool) {
        let half = self.half(id, role);
        (half.data.iter().copied().collect(), half.fin)
    }

    fn open(&mut self, opener: Role, bidi: bool, local: StreamId) {
        let stream = Stream {
            opener,
            bidi,
            local,
            announced: false,
            halves: Default::default(),
        };
        self.streams.insert(self.streams.len() as u64, stream);
    }

    fn half(&mut self, id: u64, sender: Role) -> &mut Half {
        &mut self.streams.get_mut(&id).unwrap().halves[index(sender)]
    }

    /// The stream as `role` names it.
    fn name(&self, id: u64, role: Role) -> StreamId {
        let stream = &self.streams[&id];
        if stream.opener == role {
            stream.local
        } else {
            StreamId::Peer(id)
        }
    }

    fn find(&self, role: Role, stream_id: StreamId) -> u64 {
        let find = |id: &&u64| self.name(**id, role) == stream_id;
        *self.streams.keys().find(find).expect("an unknown stream")
    }

    fn collect(&mut self, role: Role) {
        let now = self.now;
        for action in self.end(role).poll(now) {
            if self.end.is_some() {
                continue; // The connection is gone.
            }
            match action {
                TransportAction::CreateUniStream { stream_id, .. } => {
                    self.open(role, false, stream_id);
                }
                TransportAction::CreateBidiStream { stream_id, .. } => {
                    self.open(role, true, stream_id);
                }
                TransportAction::WriteStreamData {
                    stream_id,
                    data,
                    fin,
                } => {
                    let id = self.find(role, stream_id);
                    let stream = &self.streams[&id];
                    assert!(stream.bidi || stream.opener == role);
                    self.write_raw(id, role, &data, fin);
                }
                TransportAction::ResetStream { stream_id, code } => {
                    let id = self.find(role, stream_id);
                    let half = self.half(id, role);
                    if !half.done {
                        half.reset = Some(code);
                        half.ended = true;
                    }
                }
                TransportAction::StopSending { stream_id, code } => {
                    let id = self.find(role, stream_id);
                    let half = self.half(id, other(role));
                    if !half.done {
                        half.stop = Some(code);
                        half.done = true;
                    }
                }
                TransportAction::SetReadable { stream_id, enabled } => {
                    let id = self.find(role, stream_id);
                    self.half(id, other(role)).paused = !enabled;
                }
                // Closing throws away all that is under way, as QUIC does.
                TransportAction::CloseSession { code, .. } => {
                    self.streams.clear();
                    self.end = Some((other(role), code));
                }
                TransportAction::SetPriority { .. } | TransportAction::SendDatagram(_) => {}
            }
        }
    }

    fn steps(&self) -> Vec<Step> {
        if let Some((role, _)) = self.end {
            let is_closed = self.ends[index(role)].closed().is_some();
            return if is_closed {
                vec![]
            } else {
                vec![Step::End(role)]
            };
        }
        let mut steps = Vec::new();
        for (id, stream) in &self.streams {
            for sender in ROLES {
                let half = &stream.halves[index(sender)];
                if half.reset.is_some() && !half.done {
                    steps.push(Step::Reset(*id, sender));
                } else if !half.done && !half.paused && (!half.data.is_empty() || half.fin) {
                    steps.push(Step::Data(*id, sender));
                }
                if half.stop.is_some() {
                    steps.push(Step::Stop(*id, sender));
                }
                if half.acknowledge && !self.hold_acknowledgements {
                    steps.push(Step::Acknowledge(*id, sender));
                }
            }
        }
        steps
    }

    /// `false`: nothing is under way.
    pub(super) fn step(&mut self, choices: &mut Choices) -> bool {
        let steps = self.steps();
        if steps.is_empty() {
            return false;
        }
        match steps[choices.next(steps.len())] {
            Step::Data(id, sender) => {
                let receiver = other(sender);
                self.announce(id, receiver);
                let split = self.split;
                let half = self.half(id, sender);
                let len = match split {
                    0 => half.data.len(),
                    split => split.min(half.data.len()),
                };
                let data = half.data.drain(..len).collect();
                let fin = half.fin && half.data.is_empty();
                half.done = fin;
                half.acknowledge = fin;
                let stream_id = self.name(id, receiver);
                let input = TransportInput::StreamData {
                    stream_id,
                    data,
                    fin,
                };
                self.input(receiver, input);
            }
            Step::Reset(id, sender) => {
                let receiver = other(sender);
                self.announce(id, receiver);
                let half = self.half(id, sender);
                let code = half.reset.take().unwrap();
                half.done = true;
                let stream_id = self.name(id, receiver);
                self.input(receiver, TransportInput::ResetStream { stream_id, code });
            }
            Step::Stop(id, sender) => {
                let code = self.half(id, sender).stop.take().unwrap();
                let stream_id = self.name(id, sender);
                self.input(sender, TransportInput::StopSending { stream_id, code });
            }
            Step::Acknowledge(id, sender) => {
                self.half(id, sender).acknowledge = false;
                let stream_id = self.name(id, sender);
                self.input(sender, TransportInput::Finished { stream_id });
            }
            Step::End(role) => {
                let code = self.end.map(|(_, code)| code);
                self.input(role, TransportInput::SessionEnd { code });
            }
        }
        true
    }

    fn announce(&mut self, id: u64, receiver: Role) {
        let stream = self.streams.get_mut(&id).unwrap();
        if stream.opener == receiver || std::mem::replace(&mut stream.announced, true) {
            return;
        }
        let stream_id = StreamId::Peer(id);
        let input = if stream.bidi {
            TransportInput::NewBidiStream { stream_id }
        } else {
            TransportInput::NewUniStream { stream_id }
        };
        self.input(receiver, input);
    }

    /// Until nothing is under way.
    pub(super) fn run(&mut self, choices: &mut Choices) {
        while self.step(choices) {}
    }
}
