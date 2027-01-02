//! All requests of a session, from both sides, and the names that they have: for the application,
//! on the wire, and by their streams.

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};

use super::Role;
use super::bidi_stream_control::{Request, Track};
use super::fetch::FetchReceiveState;
use super::joining_fetch::JoiningFetch;
use super::send_streams::SendRules;
use super::track_publisher::TrackPublisher;
use super::track_receive_state::SubscribeTrackReceiveState;
use crate::RequestId;
use crate::message::Setup;
use crate::peer_request_ids::PeerRequestIds;
use crate::transport::StreamId;

#[derive(Debug)]
pub(super) struct Requests {
    open: BTreeMap<RequestId, Request>,
    by_stream: HashMap<StreamId, RequestId>,
    /// Updates that wait for an answer, and their requests.
    updates: HashMap<RequestId, RequestId>,
    /// Ours that wait for credit.
    waiting: VecDeque<RequestId>,
    /// Of the peer. They wait for the subscription that they name.
    joining: Vec<(StreamId, JoiningFetch)>,
    /// What came on their streams waits until the application has taken more events.
    held: BTreeSet<RequestId>,
    /// Of ours, on the wire.
    next_wire_id: u64,
    peer_ids: PeerRequestIds,
    /// The name of the next incoming request, for the application.
    next_peer_request: u64,
    ours: Limits,
    /// 0 is no limit for updates, until the SETUP says something else.
    peers: Limits,
}

/// What one side allows the other.
#[derive(Debug, Default)]
struct Limits {
    /// That wait for an answer, on each request.
    updates: u64,
    /// In the filters of each request. 0: there may be none.
    filter_ranges: u64,
}

impl Requests {
    /// `setup`: the one that we send.
    pub(super) fn new(role: Role, setup: &Setup) -> Self {
        Self {
            open: BTreeMap::new(),
            by_stream: HashMap::new(),
            updates: HashMap::new(),
            waiting: VecDeque::new(),
            joining: Vec::new(),
            held: BTreeSet::new(),
            next_wire_id: role.first_request_id(),
            peer_ids: PeerRequestIds::new(role.peer().first_request_id()),
            next_peer_request: 0,
            ours: Limits {
                updates: setup.max_request_updates.unwrap_or(u64::MAX),
                filter_ranges: setup.max_filter_ranges.unwrap_or(0),
            },
            peers: Limits::default(),
        }
    }

    // --- Limits

    pub(super) fn on_peer_setup(&mut self, setup: &Setup) {
        self.peers = Limits {
            updates: setup.max_request_updates.unwrap_or(0),
            filter_ranges: setup.max_filter_ranges.unwrap_or(0),
        };
    }

    /// Whether the peer may send one more update for this request.
    pub(super) fn has_room_for_update(&self, request: &Request) -> bool {
        (request.received_updates.len() as u64) < self.ours.updates
    }

    /// Whether we may. A peer that sets no limit, or a high one, gets no more than we take.
    pub(super) fn may_send_update(&self, request: &Request) -> bool {
        let limit = match self.peers.updates {
            0 => self.ours.updates,
            limit => limit.min(self.ours.updates),
        };
        (request.sent_updates.len() as u64) < limit
    }

    pub(super) fn max_filter_ranges(&self) -> usize {
        usize::try_from(self.ours.filter_ranges).unwrap_or(usize::MAX)
    }

    pub(super) fn peer_max_filter_ranges(&self) -> u64 {
        self.peers.filter_ranges
    }

    // --- Names

    /// Our next Request ID on the wire.
    pub(super) fn next_wire_id(&self) -> u64 {
        self.next_wire_id
    }

    /// A message with `next_wire_id` is on its way.
    pub(super) fn use_wire_id(&mut self) -> u64 {
        let wire_id = self.next_wire_id;
        self.next_wire_id += 2;
        wire_id
    }

    /// `false`: it is one of ours, or was used before.
    pub(super) fn use_peer_id(&mut self, wire_id: u64) -> bool {
        self.peer_ids.insert(wire_id)
    }

    /// The smallest that the peer has not used.
    pub(super) fn next_peer_id(&self) -> u64 {
        self.peer_ids.next()
    }

    /// Whether a request with this ID can still arrive.
    pub(super) fn may_come(&self, wire_id: u64) -> bool {
        self.peer_ids.may_come(wire_id)
    }

    /// A new name for a request or an update of the peer.
    pub(super) fn name_peer_request(&mut self) -> RequestId {
        let request_id = RequestId::Peer(self.next_peer_request);
        self.next_peer_request += 1;
        request_id
    }

    /// Whether a request or an update has this name.
    pub(super) fn is_in_use(&self, request_id: RequestId) -> bool {
        self.open.contains_key(&request_id) || self.updates.contains_key(&request_id)
    }

    // --- Requests

    pub(super) fn has_open(&self) -> bool {
        !self.open.is_empty() || !self.joining.is_empty()
    }

    pub(super) fn contains(&self, request_id: RequestId) -> bool {
        self.open.contains_key(&request_id)
    }

    pub(super) fn get(&self, request_id: RequestId) -> Option<&Request> {
        self.open.get(&request_id)
    }

    pub(super) fn get_mut(&mut self, request_id: RequestId) -> Option<&mut Request> {
        self.open.get_mut(&request_id)
    }

    pub(super) fn iter(&self) -> impl Iterator<Item = (RequestId, &Request)> {
        self.open.iter().map(|(id, request)| (*id, request))
    }

    pub(super) fn ids(&self) -> Vec<RequestId> {
        self.open.keys().copied().collect()
    }

    pub(super) fn by_stream(&self, stream_id: StreamId) -> Option<RequestId> {
        self.by_stream.get(&stream_id).copied()
    }

    /// If it has no stream yet, it waits for credit.
    pub(super) fn add(&mut self, request_id: RequestId, request: Request) {
        match request.stream.stream_id() {
            Some(stream_id) => {
                self.by_stream.insert(stream_id, request_id);
            }
            None => self.waiting.push_back(request_id),
        }
        self.open.insert(request_id, request);
    }

    pub(super) fn has_waiting(&self) -> bool {
        !self.waiting.is_empty()
    }

    /// The next one that waits for credit gets this stream. The caller opens it.
    pub(super) fn give_stream(&mut self, stream_id: StreamId) -> Option<(RequestId, &mut Request)> {
        let request_id = self.waiting.pop_front()?;
        self.by_stream.insert(stream_id, request_id);
        Some((request_id, self.open.get_mut(&request_id)?))
    }

    /// With the updates of the peer that had no answer.
    pub(super) fn remove(&mut self, request_id: RequestId) -> Option<Request> {
        let request = self.open.remove(&request_id)?;
        self.held.remove(&request_id);
        for update in &request.received_updates {
            self.updates.remove(&update.request_id);
        }
        match request.stream.stream_id() {
            Some(stream_id) => {
                self.by_stream.remove(&stream_id);
            }
            None => self.waiting.retain(|id| *id != request_id),
        }
        Some(request)
    }

    // --- Those that the application holds back

    pub(super) fn hold(&mut self, request_id: RequestId) {
        self.held.insert(request_id);
    }

    pub(super) fn is_held(&self, request_id: RequestId) -> bool {
        self.held.contains(&request_id)
    }

    pub(super) fn release(&mut self, request_id: RequestId) {
        self.held.remove(&request_id);
    }

    pub(super) fn take_held(&mut self) -> BTreeSet<RequestId> {
        std::mem::take(&mut self.held)
    }

    #[cfg(test)]
    pub(super) fn held(&self) -> &BTreeSet<RequestId> {
        &self.held
    }

    // --- What we do for them

    pub(super) fn publisher(&mut self, request_id: RequestId) -> Option<&mut TrackPublisher> {
        match &mut self.get_mut(request_id)?.track {
            Track::Publisher(publisher) => Some(publisher),
            Track::Subscriber(_) | Track::Fetch(_) | Track::Status | Track::Namespaces(_) => None,
        }
    }

    pub(super) fn subscriber(
        &mut self,
        request_id: RequestId,
    ) -> Option<&mut SubscribeTrackReceiveState> {
        match &mut self.get_mut(request_id)?.track {
            Track::Subscriber(subscriber) => Some(subscriber),
            Track::Publisher(_) | Track::Fetch(_) | Track::Status | Track::Namespaces(_) => None,
        }
    }

    /// A FETCH that we made.
    pub(super) fn fetch(&mut self, request_id: RequestId) -> Option<&mut FetchReceiveState> {
        match &mut self.get_mut(request_id)?.track {
            Track::Fetch(fetch) => Some(fetch),
            _ => None,
        }
    }

    /// For the data that we send.
    pub(super) fn send_rules(&self, request_id: RequestId) -> Option<SendRules<'_>> {
        let request = self.get(request_id)?;
        let Track::Publisher(publisher) = &request.track else {
            return None;
        };
        Some(SendRules {
            settings: &request.settings,
            publisher,
            accepted: request.accepted,
        })
    }

    /// The subscription, if it is a FETCH that stands in for a fill.
    pub(super) fn fill_of(&self, request_id: RequestId) -> Option<RequestId> {
        match &self.get(request_id)?.track {
            Track::Fetch(fetch) => fetch.fill_of,
            _ => None,
        }
    }

    // --- Updates

    /// The request that this update is for.
    pub(super) fn updated_by(&self, update_id: RequestId) -> Option<RequestId> {
        self.updates.get(&update_id).copied()
    }

    pub(super) fn add_update(&mut self, update_id: RequestId, request_id: RequestId) {
        self.updates.insert(update_id, request_id);
    }

    /// It has its answer.
    pub(super) fn remove_update(&mut self, update_id: RequestId) {
        self.updates.remove(&update_id);
    }

    // --- Joining FETCHes

    pub(super) fn joining_streams(&self) -> Vec<StreamId> {
        self.joining.iter().map(|(id, _)| *id).collect()
    }

    pub(super) fn add_joining(&mut self, stream_id: StreamId, joining: JoiningFetch) {
        self.joining.push((stream_id, joining));
    }

    pub(super) fn has_joining(&self, stream_id: StreamId) -> bool {
        self.joining.iter().any(|(id, _)| *id == stream_id)
    }

    pub(super) fn joining(&mut self, stream_id: StreamId) -> Option<&mut JoiningFetch> {
        let mut joining = self.joining.iter_mut();
        joining
            .find(|(id, _)| *id == stream_id)
            .map(|(_, joining)| joining)
    }

    pub(super) fn take_joining(&mut self, stream_id: StreamId) -> Option<JoiningFetch> {
        let index = self.joining.iter().position(|(id, _)| *id == stream_id)?;
        Some(self.joining.remove(index).1)
    }

    /// The session has ended, and with it all requests.
    pub(super) fn end(&mut self) {
        self.joining.clear();
    }

    #[cfg(test)]
    pub(super) fn leftovers(&self) -> Vec<(&'static str, usize)> {
        vec![
            ("requests", self.open.len()),
            ("updates", self.updates.len()),
            ("request streams", self.by_stream.len()),
            ("waiting requests", self.waiting.len()),
            ("joining FETCHes", self.joining.len()),
            ("held requests", self.held.len()),
        ]
    }
}
