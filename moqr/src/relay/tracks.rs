//! The tracks of the relay: who reads each of them, who waits for an answer, and the one
//! subscription to its publisher.

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::time::Instant;

use moqp::code::PublishDoneStatusCode;
use moqp::filter::{LocationFilter, SubscribeRange};
use moqp::message::{
    PublishDone, PublishOk, PublishRequest, RequestError, RequestUpdateOk, SubscribeOk,
    SubscribeRequest,
};
use moqp::object::{DataStreamId, ObjectHeader, TrackConsumer, TrackItem};
use moqp::parameter::{FillParameters, GroupOrder, RequestUpdateParameters, SubscribeParameters};
use moqp::property::{Extensions, TrackProperties};
use moqp::track::{AbsoluteLocation, FullTrackName, TrackNamespace};
use moqp::transport::FlowControlState;
use moqp::{Error, MoQPublishError, RequestId};

use super::{RequestKey, SessionId, TrackId};
use crate::cache::Verdict;
use crate::item_queue::ItemQueue;
use crate::{ForwarderBacklog, ForwarderSettings, MoQForwarder, SubscriberId};

/// Of the data that waits until the publisher has answered.
const MAX_HELD_BYTES: usize = 64 << 10;

/// All tracks.
#[derive(Debug, Default)]
pub(super) struct Tracks {
    tracks: BTreeMap<TrackId, Track>,
    /// Those that can get subscribers.
    names: HashMap<FullTrackName, TrackId>,
}

#[derive(Debug)]
pub(super) struct Track {
    name: FullTrackName,
    /// As soon as a publisher has told what the track is like.
    forwarder: Option<MoQForwarder>,
    upstream: Option<Upstream>,
    subscribers: BTreeMap<SubscriberId, Subscriber>,
    /// They get their answer when the publisher has given its own.
    waiting: Vec<Waiting>,
    waiting_updates: Vec<WaitingUpdate>,
    /// SUBSCRIBE_TRACKS requests that get their PUBLISH when the publisher sends again. Before,
    /// we could not tell the Largest Object.
    waiting_offers: BTreeSet<RequestKey>,
    /// Who has had this track and could not keep it, since the last object.
    failed: BTreeSet<SessionId>,
    /// The publisher has refused our SUBSCRIBE because its own PUBLISH is on its way (5.1). Nobody
    /// is told, unless that does not come.
    refusal: Option<RequestError>,
}

#[derive(Debug)]
struct Subscriber {
    key: RequestKey,
    /// Their streams end before the subscription does.
    fills: usize,
    done: Option<PublishDone>,
    group_order: Option<GroupOrder>,
    /// What a fill gets if it does not say it itself.
    filter: LocationFilter,
}

/// A SUBSCRIBE without an answer.
#[derive(Debug)]
pub(super) struct Waiting {
    pub(super) key: RequestKey,
    pub(super) request: SubscribeRequest,
}

/// A REQUEST_UPDATE that starts a paused subscription.
#[derive(Debug)]
pub(super) struct WaitingUpdate {
    pub(super) key: RequestKey,
    pub(super) id: SubscriberId,
    pub(super) params: RequestUpdateParameters,
}

/// Our subscription.
#[derive(Debug)]
struct Upstream {
    key: RequestKey,
    /// It was the publisher who began.
    is_publish: bool,
    is_established: bool,
    /// Whether the publisher sends, or will when it has got our last update.
    forward: bool,
    /// The one that has no answer yet, and whether it starts a paused subscription.
    update: Option<(RequestId, bool)>,
    /// For the next update.
    new_group: Option<u64>,
    /// Data that is here before the answer to the update which starts the subscription again. Only
    /// the answer says where the track was then, so who waits for it begins with this data.
    held: ItemQueue,
}

/// What a subscriber gets next.
#[derive(Debug)]
pub(super) struct Read {
    pub(super) key: RequestKey,
    pub(super) item: TrackItem,
    /// Of the stream that begins here: its last object is there already, since then.
    pub(super) completed_at: Option<Instant>,
}

/// What the publisher has to be told.
#[derive(Debug)]
#[allow(clippy::large_enum_variant)] // It lives only between two calls.
pub(super) enum News {
    /// Nobody wants the track, and we can ask for it again.
    Cancel(RequestKey),
    Update(RequestKey, RequestUpdateParameters),
}

/// Data that was held. Whoever waits begins between the two.
#[derive(Debug)]
pub(super) struct Released {
    /// The subscription that it belongs to.
    pub(super) key: RequestKey,
    /// Up to the Largest Object. The publisher had sent it before the pause.
    pub(super) old: Vec<TrackItem>,
    pub(super) new: Vec<TrackItem>,
}

/// Who had no answer when the track has ended.
#[derive(Debug, Default)]
pub(super) struct Unanswered {
    pub(super) requests: Vec<RequestKey>,
    pub(super) updates: Vec<RequestKey>,
}

impl Tracks {
    pub(super) fn get(&self, id: TrackId) -> Option<&Track> {
        self.tracks.get(&id)
    }

    pub(super) fn get_mut(&mut self, id: TrackId) -> Option<&mut Track> {
        self.tracks.get_mut(&id)
    }

    /// The one that can get subscribers.
    pub(super) fn named(&self, name: &FullTrackName) -> Option<(TrackId, &Track)> {
        let id = *self.names.get(name)?;
        Some((id, self.tracks.get(&id)?))
    }

    /// How many can get subscribers.
    pub(super) fn num_named(&self) -> usize {
        self.names.len()
    }

    /// A new one, which takes the name.
    pub(super) fn insert(&mut self, id: TrackId, name: FullTrackName) {
        self.names.insert(name.clone(), id);
        self.tracks.insert(id, Track::new(name));
    }

    /// Who comes from now on gets another track. This one goes on for those who have it.
    pub(super) fn release_name(&mut self, id: TrackId) {
        if let Some(track) = self.tracks.get(&id)
            && self.names.get(&track.name) == Some(&id)
        {
            self.names.remove(&track.name);
        }
    }

    /// Forgets a track that nobody needs. `true`: it is gone.
    pub(super) fn remove_if_unused(&mut self, id: TrackId) -> bool {
        let is_unused = self.tracks.get(&id).is_some_and(Track::is_unused);
        if is_unused {
            self.release_name(id);
            self.tracks.remove(&id);
        }
        is_unused
    }

    /// Those in this namespace that have no publisher, the oldest first.
    pub(super) fn without_publisher(&self, namespace: &TrackNamespace) -> Vec<TrackId> {
        self.named_where(|track| {
            track.name.track_namespace.starts_with(namespace) && track.upstream.is_none()
        })
    }

    /// Those that can get subscribers, the oldest first.
    pub(super) fn named_where(&self, is_one: impl Fn(&Track) -> bool) -> Vec<TrackId> {
        let ids = self.names.values().copied();
        let mut ids: Vec<_> = ids
            .filter(|id| self.tracks.get(id).is_some_and(&is_one))
            .collect();
        ids.sort_unstable();
        ids
    }

    /// This SUBSCRIBE_TRACKS has ended. Returns the tracks that it was waiting for.
    pub(super) fn remove_offers(&mut self, key: RequestKey) -> Vec<TrackId> {
        let tracks = self.tracks.iter_mut();
        tracks
            .filter_map(|(id, track)| track.waiting_offers.remove(&key).then_some(*id))
            .collect()
    }

    /// What waits for the subscribers of each track.
    pub(super) fn backlogs(&self) -> impl Iterator<Item = ForwarderBacklog> + '_ {
        let forwarders = self.tracks.values().flat_map(|track| &track.forwarder);
        forwarders.map(MoQForwarder::backlog)
    }

    /// What waits for answers of the publishers.
    pub(super) fn held_bytes(&self) -> usize {
        let upstreams = self.tracks.values().flat_map(|track| &track.upstream);
        upstreams.map(|upstream| upstream.held.bytes()).sum()
    }

    /// Both, from the items themselves.
    #[cfg(test)]
    pub(super) fn counted_bytes(&self) -> usize {
        let forwarders = self.tracks.values().flat_map(|track| &track.forwarder);
        let tracks: usize = forwarders.map(|forwarder| forwarder.counted_bytes()).sum();
        let held = self.tracks.values().flat_map(|track| &track.upstream);
        tracks + held.map(|it| it.held.counted_bytes()).sum::<usize>()
    }

    /// For tests: what is left.
    #[cfg(test)]
    pub(super) fn leftovers(&self) -> [(&'static str, usize); 2] {
        [("tracks", self.tracks.len()), ("names", self.names.len())]
    }
}

pub(super) fn wants_data(request: &SubscribeRequest) -> bool {
    request.params.forward.unwrap_or(true)
}

impl Upstream {
    fn new(key: RequestKey, is_publish: bool, forward: bool, new_group: Option<u64>) -> Self {
        Self {
            key,
            is_publish,
            is_established: false,
            forward,
            update: None,
            new_group,
            held: ItemQueue::default(),
        }
    }

    /// The publisher sends, and what it says is new.
    fn is_live(&self) -> bool {
        self.is_established && self.forward && !self.is_resuming()
    }

    fn is_resuming(&self) -> bool {
        self.update.is_some_and(|(_, is_resuming)| is_resuming)
    }
}

impl Track {
    fn new(name: FullTrackName) -> Self {
        Self {
            name,
            forwarder: None,
            upstream: None,
            subscribers: BTreeMap::new(),
            waiting: Vec::new(),
            waiting_updates: Vec::new(),
            waiting_offers: BTreeSet::new(),
            failed: BTreeSet::new(),
            refusal: None,
        }
    }

    pub(super) fn name(&self) -> &FullTrackName {
        &self.name
    }

    /// Once a publisher has told them.
    pub(super) fn extensions(&self) -> Option<&Extensions> {
        Some(self.forwarder.as_ref()?.extensions())
    }

    pub(super) fn largest(&self) -> Option<AbsoluteLocation> {
        self.forwarder.as_ref()?.largest()
    }

    pub(super) fn is_live(&self) -> bool {
        self.upstream.as_ref().is_some_and(Upstream::is_live)
    }

    /// Whether anybody wants data.
    pub(super) fn is_wanted(&self) -> bool {
        self.waiting.iter().any(|w| wants_data(&w.request))
            || !self.waiting_updates.is_empty()
            || !self.waiting_offers.is_empty()
            || self.forwarder.as_ref().is_some_and(|f| f.is_forwarding())
    }

    fn is_known_to(&self, session_id: SessionId) -> bool {
        self.waiting.iter().any(|w| w.key.0 == session_id)
            || self.subscribers.values().any(|s| s.key.0 == session_id)
    }

    fn is_unused(&self) -> bool {
        self.upstream.is_none() && self.subscribers.is_empty() && self.waiting.is_empty()
    }

    // --- Who waits for an answer

    pub(super) fn add_waiting(&mut self, key: RequestKey, request: SubscribeRequest) {
        self.waiting.push(Waiting { key, request });
    }

    pub(super) fn remove_waiting(&mut self, key: RequestKey) {
        self.waiting.retain(|waiting| waiting.key != key);
    }

    /// Whose turn it is: the publisher has given its own answer, and sends if they want data.
    /// Otherwise, the Largest Object could be old.
    pub(super) fn take_waiting(&mut self) -> Vec<Waiting> {
        if !self.upstream.as_ref().is_some_and(|it| it.is_established) {
            return Vec::new();
        }
        let is_live = self.is_live();
        let waiting = &mut self.waiting;
        let ready = waiting.extract_if(.., |w| is_live || !wants_data(&w.request));
        ready.collect()
    }

    /// An update that has to wait because the publisher does not send yet. Otherwise it comes
    /// back.
    pub(super) fn hold_update(&mut self, update: WaitingUpdate) -> Option<WaitingUpdate> {
        // Behind the others, in any case.
        let is_waiting = self.waiting_updates.iter().any(|it| it.id == update.id);
        let wants_data = update.params.forward == Some(true);
        let must_wait = wants_data && !self.is_live() && self.upstream.is_some();
        if !is_waiting && !must_wait {
            return Some(update);
        }
        self.waiting_updates.push(update);
        None
    }

    pub(super) fn take_waiting_updates(&mut self) -> Vec<WaitingUpdate> {
        match self.is_live() {
            true => std::mem::take(&mut self.waiting_updates),
            false => Vec::new(),
        }
    }

    pub(super) fn take_waiting_offers(&mut self) -> BTreeSet<RequestKey> {
        match self.is_live() {
            true => std::mem::take(&mut self.waiting_offers),
            false => BTreeSet::new(),
        }
    }

    // --- The subscribers

    /// Its request can be answered. `None`: no publisher has told anything yet.
    pub(super) fn add_subscriber(
        &mut self,
        key: RequestKey,
        request: &SubscribeRequest,
    ) -> Option<Result<(SubscriberId, SubscribeOk), RequestError>> {
        let added = self.forwarder.as_mut()?.add_subscriber(request);
        if let Ok((id, _)) = &added {
            let subscriber = Subscriber {
                key,
                fills: 0,
                done: None,
                group_order: request.params.group_order,
                filter: request.params.filter.unwrap_or(LocationFilter::None),
            };
            self.subscribers.insert(*id, subscriber);
        }
        Some(added)
    }

    /// Our PUBLISH for this session, if it may have one now. [`set_offered`](Self::set_offered)
    /// says what has become of it.
    ///
    /// Only what is published, and not to whoever has it.
    pub(super) fn offer(
        &mut self,
        for_request: RequestKey,
        forward: bool,
    ) -> Option<(SubscriberId, PublishRequest)> {
        let session_id = for_request.0;
        let upstream = self.upstream.as_ref()?;
        if !upstream.is_publish || upstream.key.0 == session_id || self.is_known_to(session_id) {
            return None;
        }
        if forward && !self.is_live() {
            self.waiting_offers.insert(for_request);
            return None;
        }
        let forwarder = self.forwarder.as_mut()?;
        let mut request = forwarder.publish_request();
        let id = forwarder.add_publish_subscriber(forward).ok()?;
        if !forward {
            request.params.forward = Some(false);
        }
        Some((id, request))
    }

    pub(super) fn set_offered(&mut self, id: SubscriberId, key: RequestKey) {
        let subscriber = Subscriber {
            key,
            fills: 0,
            done: None,
            group_order: None,
            filter: LocationFilter::None,
        };
        self.subscribers.insert(id, subscriber);
    }

    /// The answer to an offer.
    pub(super) fn publish_ok(
        &mut self,
        id: SubscriberId,
        ok: &PublishOk,
    ) -> Option<Result<(), RequestError>> {
        Some(self.forwarder.as_mut()?.publish_ok(id, ok))
    }

    pub(super) fn update_subscriber(
        &mut self,
        id: SubscriberId,
        params: &RequestUpdateParameters,
    ) -> Option<Result<RequestUpdateOk, RequestError>> {
        let updated = self.forwarder.as_mut()?.request_update(id, params);
        if updated.is_ok()
            && let (Some(filter), Some(subscriber)) = (params.filter, self.subscribers.get_mut(&id))
        {
            subscriber.filter = filter;
        }
        Some(updated)
    }

    pub(super) fn remove_subscriber(&mut self, id: SubscriberId) {
        self.subscribers.remove(&id);
        self.waiting_updates.retain(|update| update.id != id);
        if let Some(forwarder) = &mut self.forwarder {
            forwarder.remove_subscriber(id);
        }
    }

    /// All of them, with their sessions.
    pub(super) fn subscribers(&self) -> impl Iterator<Item = (SubscriberId, SessionId)> + '_ {
        let subscribers = self.subscribers.iter();
        subscribers.map(|(id, subscriber)| (*id, subscriber.key.0))
    }

    /// What a fill gets, and in which order. `None`: nothing, so there is no stream (3.4).
    pub(super) fn select_fill(
        &self,
        id: SubscriberId,
        fill: &FillParameters,
        largest: Option<AbsoluteLocation>,
    ) -> Option<(SubscribeRange, GroupOrder)> {
        let subscriber = self.subscribers.get(&id)?;
        let properties = TrackProperties::try_from(self.extensions()?).unwrap_or_default();
        let order = fill.group_order.or(subscriber.group_order);
        let order = order.or(properties.default_publisher_group_order);
        let filter = fill.filter.unwrap_or(subscriber.filter);
        let range = moqp::filter::to_fetch_range(filter, largest)?;
        Some((range, order.unwrap_or_default()))
    }

    /// A fill begins. Returns the subscription that it belongs to.
    pub(super) fn begin_fill(&mut self, id: SubscriberId) -> Option<RequestKey> {
        let subscriber = self.subscribers.get_mut(&id)?;
        subscriber.fills += 1;
        Some(subscriber.key)
    }

    /// A fill has ended. Returns whose it was.
    pub(super) fn end_fill(&mut self, id: SubscriberId) -> Option<SessionId> {
        let subscriber = self.subscribers.get_mut(&id)?;
        subscriber.fills = subscriber.fills.saturating_sub(1);
        Some(subscriber.key.0)
    }

    /// Asks for a group that begins now, unless the publisher has been asked already.
    pub(super) fn request_new_group(&mut self, group: u64) {
        if let (Some(forwarder), Some(upstream)) = (&mut self.forwarder, &mut self.upstream)
            && forwarder.new_group_request(group)
        {
            upstream.new_group = upstream.new_group.max(Some(group));
        }
    }

    // --- What they read

    /// After PUBLISH_DONE, the subscriber is gone.
    pub(super) fn read(&mut self, id: SubscriberId) -> Option<Read> {
        let forwarder = self.forwarder.as_mut()?;
        let subscriber = self.subscribers.get_mut(&id)?;
        let key = subscriber.key;
        let done = match forwarder.poll_read(id) {
            Some(TrackItem::PublishDone(done)) => done,
            Some(item) => {
                let completed_at = match &item {
                    TrackItem::BeginSubgroup { data_stream_id, .. } => {
                        forwarder.completed_at(id, *data_stream_id)
                    }
                    _ => None,
                };
                return Some(Read {
                    key,
                    item,
                    completed_at,
                });
            }
            None => subscriber.done.take()?,
        };
        if subscriber.fills > 0 {
            subscriber.done = Some(done);
            return None;
        }
        self.subscribers.remove(&id);
        Some(Read {
            key,
            item: TrackItem::PublishDone(done),
            completed_at: None,
        })
    }

    pub(super) fn flow_control(
        &mut self,
        id: SubscriberId,
        stream: DataStreamId,
        state: FlowControlState,
    ) {
        if let Some(forwarder) = &mut self.forwarder {
            forwarder.flow_control(id, stream, state);
        }
    }

    pub(super) fn delivery_cancelled(&mut self, id: SubscriberId, stream: DataStreamId) {
        if let Some(forwarder) = &mut self.forwarder {
            forwarder.delivery_cancelled(id, stream);
        }
    }

    /// When something that waits goes stale.
    pub(super) fn poll_timeout(&self) -> Option<Instant> {
        self.forwarder.as_ref()?.poll_timeout()
    }

    pub(super) fn handle_timeout(&mut self, now: Instant) {
        if let Some(forwarder) = &mut self.forwarder {
            forwarder.handle_timeout(now);
        }
    }

    // --- The publisher

    pub(super) fn upstream_key(&self) -> Option<RequestKey> {
        self.upstream.as_ref().map(|upstream| upstream.key)
    }

    /// Whose track it is: the publisher has said that it has it.
    pub(super) fn publisher(&self) -> Option<SessionId> {
        let upstream = self.upstream.as_ref()?;
        upstream.is_established.then_some(upstream.key.0)
    }

    /// Who wants the track, or the first of them. A publisher is never asked for a track that it
    /// wants itself.
    pub(super) fn first_reader(&self) -> Option<SessionId> {
        let waiting = self.waiting.first().map(|waiting| waiting.key.0);
        waiting.or_else(|| Some(self.subscribers.values().next()?.key.0))
    }

    /// Whether this publisher has had the track and could not keep it.
    pub(super) fn has_failed(&self, publisher: SessionId) -> bool {
        self.failed.contains(&publisher)
    }

    /// Our SUBSCRIBE, for all who want the track now.
    pub(super) fn subscribe_request(&self) -> SubscribeRequest {
        let mut request = SubscribeRequest::new(self.name.clone())
            .with_params(SubscribeParameters::default().with_filter(LocationFilter::NextObject));
        if !self.is_wanted() {
            request.params.forward = Some(false);
        }
        let groups = self.waiting.iter();
        let groups = groups.filter_map(|w| w.request.params.new_group_request);
        request.params.new_group_request = groups.max();
        request
    }

    /// It is out.
    pub(super) fn set_subscribed(&mut self, key: RequestKey, request: &SubscribeRequest) {
        let new_group = request.params.new_group_request;
        self.upstream = Some(Upstream::new(key, false, wants_data(request), new_group));
    }

    /// A PUBLISH has come. Returns the subscription that it replaces.
    pub(super) fn set_published(&mut self, key: RequestKey, forward: bool) -> Option<RequestKey> {
        self.failed.clear();
        let new = Upstream::new(key, true, forward, None);
        self.upstream.replace(new).map(|old| old.key)
    }

    /// `largest` and `extensions`: what the publisher says about the track.
    pub(super) fn establish(
        &mut self,
        largest: Option<AbsoluteLocation>,
        extensions: Extensions,
        settings: ForwarderSettings,
    ) {
        match &mut self.forwarder {
            Some(forwarder) => {
                forwarder.change_source();
                if let Some(largest) = largest {
                    forwarder.update_largest(largest);
                }
            }
            None => {
                let name = self.name.clone();
                let forwarder = MoQForwarder::with_track(name, largest, extensions);
                self.forwarder = Some(forwarder.with_settings(settings));
            }
        }
        if let Some(upstream) = &mut self.upstream {
            upstream.is_established = true;
        }
    }

    /// What we have asked for in our SUBSCRIBE counts from now on.
    pub(super) fn on_subscribed(&mut self) {
        if let (Some(forwarder), Some(upstream)) = (&mut self.forwarder, &mut self.upstream)
            && let Some(group) = upstream.new_group.take()
        {
            forwarder.new_group_request(group);
        }
    }

    pub(super) fn update_largest(&mut self, largest: AbsoluteLocation) {
        if let Some(forwarder) = &mut self.forwarder {
            forwarder.update_largest(largest);
        }
    }

    /// The publisher has gone, or has refused. `false`: it was not the one of this track.
    pub(super) fn lose_upstream(&mut self, key: RequestKey) -> bool {
        if self.upstream_key() != Some(key) {
            return false;
        }
        self.upstream = None;
        self.failed.insert(key.0);
        true
    }

    /// Nobody may use it any more.
    pub(super) fn take_upstream(&mut self) -> Option<RequestKey> {
        self.upstream.take().map(|upstream| upstream.key)
    }

    /// Until another publisher has answered, nobody gets anything.
    pub(super) fn change_source(&mut self) {
        if let Some(forwarder) = &mut self.forwarder {
            forwarder.change_source();
        }
    }

    pub(super) fn set_refusal(&mut self, error: RequestError) {
        self.refusal = Some(error);
    }

    pub(super) fn take_refusal(&mut self) -> Option<RequestError> {
        self.refusal.take()
    }

    pub(super) fn is_refused(&self) -> bool {
        self.refusal.is_some()
    }

    /// For the subscribers, the track ends when they have read what is there. Whoever has no
    /// answer yet has to get one.
    pub(super) fn end(&mut self, now: Instant, done: PublishDone) -> Unanswered {
        if let Some(forwarder) = &mut self.forwarder {
            // It takes the end from anybody.
            let _ = forwarder.at(now).publish_done(RequestId::Local(0), done);
        }
        let waiting = std::mem::take(&mut self.waiting).into_iter();
        let updates = std::mem::take(&mut self.waiting_updates).into_iter();
        Unanswered {
            requests: waiting.map(|waiting| waiting.key).collect(),
            updates: updates.map(|update| update.key).collect(),
        }
    }

    // --- Updates

    /// What has changed for the publisher: whether anybody wants data, and new groups. It counts
    /// as told from now on. [`set_updating`](Self::set_updating) has to follow an update.
    pub(super) fn poll_news(&mut self) -> Option<News> {
        let is_wanted = self.is_wanted();
        let has_subscribers = !self.subscribers.is_empty() || !self.waiting.is_empty();
        let upstream = self.upstream.as_mut()?;
        let key = upstream.key;
        if !upstream.is_publish && !has_subscribers {
            self.upstream = None;
            return Some(News::Cancel(key));
        }
        let is_changed = upstream.forward != is_wanted || upstream.new_group.is_some();
        if !upstream.is_established || upstream.update.is_some() || !is_changed {
            return None;
        }
        let mut params = RequestUpdateParameters::default();
        params.new_group_request = upstream.new_group.take();
        params.forward = (upstream.forward != is_wanted).then_some(is_wanted);
        upstream.forward = is_wanted;
        Some(News::Update(key, params))
    }

    /// `is_resuming`: the update starts a paused subscription.
    pub(super) fn set_updating(&mut self, update: RequestId, is_resuming: bool) {
        if let Some(upstream) = &mut self.upstream {
            upstream.update = Some((update, is_resuming));
        }
    }

    /// The publisher has answered. `None`: not the update that we wait for.
    pub(super) fn on_updated(&mut self, key: RequestKey, ok: &RequestUpdateOk) -> Option<Released> {
        let upstream = self.upstream.as_mut()?;
        let update = upstream.update.map(|(update, _)| (upstream.key.0, update));
        if update != Some(key) {
            return None;
        }
        upstream.update = None;
        if let Some(largest) = ok.largest {
            self.update_largest(largest);
        }
        self.release_held()
    }

    // --- The data

    /// Whether the subscription has to answer before anything of it goes on.
    pub(super) fn is_holding(&self, key: RequestKey) -> bool {
        let upstream = self.upstream.as_ref();
        upstream.is_some_and(|upstream| upstream.key == key && upstream.is_resuming())
    }

    /// Returns what was held if that is too much now.
    pub(super) fn hold(&mut self, item: TrackItem) -> Option<Released> {
        let upstream = self.upstream.as_mut()?;
        upstream.held.push(item);
        if upstream.held.bytes() <= MAX_HELD_BYTES {
            return None;
        }
        // Then without the answer. What we know of the track may be old.
        upstream.update = upstream.update.map(|(id, _)| (id, false));
        self.release_held()
    }

    fn release_held(&mut self) -> Option<Released> {
        let largest = self.largest();
        let upstream = self.upstream.as_mut()?;
        let (old, new) = split_at_largest(upstream.held.take(), largest);
        Some(Released {
            key: upstream.key,
            old,
            new,
        })
    }

    /// One item of the publisher, for all subscribers. Returns the streams of those who have begun
    /// to read, if this was the end of their subgroup.
    pub(super) fn write(
        &mut self,
        key: RequestKey,
        item: TrackItem,
        verdict: Verdict,
        now: Instant,
    ) -> Result<Vec<(RequestKey, DataStreamId)>, MoQPublishError> {
        let Some(forwarder) = &mut self.forwarder else {
            return Ok(Vec::new());
        };
        let mut readers = Vec::new();
        if let TrackItem::EndOfSubgroup { data_stream_id } = &item {
            readers = forwarder.readers_of(key.1, *data_stream_id);
        }
        if let TrackItem::BeginObject { .. } | TrackItem::Datagram { .. } = &item {
            self.failed.clear();
        }
        let written = match (&item, verdict) {
            (
                TrackItem::BeginObject {
                    data_stream_id,
                    header,
                    length,
                    ..
                },
                Verdict::Skip,
            ) => forwarder
                .at(now)
                .skip_object(key.1, *data_stream_id, header, *length),
            (TrackItem::Datagram { .. }, Verdict::Skip) => Ok(()),
            _ => forwarder.at(now).consume(key.1, item),
        };
        // The session has checked all this.
        written.map_err(|error| match error {
            Error::MoQPublishError(error) => error,
            _ => MoQPublishError::MalformedTrack("the data has no stream"),
        })?;
        let subscribers = &self.subscribers;
        let readers = readers.into_iter();
        let readers = readers.filter_map(|(id, stream)| Some((subscribers.get(&id)?.key, stream)));
        Ok(readers.collect())
    }
}

/// The data up to the Largest Object, and what comes after it. Each stream keeps its order.
fn split_at_largest(
    items: VecDeque<TrackItem>,
    largest: Option<AbsoluteLocation>,
) -> (Vec<TrackItem>, Vec<TrackItem>) {
    let is_old = |it: &ObjectHeader| Some(AbsoluteLocation::new(it.group, it.id)) <= largest;
    let old_streams = items.iter().filter_map(|item| match item {
        TrackItem::BeginObject {
            data_stream_id,
            header,
            ..
        } if is_old(header) => Some(*data_stream_id),
        _ => None,
    });
    let old_streams: BTreeSet<_> = old_streams.collect();
    let mut new_streams = BTreeSet::new();
    items.into_iter().partition(|item| {
        let begins = match item {
            TrackItem::Datagram { header, .. } => return is_old(header),
            TrackItem::BeginSubgroup { data_stream_id, .. } => {
                !old_streams.contains(data_stream_id)
            }
            TrackItem::BeginObject { header, .. } => !is_old(header),
            _ => false,
        };
        let stream = item.data_stream_id();
        if begins {
            new_streams.extend(stream);
        }
        stream.is_none_or(|stream| !new_streams.contains(&stream))
    })
}

/// For the subscribers, when a publisher ends its subscription, or somebody else does.
pub(super) fn to_downstream(done: PublishDone) -> PublishDone {
    match is_final(done.status_code) {
        true => done,
        // About the session with the publisher.
        false => PublishDone::new(PublishDoneStatusCode::INTERNAL_ERROR, done.reason_phrase),
    }
}

/// The track itself is over, so no other publisher could go on.
pub(super) fn is_final(code: PublishDoneStatusCode) -> bool {
    matches!(
        code,
        PublishDoneStatusCode::TRACK_ENDED
            | PublishDoneStatusCode::SUBSCRIPTION_ENDED
            | PublishDoneStatusCode::EXPIRED
            | PublishDoneStatusCode::MALFORMED_TRACK
    )
}
