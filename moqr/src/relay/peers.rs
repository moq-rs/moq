//! The sessions of the relay: what their requests are about, and what goes to them.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::ops::Bound::{Excluded, Unbounded};

use moqp::{
    Command, ControlMessage, DataStreamId, RequestErrorCode, RequestId, TrackData, TrackItem,
    TrackNamespace,
};

use super::fetches::FetchId;
use super::{RequestKey, SessionId, SessionMessage, TrackId, control, rejected};
use crate::SubscriberId;

/// So many items go to one session before the next one has its turn. A FETCH out of the cache could
/// have many thousands.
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

/// Where the next data comes from.
#[derive(Debug)]
pub(super) enum Next {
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
    /// Who may have something to send.
    ready: BTreeSet<Reader>,
    /// Items that the session had no room for, and whether they wait for `Unblocked`.
    refused: BTreeMap<(RequestId, DataStreamId), (TrackItem, bool)>,
}

/// All sessions.
#[derive(Debug, Default)]
pub(super) struct Peers {
    peers: BTreeMap<SessionId, Peer>,
    next_session: u64,
    commands: VecDeque<SessionMessage<Command>>,
    /// Those that are not full, and have something to read.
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
        self.peers.remove(&session_id);
        self.ready.remove(&session_id);
        self.commands.retain(|c| c.session_id != session_id);
    }

    pub(super) fn ids(&self) -> Vec<SessionId> {
        self.peers.keys().copied().collect()
    }

    /// For tests: what is left.
    #[cfg(test)]
    pub(super) fn leftovers(&self) -> [(&'static str, usize); 3] {
        [
            ("sessions", self.peers.len()),
            ("commands", self.commands.len()),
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
        peer.requests.remove(&key.1)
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
        self.commands
            .push_back(SessionMessage::new(session_id, command));
    }

    pub(super) fn answer(&mut self, key: RequestKey, message: ControlMessage) {
        self.command(key.0, control(key.1, message));
    }

    pub(super) fn reject(&mut self, key: RequestKey, code: RequestErrorCode, reason: &str) {
        self.answer(key, rejected(code, reason));
    }

    pub(super) fn has_commands(&self) -> bool {
        !self.commands.is_empty()
    }

    pub(super) fn poll_command(&mut self) -> Option<SessionMessage<Command>> {
        self.commands.pop_front()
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
        let last = self.turn.map(|(session_id, _)| session_id);
        let mut behind = last.and_then(|last| self.ready.range((Excluded(last), Unbounded)).next());
        let next = behind.take().or_else(|| self.ready.first()).copied()?;
        self.turn = Some((next, ITEMS_PER_TURN - 1));
        Some(next)
    }

    pub(super) fn poll_next(&mut self) -> Option<Next> {
        while let Some(session_id) = self.next_session() {
            if let Some(peer) = self.peers.get_mut(&session_id)
                && !peer.is_full
            {
                let mut refused = peer.refused.iter();
                if let Some((key, _)) = refused.find(|(_, (_, is_blocked))| !is_blocked) {
                    let key = *key;
                    if let Some((item, _)) = peer.refused.remove(&key) {
                        let data = TrackData::new(key.0, item);
                        return Some(Next::Again(SessionMessage::new(session_id, data)));
                    }
                }
                if let Some(reader) = peer.ready.first() {
                    return Some(Next::Read(session_id, *reader));
                }
            }
            self.ready.remove(&session_id);
        }
        None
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
