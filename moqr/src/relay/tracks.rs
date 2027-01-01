//! Subscriptions: many for each track, and one to its publisher (7.2 to 7.5).

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::time::Duration;

use moqp::{
    AbsoluteLocation, Command, ControlMessage, Extensions, FillParameters, FullTrackName,
    LocationFilter, MoQPublishError, ObjectHeader, PublishDone, PublishDoneStatusCode, PublishOk,
    PublishRequest, RequestError, RequestErrorCode, RequestId, RequestUpdate, RequestUpdateOk,
    RequestUpdateParameters, ResetStreamErrorCode, SubscribeOk, SubscribeRequest, TrackConsumer,
    TrackData, TrackItem, TrackStatus, TrackStatusOk,
};

use super::item_queue::ItemQueue;
use super::namespaces::TracksSubscriber;
use super::{
    MoQRelay, Reader, Request, RequestKey, SessionId, StatusFor, TimerId, TrackId, cancelled,
};
use crate::cache::Verdict;
use crate::{MoQSubscriptionForwarder, SubscriberId};

/// Of the data that waits until the publisher has answered.
const MAX_HELD_BYTES: usize = 64 << 10;

/// For a PUBLISH that a publisher must have sent already.
const PUBLISH_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Debug)]
pub(super) struct Track {
    pub(super) name: FullTrackName,
    /// As soon as a publisher has told what the track is like.
    pub(super) forwarder: Option<MoQSubscriptionForwarder>,
    pub(super) upstream: Option<Upstream>,
    pub(super) subscribers: BTreeMap<SubscriberId, Subscriber>,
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
pub(super) struct Subscriber {
    pub(super) key: RequestKey,
    /// Their streams end before the subscription does.
    pub(super) fills: usize,
    done: Option<PublishDone>,
    group_order: Option<moqp::GroupOrder>,
    /// What a fill gets if it does not say it itself.
    filter: LocationFilter,
}

#[derive(Debug)]
struct Waiting {
    key: RequestKey,
    request: SubscribeRequest,
}

/// A REQUEST_UPDATE that starts a paused subscription.
#[derive(Debug)]
struct WaitingUpdate {
    key: RequestKey,
    id: SubscriberId,
    params: RequestUpdateParameters,
}

/// Our subscription.
#[derive(Debug)]
pub(super) struct Upstream {
    pub(super) key: RequestKey,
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

impl Upstream {
    /// The publisher sends, and what it says is new.
    pub(super) fn is_live(&self) -> bool {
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

    pub(super) fn is_live(&self) -> bool {
        self.upstream.as_ref().is_some_and(Upstream::is_live)
    }

    pub(super) fn held_bytes(&self) -> usize {
        self.upstream.as_ref().map_or(0, |it| it.held.bytes())
    }

    #[cfg(test)]
    pub(super) fn counted_held_bytes(&self) -> usize {
        let upstream = self.upstream.as_ref();
        upstream.map_or(0, |it| it.held.counted_bytes())
    }

    fn is_wanted(&self) -> bool {
        self.waiting.iter().any(|w| wants_data(&w.request))
            || !self.waiting_updates.is_empty()
            || !self.waiting_offers.is_empty()
            || self.forwarder.as_ref().is_some_and(|f| f.is_forwarding())
    }

    fn is_known_to(&self, session_id: SessionId) -> bool {
        self.waiting.iter().any(|w| w.key.0 == session_id)
            || self.subscribers.values().any(|s| s.key.0 == session_id)
    }
}

fn wants_data(request: &SubscribeRequest) -> bool {
    request.params.forward.unwrap_or(true)
}

/// For the subscribers, when a publisher ends its subscription, or somebody else does.
fn to_downstream(done: PublishDone) -> PublishDone {
    match done.status_code {
        PublishDoneStatusCode::TRACK_ENDED
        | PublishDoneStatusCode::SUBSCRIPTION_ENDED
        | PublishDoneStatusCode::EXPIRED
        | PublishDoneStatusCode::MALFORMED_TRACK => done,
        // About the session with the publisher.
        _ => PublishDone::new(PublishDoneStatusCode::INTERNAL_ERROR, done.reason_phrase),
    }
}

/// Whether another publisher could go on.
fn is_final(code: PublishDoneStatusCode) -> bool {
    matches!(
        code,
        PublishDoneStatusCode::TRACK_ENDED
            | PublishDoneStatusCode::SUBSCRIPTION_ENDED
            | PublishDoneStatusCode::EXPIRED
            | PublishDoneStatusCode::MALFORMED_TRACK
    )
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

// ---------------------------------------------------------------------------
// From the subscribers

impl MoQRelay {
    pub(super) fn forwarder(&mut self, track: TrackId) -> Option<&mut MoQSubscriptionForwarder> {
        self.tracks.get_mut(&track)?.forwarder.as_mut()
    }

    /// The one that can get subscribers.
    pub(super) fn track_named(&self, name: &FullTrackName) -> Option<(TrackId, &Track)> {
        let id = *self.names.get(name)?;
        Some((id, self.tracks.get(&id)?))
    }

    fn open_track(&mut self, name: &FullTrackName) -> TrackId {
        if let Some(track) = self.names.get(name) {
            return *track;
        }
        let track = TrackId(self.next_id());
        self.tracks.insert(track, Track::new(name.clone()));
        self.names.insert(name.clone(), track);
        track
    }

    pub(super) fn on_subscribe(&mut self, key: RequestKey, request: SubscribeRequest) {
        let track_id = self.open_track(&request.full_track_name);
        let timeout = request.params.rendezvous_timeout.unwrap_or_default();
        let timeout = timeout.min(self.settings.max_rendezvous_timeout);
        self.peers.set_request(key, Request::Waiting(track_id));
        if let Some(track) = self.tracks.get_mut(&track_id) {
            track.waiting.push(Waiting { key, request });
            if track.upstream.is_none() && !self.subscribe_upstream(track_id) {
                self.wait_for_publisher(track_id, key, timeout);
            }
        }
        self.after_track(track_id);
    }

    /// Nobody publishes the track now.
    fn wait_for_publisher(&mut self, track: TrackId, key: RequestKey, timeout: Duration) {
        if timeout.is_zero() {
            let track_state = self.tracks.get(&track);
            if track_state.is_some_and(|track| track.refusal.is_some()) {
                return; // There is a publisher, as for those who came before.
            }
            self.peers.remove_request(key);
            self.on_waiting_gone(track, key);
            let reason = "nobody publishes this track";
            return self
                .peers
                .reject(key, RequestErrorCode::DOES_NOT_EXIST, reason);
        }
        let at = self.now().checked_add(timeout);
        self.timers
            .arm(TimerId::Rendezvous(track, key.0, key.1), at);
    }

    pub(super) fn on_rendezvous_timeout(&mut self, track: TrackId, key: RequestKey) {
        let is_waiting = |track: &Track| track.upstream.is_none();
        if self.peers.request(key) == Some(&Request::Waiting(track))
            && self.tracks.get(&track).is_some_and(is_waiting)
        {
            self.peers.remove_request(key);
            self.on_waiting_gone(track, key);
            let reason = "nobody has published this track in time";
            self.peers.reject(key, RequestErrorCode::TIMEOUT, reason);
        }
    }

    pub(super) fn on_waiting_gone(&mut self, track_id: TrackId, key: RequestKey) {
        self.timers
            .arm(TimerId::Rendezvous(track_id, key.0, key.1), None);
        if let Some(track) = self.tracks.get_mut(&track_id) {
            track.waiting.retain(|waiting| waiting.key != key);
        }
        self.after_track(track_id);
    }

    /// Answers those whose turn it is: the publisher has given its own answer, and sends if they
    /// want data. Otherwise, the Largest Object could be old.
    fn serve_waiting(&mut self, track_id: TrackId) {
        loop {
            let Some(track) = self.tracks.get_mut(&track_id) else {
                return;
            };
            let upstream = track.upstream.as_ref();
            if !upstream.is_some_and(|upstream| upstream.is_established) {
                return;
            }
            let is_live = track.is_live();
            let mut waiting = track.waiting.iter();
            let Some(index) = waiting.position(|w| is_live || !wants_data(&w.request)) else {
                break;
            };
            let Waiting { key, request } = track.waiting.remove(index);
            self.timers
                .arm(TimerId::Rendezvous(track_id, key.0, key.1), None);
            self.accept(track_id, key, &request);
        }
        while let Some(track) = self.tracks.get_mut(&track_id)
            && track.is_live()
            && !track.waiting_updates.is_empty()
        {
            let update = track.waiting_updates.remove(0);
            self.apply_update(update.key, track_id, update.id, &update.params);
        }
        if let Some(track) = self.tracks.get_mut(&track_id)
            && track.is_live()
        {
            for key in std::mem::take(&mut track.waiting_offers) {
                if let Some(subscriber) = self.tracks_subscribers.get(&key).cloned() {
                    self.offer(track_id, key, &subscriber);
                }
            }
        }
    }

    /// Its SUBSCRIBE_TRACKS has ended.
    pub(super) fn remove_offers(&mut self, key: RequestKey) {
        let tracks = self.tracks.iter_mut();
        let tracks =
            tracks.filter_map(|(id, track)| track.waiting_offers.remove(&key).then_some(*id));
        for track in tracks.collect::<Vec<_>>() {
            self.after_track(track);
        }
    }

    fn accept(&mut self, track_id: TrackId, key: RequestKey, request: &SubscribeRequest) {
        let Some(track) = self.tracks.get_mut(&track_id) else {
            return;
        };
        let Some(forwarder) = &mut track.forwarder else {
            return;
        };
        let params = &request.params;
        let (id, ok) = match forwarder.add_subscriber(request) {
            Ok(added) => added,
            Err(error) => {
                self.peers.remove_request(key);
                return self.peers.answer(key, ControlMessage::RequestError(error));
            }
        };
        let largest = ok.largest;
        let subscriber = Subscriber {
            key,
            fills: 0,
            done: None,
            group_order: params.group_order,
            filter: params.filter.unwrap_or(LocationFilter::None),
        };
        track.subscribers.insert(id, subscriber);
        self.peers
            .set_request(key, Request::Subscriber(track_id, id));
        self.peers.answer(key, ControlMessage::SubscribeOk(ok));
        if let Some(group) = params.new_group_request {
            self.request_new_group(track_id, group);
        }
        if let Some(fill) = &params.fill
            && wants_data(request)
        {
            self.start_fill(track_id, id, None, fill, largest);
        }
    }

    /// It does not want the track any more.
    pub(super) fn on_subscriber_gone(&mut self, track_id: TrackId, id: SubscriberId) {
        self.remove_fills(track_id, id);
        if let Some(track) = self.tracks.get_mut(&track_id) {
            track.subscribers.remove(&id);
            track.waiting_updates.retain(|update| update.id != id);
            if let Some(forwarder) = &mut track.forwarder {
                forwarder.remove_subscriber(id);
            }
        }
        self.after_track(track_id);
    }

    pub(super) fn on_subscription_update(
        &mut self,
        key: RequestKey,
        track_id: TrackId,
        id: SubscriberId,
        params: RequestUpdateParameters,
    ) {
        let Some(track) = self.tracks.get_mut(&track_id) else {
            return;
        };
        let has_publisher = track.upstream.is_some();
        // Behind the others, in any case.
        let is_waiting = track.waiting_updates.iter().any(|update| update.id == id);
        let must_wait = params.forward == Some(true) && !track.is_live() && has_publisher;
        if is_waiting || must_wait {
            track
                .waiting_updates
                .push(WaitingUpdate { key, id, params });
        } else {
            self.apply_update(key, track_id, id, &params);
        }
        self.after_track(track_id);
    }

    fn apply_update(
        &mut self,
        key: RequestKey,
        track_id: TrackId,
        id: SubscriberId,
        params: &RequestUpdateParameters,
    ) {
        let Some(track) = self.tracks.get_mut(&track_id) else {
            return;
        };
        let Some(forwarder) = &mut track.forwarder else {
            return;
        };
        let ok = match forwarder.request_update(id, params) {
            Ok(ok) => ok,
            // The session ends the subscription then, and says so.
            Err(error) => return self.peers.answer(key, ControlMessage::RequestError(error)),
        };
        if let (Some(filter), Some(subscriber)) = (params.filter, track.subscribers.get_mut(&id)) {
            subscriber.filter = filter;
        }
        let largest = ok.largest;
        self.peers.answer(key, ControlMessage::RequestUpdateOk(ok));
        if let Some(group) = params.new_group_request {
            self.request_new_group(track_id, group);
        }
        if let Some(fill) = &params.fill {
            self.start_fill(track_id, id, Some(key.1), fill, largest);
        }
    }

    fn start_fill(
        &mut self,
        track_id: TrackId,
        id: SubscriberId,
        update: Option<RequestId>,
        fill: &FillParameters,
        largest: Option<AbsoluteLocation>,
    ) {
        let Some(track) = self.tracks.get(&track_id) else {
            return;
        };
        let (Some(subscriber), Some(forwarder)) = (track.subscribers.get(&id), &track.forwarder)
        else {
            return;
        };
        let properties = moqp::TrackProperties::try_from(forwarder.extensions());
        let default_order = properties.unwrap_or_default().default_publisher_group_order;
        let order = fill.group_order.or(subscriber.group_order);
        let order = order.or(default_order).unwrap_or_default();
        let filter = fill.filter.unwrap_or(subscriber.filter);
        // If it is empty, there is no stream (3.4).
        let Some(range) = moqp::to_fetch_range(filter, largest) else {
            return;
        };
        self.fill(track_id, id, update, range, order, fill.fill_timeout);
    }

    /// Asks the publisher, unless it has been asked already.
    fn request_new_group(&mut self, track_id: TrackId, group: u64) {
        if let Some(track) = self.tracks.get_mut(&track_id)
            && let (Some(forwarder), Some(upstream)) = (&mut track.forwarder, &mut track.upstream)
            && forwarder.new_group_request(group)
        {
            upstream.new_group = upstream.new_group.max(Some(group));
        }
    }

    // --- What we offer (PUBLISH)

    pub(super) fn offer(
        &mut self,
        track_id: TrackId,
        for_request: RequestKey,
        subscriber: &TracksSubscriber,
    ) {
        let session_id = for_request.0;
        let is_usable = self.peers.is_usable(session_id) && self.selects(subscriber, track_id);
        let Some(track) = self.tracks.get_mut(&track_id) else {
            return;
        };
        // Only what is published, and not to whoever has it.
        let publisher = track
            .upstream
            .as_ref()
            .filter(|upstream| upstream.is_publish);
        if !is_usable
            || publisher.is_none_or(|upstream| upstream.key.0 == session_id)
            || track.is_known_to(session_id)
        {
            return;
        }
        if subscriber.forward && !track.is_live() {
            track.waiting_offers.insert(for_request);
            return;
        }
        let Some(forwarder) = &mut track.forwarder else {
            return;
        };
        let mut request = forwarder.publish_request();
        let Ok(id) = forwarder.add_publish_subscriber(subscriber.forward) else {
            return;
        };
        if !subscriber.forward {
            request.params.forward = Some(false);
        }
        let what = Request::Subscriber(track_id, id);
        let request_id =
            self.peers
                .send_request(session_id, what, ControlMessage::Publish(request));
        if let Some(track) = self.tracks.get_mut(&track_id) {
            let subscriber = Subscriber {
                key: (session_id, request_id),
                fills: 0,
                done: None,
                group_order: None,
                filter: LocationFilter::None,
            };
            track.subscribers.insert(id, subscriber);
        }
    }

    pub(super) fn on_offer_failed(&mut self, key: RequestKey, name: &FullTrackName) {
        self.on_request_gone(key.0, key.1);
        self.report_blocked(key.0, name);
    }

    pub(super) fn on_publish_ok(&mut self, key: RequestKey, ok: PublishOk) {
        let Some(Request::Subscriber(track_id, id)) = self.peers.request(key).cloned() else {
            return;
        };
        let Some(forwarder) = self.forwarder(track_id) else {
            return;
        };
        if forwarder.publish_ok(id, &ok).is_err() {
            self.peers.command(key.0, cancelled(key.1));
            return self.on_request_gone(key.0, key.1);
        }
        if let Some(group) = ok.params.new_group_request {
            self.request_new_group(track_id, group);
        }
        self.after_track(track_id);
    }

    // --- The data

    pub(super) fn read_subscriber(
        &mut self,
        track_id: TrackId,
        id: SubscriberId,
    ) -> Option<TrackData> {
        let track = self.tracks.get_mut(&track_id)?;
        let forwarder = track.forwarder.as_mut()?;
        let subscriber = track.subscribers.get_mut(&id)?;
        let key = subscriber.key;
        let done = match forwarder.poll_read(id) {
            Some(TrackItem::PublishDone(done)) => done,
            Some(item) => {
                if let TrackItem::BeginSubgroup { data_stream_id, .. } = &item
                    && let Some(at) = forwarder.completed_at(id, *data_stream_id)
                {
                    // Its last object is there already.
                    let command = Command::SubgroupComplete {
                        request_id: key.1,
                        data_stream_id: *data_stream_id,
                        at,
                    };
                    self.peers.command(key.0, command);
                }
                self.arm_track(track_id);
                return Some(TrackData::new(key.1, item));
            }
            None => subscriber.done.take()?,
        };
        if subscriber.fills > 0 {
            subscriber.done = Some(done);
            return None;
        }
        track.subscribers.remove(&id);
        self.peers.remove_request(key);
        self.after_track(track_id);
        Some(TrackData::new(key.1, TrackItem::PublishDone(done)))
    }

    // --- After every change

    /// Keeps the rest in line with what has changed: who reads, the timer, what the publisher
    /// knows, and whether anybody still needs the track.
    pub(super) fn after_track(&mut self, track_id: TrackId) {
        self.sync_upstream(track_id);
        self.serve_waiting(track_id);
        self.sync_upstream(track_id);
        self.mark_readers(track_id);
        self.arm_track(track_id);
        if let Some(track) = self.tracks.get(&track_id)
            && track.upstream.is_none()
            && track.subscribers.is_empty()
            && track.waiting.is_empty()
        {
            if self.names.get(&track.name) == Some(&track_id) {
                let name = track.name.clone();
                self.names.remove(&name);
            }
            self.tracks.remove(&track_id);
            self.timers.arm(TimerId::Track(track_id), None);
            self.timers.arm(TimerId::Refusal(track_id), None);
        }
    }

    fn mark_readers(&mut self, track_id: TrackId) {
        let Some(track) = self.tracks.get(&track_id) else {
            return;
        };
        for (id, subscriber) in &track.subscribers {
            let reader = Reader::Subscriber(track_id, *id);
            self.peers.mark_ready(subscriber.key.0, reader);
        }
    }

    fn arm_track(&mut self, track_id: TrackId) {
        let track = self.tracks.get(&track_id);
        let forwarder = track.and_then(|track| track.forwarder.as_ref());
        let at = forwarder.and_then(MoQSubscriptionForwarder::poll_timeout);
        self.timers.arm(TimerId::Track(track_id), at);
    }
}

// ---------------------------------------------------------------------------
// To and from the publisher

impl MoQRelay {
    /// Asks the best publisher that has not failed yet. `false`: there is none.
    fn subscribe_upstream(&mut self, track_id: TrackId) -> bool {
        let Some(track) = self.tracks.get(&track_id) else {
            return false;
        };
        let first = track.waiting.first().map(|waiting| waiting.key.0);
        let first = first.or_else(|| Some(track.subscribers.values().next()?.key.0));
        let Some(asks) = first else {
            return false;
        };
        let publishers = self.publishers_of(&track.name, asks);
        let mut publishers = publishers.into_iter();
        let Some(publisher) = publishers.find(|id| !track.failed.contains(id)) else {
            return false;
        };
        let mut request = SubscribeRequest::new(track.name.clone());
        request.params.filter = Some(LocationFilter::NextObject);
        let forward = track.is_wanted();
        if !forward {
            request.params.forward = Some(false);
        }
        let groups = track.waiting.iter();
        let new_group = groups
            .filter_map(|w| w.request.params.new_group_request)
            .max();
        request.params.new_group_request = new_group;
        let what = Request::Upstream(track_id);
        let request_id =
            self.peers
                .send_request(publisher, what, ControlMessage::Subscribe(request));
        if let Some(track) = self.tracks.get_mut(&track_id) {
            track.upstream = Some(Upstream {
                key: (publisher, request_id),
                is_publish: false,
                is_established: false,
                forward,
                update: None,
                new_group,
                held: ItemQueue::default(),
            });
        }
        self.forget_refusal(track_id);
        true
    }

    /// Somebody publishes this namespace now. There may be SUBSCRIBEs that wait for it.
    pub(super) fn on_new_publisher(&mut self, namespace: &moqp::TrackNamespace) {
        let tracks = self.names.iter().filter(|(name, id)| {
            name.track_namespace.starts_with(namespace)
                && self
                    .tracks
                    .get(id)
                    .is_some_and(|track| track.upstream.is_none())
        });
        let mut tracks: Vec<_> = tracks.map(|(_, id)| *id).collect();
        tracks.sort_unstable();
        for track in tracks {
            self.subscribe_upstream(track);
        }
    }

    /// `largest` and `extensions`: what the publisher says about the track.
    fn establish(
        &mut self,
        track_id: TrackId,
        largest: Option<AbsoluteLocation>,
        extensions: Extensions,
    ) {
        let settings = self.settings.forwarder;
        let Some(track) = self.tracks.get_mut(&track_id) else {
            return;
        };
        if let Some(cache) = &mut self.cache {
            cache.end_live(&track.name);
            cache.set_extensions(&track.name, &extensions);
        }
        match &mut track.forwarder {
            Some(forwarder) => {
                forwarder.change_source();
                if let Some(largest) = largest {
                    forwarder.update_largest(largest);
                }
            }
            None => {
                let name = track.name.clone();
                let forwarder = MoQSubscriptionForwarder::with_track(name, largest, extensions);
                track.forwarder = Some(forwarder.with_settings(settings));
            }
        }
        if let Some(upstream) = &mut track.upstream {
            upstream.is_established = true;
        }
    }

    pub(super) fn on_subscribe_ok(&mut self, key: RequestKey, ok: SubscribeOk) {
        let Some(Request::Upstream(track_id)) = self.peers.request(key).cloned() else {
            return;
        };
        self.establish(track_id, ok.largest, ok.extensions);
        if let Some(track) = self.tracks.get_mut(&track_id)
            && let (Some(forwarder), Some(upstream)) = (&mut track.forwarder, &mut track.upstream)
            && let Some(group) = upstream.new_group.take()
        {
            // It was in the SUBSCRIBE.
            forwarder.new_group_request(group);
        }
        self.after_track(track_id);
    }

    /// The SUBSCRIBE has failed.
    pub(super) fn on_upstream_refused(
        &mut self,
        track_id: TrackId,
        key: RequestKey,
        error: RequestError,
    ) {
        let Some(track) = self.tracks.get_mut(&track_id) else {
            return;
        };
        if track
            .upstream
            .as_ref()
            .is_none_or(|upstream| upstream.key != key)
        {
            return;
        }
        track.upstream = None;
        track.failed.insert(key.0);
        if self.subscribe_upstream(track_id) {
            return self.after_track(track_id);
        }
        if error.error_code == RequestErrorCode::DUPLICATE_SUBSCRIPTION {
            // Requests have streams of their own, so the PUBLISH may come later than this.
            if let Some(track) = self.tracks.get_mut(&track_id) {
                track.refusal = Some(error);
            }
            let at = self.now().checked_add(PUBLISH_TIMEOUT);
            self.timers.arm(TimerId::Refusal(track_id), at);
            return self.after_track(track_id);
        }
        self.end_refused_track(track_id, error);
    }

    /// There is a publisher.
    fn forget_refusal(&mut self, track_id: TrackId) {
        if let Some(track) = self.tracks.get_mut(&track_id)
            && track.refusal.take().is_some()
        {
            self.timers.arm(TimerId::Refusal(track_id), None);
        }
    }

    pub(super) fn on_refusal_timeout(&mut self, track_id: TrackId) {
        if let Some(track) = self.tracks.get_mut(&track_id)
            && let Some(error) = track.refusal.take()
        {
            self.end_refused_track(track_id, error);
        }
    }

    fn end_refused_track(&mut self, track_id: TrackId, mut error: RequestError) {
        error.reason_phrase = format!("the publisher has refused: {}", error.reason_phrase);
        let reason = error.reason_phrase.clone();
        let done = PublishDone::new(PublishDoneStatusCode::INTERNAL_ERROR, reason);
        self.end_track(track_id, done, error);
    }

    pub(super) fn on_publish(&mut self, key: RequestKey, request: PublishRequest) {
        let name = request.full_track_name.clone();
        if !self.is_allowed(&name.track_namespace) {
            let reason = "this namespace may not be published here";
            return self
                .peers
                .reject(key, RequestErrorCode::UNAUTHORIZED, reason);
        }
        let track_id = self.open_track(&name);
        let proposed = request.params.forward.unwrap_or(true);
        let is_offered = self.is_wanted_by_prefix(&name, &request.extensions, key.0);
        let Some(track) = self.tracks.get_mut(&track_id) else {
            return;
        };
        // Who comes last has it.
        let old = track.upstream.take();
        track.failed.clear();
        let forward = proposed && (track.is_wanted() || is_offered);
        track.upstream = Some(Upstream {
            key,
            is_publish: true,
            is_established: false,
            forward,
            update: None,
            new_group: None,
            held: ItemQueue::default(),
        });
        if let Some(old) = old {
            self.peers.remove_request(old.key);
            self.peers.command(old.key.0, cancelled(old.key.1));
        }
        let mut ok = PublishOk::default();
        if proposed && !forward {
            ok.params.forward = Some(false);
        }
        self.forget_refusal(track_id);
        self.peers.set_request(key, Request::Upstream(track_id));
        self.peers.answer(key, ControlMessage::PublishOk(ok));
        self.establish(track_id, request.largest, request.extensions);
        // First those who have asked for this track, so that they do not get it twice.
        self.serve_waiting(track_id);
        self.offer_track(track_id);
        self.after_track(track_id);
    }

    /// The publisher has ended the subscription, or is gone.
    pub(super) fn on_upstream_lost(&mut self, track_id: TrackId, key: RequestKey, reason: &str) {
        let done = PublishDone::new(PublishDoneStatusCode::INTERNAL_ERROR, reason);
        self.on_upstream_done(track_id, key, done);
    }

    fn on_upstream_done(&mut self, track_id: TrackId, key: RequestKey, done: PublishDone) {
        let Some(track) = self.tracks.get_mut(&track_id) else {
            return;
        };
        if track
            .upstream
            .as_ref()
            .is_none_or(|upstream| upstream.key != key)
        {
            return;
        }
        track.upstream = None;
        track.failed.insert(key.0);
        if let Some(cache) = &mut self.cache {
            cache.end_live(&track.name);
        }
        if !is_final(done.status_code) && self.subscribe_upstream(track_id) {
            // Until then, nobody gets anything.
            if let Some(forwarder) = self.forwarder(track_id) {
                forwarder.change_source();
            }
            return self.after_track(track_id);
        }
        let error = RequestError::new(RequestErrorCode::DOES_NOT_EXIST, &*done.reason_phrase);
        self.end_track(track_id, to_downstream(done), error);
    }

    /// For the subscribers, the track ends when they have read what is there. Whoever has no
    /// answer yet gets the error.
    fn end_track(&mut self, track_id: TrackId, done: PublishDone, error: RequestError) {
        let now = self.now();
        let Some(track) = self.tracks.get_mut(&track_id) else {
            return;
        };
        if let Some(forwarder) = &mut track.forwarder {
            // It takes the end from anybody.
            let _ = forwarder.at(now).publish_done(RequestId::Local(0), done);
        }
        let waiting = std::mem::take(&mut track.waiting);
        let updates = std::mem::take(&mut track.waiting_updates);
        let name = track.name.clone();
        if self.names.get(&name) == Some(&track_id) {
            self.names.remove(&name);
        }
        for Waiting { key, .. } in waiting {
            self.timers
                .arm(TimerId::Rendezvous(track_id, key.0, key.1), None);
            self.peers.remove_request(key);
            self.peers
                .answer(key, ControlMessage::RequestError(error.clone()));
        }
        for update in updates {
            // It changes nothing any more.
            let ok = ControlMessage::RequestUpdateOk(RequestUpdateOk::default());
            self.peers.answer(update.key, ok);
        }
        self.after_track(track_id);
        self.retry_live_fetches(&name);
    }

    /// The track breaks the rules, so nobody may use it any more (12.1).
    pub(super) fn on_malformed(&mut self, name: &FullTrackName, error: &MoQPublishError) {
        if let Some(cache) = &mut self.cache {
            cache.remove_track(name);
        }
        self.reset_fetches(name, ResetStreamErrorCode::MALFORMED_TRACK);
        let Some((track_id, track)) = self.track_named(name) else {
            return;
        };
        if let Some(upstream) = &track.upstream {
            let (session_id, request_id) = upstream.key;
            let command = Command::Cancel {
                request_id,
                code: Some(ResetStreamErrorCode::MALFORMED_TRACK),
            };
            self.peers.remove_request((session_id, request_id));
            self.peers.command(session_id, command);
        }
        if let Some(track) = self.tracks.get_mut(&track_id) {
            track.upstream = None;
        }
        let reason = error.to_string();
        let done = PublishDone::new(PublishDoneStatusCode::MALFORMED_TRACK, &*reason);
        let error = RequestError::new(RequestErrorCode::MALFORMED_TRACK, reason);
        self.end_track(track_id, done, error);
    }

    // --- Updates

    /// Tells the publisher what has changed: whether anybody wants data, and new groups.
    fn sync_upstream(&mut self, track_id: TrackId) {
        let Some(track) = self.tracks.get_mut(&track_id) else {
            return;
        };
        let is_wanted = track.is_wanted();
        let has_subscribers = !track.subscribers.is_empty() || !track.waiting.is_empty();
        let Some(upstream) = &mut track.upstream else {
            return;
        };
        let key = upstream.key;
        if !upstream.is_publish && !has_subscribers {
            // Nobody wants it, and we can ask for it again.
            track.upstream = None;
            if let Some(cache) = &mut self.cache {
                cache.end_live(&track.name);
            }
            self.peers.remove_request(key);
            return self.peers.command(key.0, cancelled(key.1));
        }
        let new_group = upstream.new_group;
        let is_changed = upstream.forward != is_wanted || new_group.is_some();
        if !upstream.is_established || upstream.update.is_some() || !is_changed {
            return;
        }
        let mut params = RequestUpdateParameters::default();
        params.new_group_request = new_group;
        params.forward = (upstream.forward != is_wanted).then_some(is_wanted);
        upstream.new_group = None;
        upstream.forward = is_wanted;
        let is_resuming = params.forward == Some(true);
        let update = ControlMessage::RequestUpdate(RequestUpdate::new(key.1, params));
        let update_id = self
            .peers
            .send_request(key.0, Request::UpstreamUpdate(track_id), update);
        if let Some(track) = self.tracks.get_mut(&track_id)
            && let Some(upstream) = &mut track.upstream
        {
            upstream.update = Some((update_id, is_resuming));
        }
    }

    pub(super) fn on_upstream_updated(&mut self, key: RequestKey, ok: Option<RequestUpdateOk>) {
        if let Some(Request::UpstreamUpdate(track)) = self.peers.remove_request(key) {
            self.on_update_answered(track, key, ok);
        }
    }

    /// Our own session has refused the update, so the publisher never hears of it, and what we
    /// want of the track does not count there. That is the end of `request`, too.
    pub(super) fn on_update_refused(
        &mut self,
        update: RequestKey,
        request: RequestKey,
        error: &moqp::Error,
    ) {
        let Some(Request::UpstreamUpdate(track)) = self.peers.remove_request(update) else {
            return;
        };
        if self.peers.request(request) == Some(&Request::Upstream(track)) {
            self.peers.remove_request(request);
            self.peers.command(request.0, cancelled(request.1));
            let reason = format!("the publisher cannot be asked for more: {error}");
            self.on_upstream_lost(track, request, &reason);
        }
    }

    /// `None`: it has failed. That is the end of the subscription, and PUBLISH_DONE follows.
    pub(super) fn on_update_answered(
        &mut self,
        track_id: TrackId,
        key: RequestKey,
        ok: Option<RequestUpdateOk>,
    ) {
        let Some(track) = self.tracks.get_mut(&track_id) else {
            return;
        };
        let upstream = track.upstream.as_mut().filter(|upstream| {
            let update = upstream.update.map(|(update, _)| (upstream.key.0, update));
            update == Some(key)
        });
        let (Some(upstream), Some(ok)) = (upstream, ok) else {
            return;
        };
        upstream.update = None;
        if let (Some(largest), Some(forwarder)) = (ok.largest, &mut track.forwarder) {
            forwarder.update_largest(largest);
        }
        self.release_held(track_id);
    }

    // --- The data

    /// `true`: not now.
    fn hold(&mut self, track_id: TrackId, key: RequestKey, item: &TrackItem) -> bool {
        let track = self.tracks.get_mut(&track_id);
        let Some(upstream) = track.and_then(|track| track.upstream.as_mut()) else {
            return false;
        };
        if upstream.key != key || !upstream.is_resuming() {
            return false;
        }
        upstream.held.push(item.clone());
        if upstream.held.bytes() > MAX_HELD_BYTES {
            // Then without the answer. What we know of the track may be old.
            upstream.update = upstream.update.map(|(id, _)| (id, false));
            self.release_held(track_id);
        }
        true
    }

    /// Whoever has waited becomes a subscriber, with the Largest Object that we know now. What it
    /// covers comes before that: the publisher had sent it before the pause.
    fn release_held(&mut self, track_id: TrackId) {
        let mut held = VecDeque::new();
        let (mut key, mut largest) = (None, None);
        if let Some(track) = self.tracks.get_mut(&track_id)
            && let Some(upstream) = &mut track.upstream
        {
            held = upstream.held.take();
            key = Some(upstream.key);
            largest = track.forwarder.as_ref().and_then(|it| it.largest());
        }
        let (old, new) = split_at_largest(held, largest);
        self.replay(track_id, key, old);
        self.after_track(track_id);
        self.replay(track_id, key, new);
    }

    fn replay(&mut self, track_id: TrackId, key: Option<RequestKey>, items: Vec<TrackItem>) {
        for item in items {
            // It ends if the track turns out to be malformed.
            if let Some(key) = key
                && self.peers.request(key) == Some(&Request::Upstream(track_id))
            {
                self.on_live_item(track_id, key, item);
            }
        }
    }

    pub(super) fn on_live_item(&mut self, track_id: TrackId, key: RequestKey, item: TrackItem) {
        let now = self.now();
        if let TrackItem::PublishDone(done) = item {
            self.peers.remove_request(key);
            return self.on_upstream_done(track_id, key, done);
        }
        if self.hold(track_id, key, &item) {
            return;
        }
        let Some(track) = self.tracks.get_mut(&track_id) else {
            return;
        };
        let written = match &mut self.cache {
            Some(cache) => cache.write_live(&track.name, &item, now),
            None => Ok(Verdict::Forward),
        };
        let Some(forwarder) = &mut track.forwarder else {
            return;
        };
        let mut complete = Vec::new();
        if let TrackItem::EndOfSubgroup { data_stream_id } = &item {
            complete = forwarder.readers_of(key.1, *data_stream_id);
        }
        if let TrackItem::BeginObject { .. } | TrackItem::Datagram { .. } = &item {
            track.failed.clear();
        }
        let consumed = written.map(|verdict| match (&item, verdict) {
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
        });
        match consumed {
            Ok(Ok(())) => {}
            Ok(Err(error)) => {
                // The session has checked all this.
                let error = match error {
                    moqp::Error::MoQPublishError(error) => error,
                    _ => MoQPublishError::MalformedTrack("the data has no stream"),
                };
                let name = track.name.clone();
                return self.on_malformed(&name, &error);
            }
            Err(error) => {
                let name = track.name.clone();
                return self.on_malformed(&name, &error);
            }
        }
        for (id, data_stream_id) in complete {
            if let Some(subscriber) = track.subscribers.get(&id) {
                let (session_id, request_id) = subscriber.key;
                let command = Command::SubgroupComplete {
                    request_id,
                    data_stream_id,
                    at: now,
                };
                self.peers.command(session_id, command);
            }
        }
        self.mark_readers(track_id);
        self.arm_track(track_id);
        if !self.waiting_for_live.is_empty()
            && let Some(track) = self.tracks.get(&track_id)
        {
            let name = track.name.clone();
            self.retry_live_fetches(&name);
        }
    }

    // --- TRACK_STATUS

    pub(super) fn on_track_status(&mut self, key: RequestKey, request: TrackStatus) {
        if let Some((_, track)) = self.track_named(&request.full_track_name)
            && track.is_live()
            && let Some(forwarder) = &track.forwarder
        {
            let mut ok = TrackStatusOk::default();
            ok.largest = forwarder.largest();
            ok.track_properties = forwarder.extensions().clone();
            return self.peers.answer(key, ControlMessage::TrackStatusOk(ok));
        }
        self.peers.set_request(key, Request::TrackStatus);
        let status = StatusFor::Request(key);
        if !self.ask_status(&request.full_track_name, key.0, status) {
            self.peers.remove_request(key);
            let reason = "nobody publishes this track";
            self.peers
                .reject(key, RequestErrorCode::DOES_NOT_EXIST, reason);
        }
    }

    pub(super) fn ask_status(
        &mut self,
        name: &FullTrackName,
        asks: SessionId,
        status: StatusFor,
    ) -> bool {
        let publishers = self.all_publishers_of(name, asks);
        let Some(publisher) = publishers.first() else {
            return false;
        };
        let request = TrackStatus::new(name.clone());
        let what = Request::UpstreamStatus(status);
        self.peers
            .send_request(*publisher, what, ControlMessage::TrackStatus(request));
        true
    }

    /// Whoever has published just this track comes first.
    pub(super) fn all_publishers_of(
        &self,
        name: &FullTrackName,
        asks: SessionId,
    ) -> Vec<SessionId> {
        let track = self.track_named(name);
        let upstream = track.and_then(|(_, track)| track.upstream.as_ref());
        let first = upstream.map(|upstream| upstream.key.0);
        let first = first.filter(|id| *id != asks && self.peers.is_usable(*id));
        let mut publishers = self.publishers_of(name, asks);
        publishers.retain(|id| Some(*id) != first);
        first.into_iter().chain(publishers).collect()
    }

    pub(super) fn on_track_status_answer(
        &mut self,
        key: RequestKey,
        answer: Result<TrackStatusOk, RequestError>,
    ) {
        if let Some(Request::UpstreamStatus(status)) = self.peers.remove_request(key) {
            self.on_status(status, key.0, answer);
        }
    }

    pub(super) fn on_status(
        &mut self,
        status: StatusFor,
        publisher: SessionId,
        answer: Result<TrackStatusOk, RequestError>,
    ) {
        match status {
            StatusFor::Request(request) => {
                if self.peers.remove_request(request) != Some(Request::TrackStatus) {
                    return; // It has gone.
                }
                let answer =
                    answer.map_or_else(ControlMessage::RequestError, ControlMessage::TrackStatusOk);
                self.peers.answer(request, answer);
            }
            StatusFor::Fetch(fetch) => self.on_fetch_status(fetch, publisher, answer),
        }
    }

    /// Whether a PUBLISH of this track goes to somebody who wants data.
    fn is_wanted_by_prefix(
        &self,
        name: &FullTrackName,
        extensions: &Extensions,
        publisher: SessionId,
    ) -> bool {
        let mut subscribers = self.tracks_subscribers.iter();
        subscribers.any(|((session_id, _), subscriber)| {
            *session_id != publisher && subscriber.forward && subscriber.selects(name, extensions)
        })
    }

    pub(super) fn subscriber_mut(
        &mut self,
        track: TrackId,
        id: SubscriberId,
    ) -> Option<&mut Subscriber> {
        self.tracks.get_mut(&track)?.subscribers.get_mut(&id)
    }

    /// A stream of the subscription that is not one of the forwarder.
    pub(super) fn fill_ended(&mut self, track: TrackId, id: SubscriberId) {
        if let Some(subscriber) = self.subscriber_mut(track, id) {
            subscriber.fills = subscriber.fills.saturating_sub(1);
            let session_id = subscriber.key.0;
            self.peers
                .mark_ready(session_id, Reader::Subscriber(track, id));
        }
    }
}
