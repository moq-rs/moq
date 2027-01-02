//! The sessions of the relay: what their requests are about, and what goes to them.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::ops::Bound::{Excluded, Unbounded};

use moqp::code::RequestErrorCode;
use moqp::message::ControlMessage;
use moqp::object::{DataStreamId, TrackItem};
use moqp::track::TrackNamespace;
use moqp::{Command, RequestId, TrackData};

use super::fetches::FetchId;
use super::{RequestKey, SessionId, SessionMessage, TrackId, control, rejected};
use crate::SubscriberId;

/// So many commands and items go to one session before the next one has its turn. A FETCH out of the
/// cache could have many thousands.
pub(super) const ITEMS_PER_TURN: usize = 64;

/// What a request of a session is about.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Request {
    // Made by the peer, or an offer that we made.
    /// A SUBSCRIBE without an answer.
    Waiting(TrackId),
    Subscriber(TrackId, SubscriberId),
    Fetch(FetchId),
    /// It waits for the publisher's answer.
    TrackStatus,
    PublishNamespace(TrackNamespace),
    SubscribeNamespace,
    SubscribeTracks,

    // To or from a publisher.
    /// Our SUBSCRIBE, or a PUBLISH.
    Upstream(TrackId),
    UpstreamUpdate(TrackId),
    UpstreamFetch(FetchId),
    /// A TRACK_STATUS that we pass on, or that a FETCH needs.
    UpstreamStatus(StatusFor),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum StatusFor {
    Request(RequestKey),
    Fetch(FetchId),
}

/// Whose data goes to a session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Reader {
    Subscriber(TrackId, SubscriberId),
    Fetch(FetchId),
}

/// What a session gets next.
#[derive(Debug)]
pub(super) enum Next {
    Command(SessionMessage<Command>),
    /// This SUBSCRIBE_NAMESPACE has something to hear.
    News(RequestKey),
    /// The session had no room for it before.
    Again(SessionMessage<TrackData>),
    Read(SessionId, Reader),
}

/// A session, with what the relay knows of it.
#[derive(Debug, Default)]
struct Peer {
    requests: BTreeMap<RequestId, Request>,
    next_request: u64,
    /// It has sent GOAWAY, so it gets no new requests.
    is_going_away: bool,
    /// It could not take another stream. Any event may change that.
    is_full: bool,
    /// They go out before its data, because they can be the answer that the data needs.
    commands: VecDeque<Command>,
    /// Its SUBSCRIBE_NAMESPACEs that have something to hear. This comes behind the commands, and
    /// alternates with data, which does not need it.
    news: BTreeSet<RequestId>,
    /// News were the last that it got.
    had_news: bool,
    /// Who may have something to send.
    ready: BTreeSet<Reader>,
    /// Items that the session had no room for, and whether they wait for `Unblocked`.
    refused: BTreeMap<(RequestId, DataStreamId), (TrackItem, bool)>,
}

impl Peer {
    fn has_commands(&self) -> bool {
        !self.commands.is_empty() || !self.news.is_empty()
    }
}

/// All sessions.
#[derive(Debug, Default)]
pub(super) struct Peers {
    peers: BTreeMap<SessionId, Peer>,
    next_session: u64,
    /// In all sessions.
    num_commands: usize,
    /// Those that have commands or news.
    told: BTreeSet<SessionId>,
    /// The same ones, and those that are not full and have something to read.
    ready: BTreeSet<SessionId>,
    /// Whose turn it is, and how many items it may still have.
    turn: Option<(SessionId, usize)>,
}

impl Peers {
    pub(super) fn add(&mut self) -> SessionId {
        let session_id = SessionId(self.next_session);
        self.next_session += 1;
        self.peers.insert(session_id, Peer::default());
        session_id
    }

    /// The requests have to be gone already.
    pub(super) fn remove(&mut self, session_id: SessionId) {
        if let Some(peer) = self.peers.remove(&session_id) {
            self.num_commands -= peer.commands.len();
        }
        self.told.remove(&session_id);
        self.ready.remove(&session_id);
    }

    pub(super) fn ids(&self) -> Vec<SessionId> {
        self.peers.keys().copied().collect()
    }

    /// For tests: what is left.
    #[cfg(test)]
    pub(super) fn leftovers(&self) -> [(&'static str, usize); 4] {
        [
            ("sessions", self.peers.len()),
            ("commands", self.num_commands),
            ("sessions with commands", self.told.len()),
            ("ready sessions", self.ready.len()),
        ]
    }

    pub(super) fn set_going_away(&mut self, session_id: SessionId) {
        if let Some(peer) = self.peers.get_mut(&session_id) {
            peer.is_going_away = true;
        }
    }

    /// If it takes new requests.
    pub(super) fn is_usable(&self, session_id: SessionId) -> bool {
        let peer = self.peers.get(&session_id);
        peer.is_some_and(|peer| !peer.is_going_away)
    }

    // --- Requests

    pub(super) fn request(&self, key: RequestKey) -> Option<&Request> {
        self.peers.get(&key.0)?.requests.get(&key.1)
    }

    pub(super) fn first_request(&self, session_id: SessionId) -> Option<RequestId> {
        let requests = &self.peers.get(&session_id)?.requests;
        requests.first_key_value().map(|(id, _)| *id)
    }

    pub(super) fn set_request(&mut self, key: RequestKey, request: Request) {
        if let Some(peer) = self.peers.get_mut(&key.0) {
            peer.requests.insert(key.1, request);
        }
    }

    /// Nothing more goes there, and nothing that comes from there counts.
    pub(super) fn remove_request(&mut self, key: RequestKey) -> Option<Request> {
        let peer = self.peers.get_mut(&key.0)?;
        peer.refused.retain(|(id, _), _| *id != key.1);
        let request = peer.requests.remove(&key.1);
        self.set_news(key, false);
        request
    }

    /// A request of ours in this session.
    pub(super) fn send_request(
        &mut self,
        session_id: SessionId,
        what: Request,
        message: ControlMessage,
    ) -> RequestId {
        let peer = self.peers.entry(session_id).or_default();
        peer.next_request += 1;
        let request_id = RequestId::Local(peer.next_request);
        peer.requests.insert(request_id, what);
        self.command(session_id, control(request_id, message));
        request_id
    }

    // --- Commands

    pub(super) fn command(&mut self, session_id: SessionId, command: Command) {
        // If it is gone, nobody has to know.
        if let Some(peer) = self.peers.get_mut(&session_id) {
            peer.commands.push_back(command);
            self.num_commands += 1;
            self.told.insert(session_id);
            self.ready.insert(session_id);
        }
    }

    pub(super) fn answer(&mut self, key: RequestKey, message: ControlMessage) {
        self.command(key.0, control(key.1, message));
    }

    pub(super) fn reject(&mut self, key: RequestKey, code: RequestErrorCode, reason: &str) {
        self.answer(key, rejected(code, reason));
    }

    /// Whether this SUBSCRIBE_NAMESPACE has something to hear.
    pub(super) fn set_news(&mut self, key: RequestKey, has_news: bool) {
        let Some(peer) = self.peers.get_mut(&key.0) else {
            return;
        };
        if has_news {
            peer.news.insert(key.1);
            self.told.insert(key.0);
            self.ready.insert(key.0);
        } else if peer.news.remove(&key.1) && !peer.has_commands() {
            self.told.remove(&key.0);
        }
    }

    /// Without the news.
    pub(super) fn num_commands(&self) -> usize {
        self.num_commands
    }

    pub(super) fn commands(&self) -> impl Iterator<Item = &Command> {
        self.peers.values().flat_map(|peer| &peer.commands)
    }

    /// Of any session.
    pub(super) fn has_commands(&self) -> bool {
        !self.told.is_empty()
    }

    /// For a program that asks for commands and data apart.
    pub(super) fn poll_command(&mut self) -> Option<Next> {
        self.next_command(*self.told.first()?)
    }

    fn next_command(&mut self, session_id: SessionId) -> Option<Next> {
        let peer = self.peers.get_mut(&session_id)?;
        let Some(command) = peer.commands.pop_front() else {
            let request_id = *peer.news.first()?;
            peer.had_news = true;
            return Some(Next::News((session_id, request_id)));
        };
        self.num_commands -= 1;
        if !peer.has_commands() {
            self.told.remove(&session_id);
        }
        Some(Next::Command(SessionMessage::new(session_id, command)))
    }

    // --- Data

    /// It may have room for more streams.
    pub(super) fn has_room(&mut self, session_id: SessionId) {
        if let Some(peer) = self.peers.get_mut(&session_id) {
            peer.is_full = false;
            self.ready.insert(session_id);
        }
    }

    /// There may be something for it.
    pub(super) fn mark_ready(&mut self, session_id: SessionId, reader: Reader) {
        if let Some(peer) = self.peers.get_mut(&session_id) {
            peer.ready.insert(reader);
            if !peer.is_full {
                self.ready.insert(session_id);
            }
        }
    }

    /// There is nothing for it now.
    pub(super) fn mark_read(&mut self, session_id: SessionId, reader: Reader) {
        if let Some(peer) = self.peers.get_mut(&session_id) {
            peer.ready.remove(&reader);
        }
    }

    /// The sessions that are ready have their turns in a circle.
    fn next_session(&mut self) -> Option<SessionId> {
        if let Some((session_id, left)) = &mut self.turn
            && *left > 0
            && self.ready.contains(session_id)
        {
            *left -= 1;
            return Some(*session_id);
        }
        let after = self.turn.map_or(Unbounded, |(last, _)| Excluded(last));
        let mut behind = self.ready.range((after, Unbounded));
        let next = *behind.next().or_else(|| self.ready.first())?;
        self.turn = Some((next, ITEMS_PER_TURN - 1));
        Some(next)
    }

    /// Each session gets its commands before its data, and no session waits for the commands of the
    /// others.
    pub(super) fn poll_next(&mut self) -> Option<Next> {
        while let Some(session_id) = self.next_session() {
            let peer = self.peers.get_mut(&session_id);
            let is_for_data = peer
                .is_some_and(|peer| peer.commands.is_empty() && std::mem::take(&mut peer.had_news));
            let next = if is_for_data {
                let data = self.next_data(session_id);
                data.or_else(|| self.next_command(session_id))
            } else {
                let command = self.next_command(session_id);
                command.or_else(|| self.next_data(session_id))
            };
            if next.is_some() {
                return next;
            }
            self.ready.remove(&session_id);
        }
        None
    }

    fn next_data(&mut self, session_id: SessionId) -> Option<Next> {
        let peer = self.peers.get_mut(&session_id)?;
        if peer.is_full {
            return None;
        }
        let mut refused = peer.refused.iter();
        if let Some((key, _)) = refused.find(|(_, (_, is_blocked))| !is_blocked) {
            let key = *key;
            let (item, _) = peer.refused.remove(&key)?;
            let data = TrackData::new(key.0, item);
            return Some(Next::Again(SessionMessage::new(session_id, data)));
        }
        let reader = peer.ready.first()?;
        Some(Next::Read(session_id, *reader))
    }

    /// The session has had no room for this, so it comes again: a new stream when the session has
    /// room, the rest when the stream has.
    pub(super) fn refuse(&mut self, key: RequestKey, stream: DataStreamId, item: TrackItem) {
        if let Some(peer) = self.peers.get_mut(&key.0) {
            let is_begin = begins_stream(&item);
            peer.is_full |= is_begin;
            peer.refused.insert((key.1, stream), (item, !is_begin));
        }
    }

    /// What the stream has refused may come again.
    pub(super) fn unblock(&mut self, key: RequestKey, stream: DataStreamId) {
        if let Some(peer) = self.peers.get_mut(&key.0)
            && let Some((_, is_blocked)) = peer.refused.get_mut(&(key.1, stream))
        {
            *is_blocked = false;
        }
    }

    pub(super) fn forget_refused(&mut self, key: RequestKey, stream: DataStreamId) {
        if let Some(peer) = self.peers.get_mut(&key.0) {
            peer.refused.remove(&(key.1, stream));
        }
    }

    /// All that comes again.
    pub(super) fn refused(&self) -> impl Iterator<Item = &TrackItem> {
        let refused = self.peers.values().flat_map(|peer| peer.refused.values());
        refused.map(|(item, _)| item)
    }

    /// Before anything else for this request.
    pub(super) fn write_first(&mut self, key: RequestKey, item: TrackItem) {
        // Items without a stream need a name here, too.
        let stream = item.data_stream_id().unwrap_or(DataStreamId::new(u64::MAX));
        if let Some(peer) = self.peers.get_mut(&key.0) {
            peer.refused.insert((key.1, stream), (item, false));
            self.ready.insert(key.0);
        }
    }
}

pub(super) fn begins_stream(item: &TrackItem) -> bool {
    matches!(
        item,
        TrackItem::BeginSubgroup { .. }
            | TrackItem::BeginFill { .. }
            | TrackItem::BeginFetch { .. }
    )
}
