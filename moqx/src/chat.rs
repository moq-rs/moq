//! A chat, after moxygen's `samples/chat`. It works on any session: with a relay, or directly with
//! another one who chats.
//!
//! Everybody has a namespace, `moq-chat/<chat>/<user>/<device>/<seconds since 1970>`, and in it a
//! track, `chat`. Each line is a group with one object. Both sides of a session tell each other of
//! their namespaces, and subscribe to those that they learn of.

use std::collections::BTreeMap;
use std::collections::btree_map::Entry;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, SystemTime};

use bytes::Bytes;
use moqr::MoQForwarder;
use moqt::proto::RequestId;
use moqt::proto::code::{PublishDoneStatusCode, RequestErrorCode};
use moqt::proto::filter::LocationFilter;
use moqt::proto::message::{
    PublishDone, PublishNamespace, PublishNamespaceOk, RequestError, SubscribeNamespace,
    SubscribeNamespaceOk, SubscribeRequest,
};
use moqt::proto::object::{
    BeginSubgroupOptions, DataStreamId, ObjectHeader, ObjectStatus, ReceivedItem, SubgroupIdFormat,
    TrackConsumer, TrackItem,
};
use moqt::proto::parameter::SubscribeParameters;
use moqt::proto::track::{FullTrackName, TrackNamespace};
use moqt::{Error, IncomingRequest, MoQTSession, NamespaceEvent, NamespacePublishHandle, Request};
use tokio::sync::{mpsc, watch};
use tokio::task::{AbortHandle, JoinSet};
use tokio::time::timeout;

use crate::forwarder::Forwarder;

/// How long the others have for our last words.
const FAREWELL: Duration = Duration::from_secs(2);
/// Of one session. Those who come after that are not heard.
const MAX_PEOPLE: usize = 1000;
/// Our track has only one source.
const SOURCE: RequestId = RequestId::Local(0);

/// Somebody else.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
#[non_exhaustive]
pub struct Person {
    pub user: String,
    pub device: String,
}

impl Person {
    pub fn new(user: impl Into<String>, device: impl Into<String>) -> Self {
        let (user, device) = (user.into(), device.into());
        Self { user, device }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum ChatEvent {
    /// We hear them now.
    Joined(Person),
    Said(Person, String),
    Left(Person),
}

/// One of those who chat, with any number of sessions.
#[derive(Debug, Clone)]
pub struct Chat(Arc<Shared>);

#[derive(Debug)]
struct Shared {
    user: String,
    /// Of everybody in this chat.
    prefix: TrackNamespace,
    namespace: TrackNamespace,
    track: Forwarder,
    next_group: Mutex<u64>,
    events: mpsc::Sender<ChatEvent>,
    has_left: Over,
}

/// Of one session: whether its tasks have to end.
#[derive(Debug, Clone)]
struct Over(Arc<watch::Sender<bool>>);

impl Over {
    fn new() -> Self {
        Self(Arc::new(watch::Sender::new(false)))
    }

    fn set(&self) {
        self.0.send_replace(true);
    }

    async fn wait(&self) {
        // It cannot fail: we have the sender.
        let _ = self.0.subscribe().wait_for(|is_over| *is_over).await;
    }
}

fn seconds() -> u64 {
    let now = SystemTime::UNIX_EPOCH.elapsed();
    now.unwrap_or_default().as_secs()
}

fn track_name(namespace: TrackNamespace) -> FullTrackName {
    FullTrackName::new(namespace, "chat")
}

/// It comes from somebody else, and goes to a terminal.
fn printable(text: &[u8]) -> String {
    let text = String::from_utf8_lossy(text);
    text.chars().filter(|char| !char.is_control()).collect()
}

impl Chat {
    /// `events`: what the others do. Whoever does not read them stops hearing.
    pub fn new(id: &str, user: &str, device: &str, events: mpsc::Sender<ChatEvent>) -> Self {
        Self::since(seconds(), id, user, device, events)
    }

    /// `since`: seconds since 1970. If a device comes twice, the later one counts.
    pub fn since(
        since: u64,
        id: &str,
        user: &str,
        device: &str,
        events: mpsc::Sender<ChatEvent>,
    ) -> Self {
        let prefix = TrackNamespace::new(["moq-chat", id].map(str::to_owned));
        let rest = [user.to_owned(), device.to_owned(), since.to_string()];
        let namespace = prefix.join(&TrackNamespace::new(rest));
        let track = MoQForwarder::new(track_name(namespace.clone()));
        Self(Arc::new(Shared {
            user: user.to_owned(),
            prefix,
            namespace,
            track: Forwarder::new(track),
            next_group: Mutex::new(0),
            events,
            has_left: Over::new(),
        }))
    }

    /// How many hear us.
    pub fn listeners(&self) -> usize {
        let track = &self.0.track;
        track.with(|forwarder, _| forwarder.num_forwarding_subscribers())
    }

    /// To everybody who hears us now.
    pub fn say(&self, line: &str) -> Result<(), Error> {
        self.publish(ObjectStatus::Normal, line)
    }

    /// The last thing to do. All sessions end when the others know.
    pub fn leave(&self) -> Result<(), Error> {
        self.publish(ObjectStatus::EndOfTrack, "")?;
        let done = PublishDone::new(PublishDoneStatusCode::TRACK_ENDED, "");
        self.give([TrackItem::PublishDone(done)])?;
        self.0.has_left.set();
        Ok(())
    }

    fn publish(&self, status: ObjectStatus, text: &str) -> Result<(), Error> {
        // Also keeps the lines in their order.
        let next_group = self.0.next_group.lock();
        let mut next_group = next_group.unwrap_or_else(PoisonError::into_inner);
        let group = *next_group;
        *next_group += 1;
        let data_stream_id = DataStreamId::new(group);
        let options = BeginSubgroupOptions::default()
            .with_begins_with_first_object(true)
            .with_contains_last_in_group(true);
        let header = ObjectHeader::new(group, 0)
            .with_status(status)
            .with_subgroup(0);
        let payload = Bytes::copy_from_slice(text.as_bytes());
        let mut items = vec![
            TrackItem::BeginSubgroup {
                data_stream_id,
                group,
                subgroup: SubgroupIdFormat::Zero,
                priority: None,
                options,
            },
            TrackItem::BeginObject {
                data_stream_id,
                header,
                length: payload.len() as u64,
                at: std::time::Instant::now(),
            },
        ];
        if !payload.is_empty() {
            items.push(TrackItem::ObjectPayload {
                data_stream_id,
                payload,
            });
        }
        items.push(TrackItem::EndOfSubgroup { data_stream_id });
        self.give(items)
    }

    fn give(&self, items: impl IntoIterator<Item = TrackItem>) -> Result<(), Error> {
        self.0.track.with(|forwarder, now| {
            let mut items = items.into_iter();
            items.try_for_each(|item| forwarder.at(now).consume(SOURCE, item))
        })?;
        Ok(())
    }

    /// Who has this namespace, and since when. `None`: it is not of this chat.
    fn person(&self, namespace: &TrackNamespace) -> Option<(Person, u64)> {
        let rest = namespace.strip_prefix(&self.0.prefix)?;
        let [user, device, since] = &rest.0[..] else {
            return None;
        };
        let since = std::str::from_utf8(since).ok()?.parse().ok()?;
        Some((Person::new(printable(user), printable(device)), since))
    }

    /// Chats with whoever is at the other end, until that ends or we leave.
    pub async fn run(&self, session: MoQTSession) -> Result<(), Error> {
        // The tasks that send our track, and all others. The latter end after `over`.
        let (mut speakers, mut tasks) = (JoinSet::new(), JoinSet::new());
        let over = Over::new();
        let mut people: BTreeMap<Person, (u64, AbortHandle)> = BTreeMap::new();
        // Both sides ask at the same time, so we have to answer while we wait.
        tasks.spawn(self.clone().announce(session.clone(), over.clone()));
        let (found, mut namespaces) = mpsc::channel(16);
        tasks.spawn(self.clone().discover(session.clone(), found, over.clone()));
        let result = loop {
            let namespace = tokio::select! {
                () = self.0.has_left.wait() => break Ok(()),
                Some(_) = tasks.join_next() => continue,
                Some(_) = speakers.join_next() => continue,
                Some(namespace) = namespaces.recv() => namespace,
                request = session.next_request() => match request {
                    Ok(Some(request)) => match self.answer(request, &over, &mut speakers, &mut tasks) {
                        Ok(Some(namespace)) => namespace,
                        Ok(None) => continue,
                        Err(error) => break Err(error),
                    },
                    Ok(None) => break Ok(()),
                    Err(error) => break Err(error),
                },
            };
            let Some((person, since)) = self.person(&namespace) else {
                continue;
            };
            if person.user == self.0.user {
                continue;
            }
            people.retain(|_, (_, task)| !task.is_finished());
            let is_full = people.len() >= MAX_PEOPLE;
            let listen =
                self.clone()
                    .listen(session.clone(), person.clone(), namespace, over.clone());
            match people.entry(person) {
                Entry::Vacant(_) if is_full => log::warn!("there are too many people"),
                Entry::Vacant(entry) => {
                    entry.insert((since, tasks.spawn(listen)));
                }
                // The same again, from the other request, or an old one.
                Entry::Occupied(entry) if entry.get().0 >= since => {}
                Entry::Occupied(mut entry) => {
                    let (_, before) = entry.insert((since, tasks.spawn(listen)));
                    before.abort();
                }
            }
        };
        // First our last words, because some do not listen any more when a namespace is gone.
        let farewell = async {
            while speakers.join_next().await.is_some() {}
            over.set();
            while tasks.join_next().await.is_some() {}
        };
        if timeout(FAREWELL, farewell).await.is_err() {
            log::info!("somebody does not take our last words");
        }
        if result.is_ok() {
            // A close would overtake them.
            if timeout(FAREWELL, session.drain()).await.is_err() {
                session.close().await;
            }
        }
        result
    }

    /// Returns a namespace if the peer tells of one.
    fn answer(
        &self,
        request: Request,
        over: &Over,
        speakers: &mut JoinSet<()>,
        tasks: &mut JoinSet<()>,
    ) -> Result<Option<TrackNamespace>, Error> {
        match request {
            Request::PublishNamespace(request) => {
                let namespace = request.track_namespace.clone();
                if self.person(&namespace).is_none() {
                    let code = RequestErrorCode::UNINTERESTED;
                    request.reject(RequestError::new(code, "it is not of this chat"))?;
                    return Ok(None);
                }
                let mut published = request.accept(PublishNamespaceOk::default())?;
                let over = over.clone();
                tasks.spawn(async move {
                    // Who goes says so in the track, after the last words.
                    tokio::select! {
                        _ = published.closed() => {}
                        () = over.wait() => {}
                    }
                });
                Ok(Some(namespace))
            }
            Request::SubscribeNamespace(request) => {
                let prefix = request.track_namespace_prefix.clone();
                let subscriber = request.accept(SubscribeNamespaceOk::default())?;
                tasks.spawn(self.clone().report(prefix, subscriber, over.clone()));
                Ok(None)
            }
            Request::Subscribe(request) => {
                if request.full_track_name == track_name(self.0.namespace.clone()) {
                    speakers.spawn(self.clone().speak(request));
                } else {
                    let code = RequestErrorCode::DOES_NOT_EXIST;
                    request.reject(RequestError::new(code, "no such track"))?;
                }
                Ok(None)
            }
            request => {
                let code = RequestErrorCode::NOT_SUPPORTED;
                request.reject(RequestError::new(code, "this is only a chat"))?;
                Ok(None)
            }
        }
    }

    async fn announce(self, session: MoQTSession, over: Over) {
        let request = PublishNamespace::new(self.0.namespace.clone());
        match session.publish_namespace(request).await {
            Ok(mut published) => tokio::select! {
                _ = published.closed() => log::info!("the peer does not want us any more"),
                () = over.wait() => {}
            },
            // It may still ask for namespaces.
            Err(error) => log::info!("the peer does not take our namespace: {error}"),
        }
    }

    async fn discover(self, session: MoQTSession, found: mpsc::Sender<TrackNamespace>, over: Over) {
        let request = SubscribeNamespace::new(self.0.prefix.clone());
        let mut namespaces = match session.subscribe_namespace(request).await {
            Ok(namespaces) => namespaces,
            // It may still tell us with PUBLISH_NAMESPACE.
            Err(error) => return log::info!("the peer does not tell who is here: {error}"),
        };
        loop {
            let event = tokio::select! {
                event = namespaces.next() => event,
                () = over.wait() => return,
            };
            match event {
                Ok(Some(NamespaceEvent::Namespace(namespace))) => {
                    if found.send(namespace).await.is_err() {
                        return;
                    }
                }
                Ok(Some(_)) => {}
                Ok(None) | Err(_) => return,
            }
        }
    }

    /// For a peer that asks who is here. That is only us: this is no relay.
    async fn report(
        self,
        prefix: TrackNamespace,
        mut subscriber: NamespacePublishHandle,
        over: Over,
    ) {
        let ours = &self.0.namespace;
        let is_asked = ours.starts_with(&prefix);
        if is_asked && subscriber.namespace(ours).is_err() {
            return;
        }
        tokio::select! {
            _ = subscriber.closed() => {}
            () = over.wait() => {
                if is_asked {
                    let _ = subscriber.namespace_done(ours);
                }
                let _ = subscriber.finish();
            }
        }
    }

    async fn speak(self, request: IncomingRequest<SubscribeRequest>) {
        let result = self.0.track.serve(request).await;
        log::info!("somebody does not listen any more: {result:?}");
    }

    async fn listen(
        self,
        session: MoQTSession,
        person: Person,
        namespace: TrackNamespace,
        over: Over,
    ) {
        let request = SubscribeRequest::new(track_name(namespace))
            .with_params(SubscribeParameters::default().with_filter(LocationFilter::NextObject));
        let mut subscription = match session.subscribe(request).await {
            Ok(subscription) => subscription,
            Err(error) => return log::info!("cannot hear {person:?}: {error}"),
        };
        let events = &self.0.events;
        let _ = events.send(ChatEvent::Joined(person.clone())).await;
        loop {
            let item = tokio::select! {
                // First what is there. If the session has ended, these are their last words.
                biased;
                item = subscription.next_object() => item,
                () = over.wait() => return,
            };
            match item {
                Ok(Some(ReceivedItem::Object(object))) if !object.payload.is_empty() => {
                    let said = ChatEvent::Said(person.clone(), printable(&object.payload));
                    let _ = events.send(said).await;
                }
                Ok(Some(ReceivedItem::Other(TrackItem::PublishDone(_))) | None) | Err(_) => break,
                Ok(Some(_)) => {}
            }
        }
        let _ = events.send(ChatEvent::Left(person)).await;
    }
}
