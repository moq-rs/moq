//! A `MoQSubscriptionForwarder` with tasks: one for each subscriber, and one for each of its
//! streams.

use std::collections::HashMap;
use std::future::pending;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Instant;

use moqr::{MoQSubscriptionForwarder, SubscriberId};
use moqt::proto::{DataStreamId, ResetStreamErrorCode, SubscribeRequest, TrackItem};
use moqt::{Error, IncomingRequest, StreamPublisher};
use tokio::sync::{Notify, oneshot};
use tokio::task::JoinSet;

/// One track for many subscribers, of any session.
#[derive(Debug, Clone)]
pub struct Forwarder(Arc<Shared>);

#[derive(Debug)]
struct Shared {
    forwarder: Mutex<MoQSubscriptionForwarder>,
    changed: Notify,
}

/// Whatever ends the task of a subscriber, the forwarder does not keep it.
struct Subscriber<'a>(&'a Forwarder, SubscriberId);

impl Drop for Subscriber<'_> {
    fn drop(&mut self) {
        self.0
            .with(|forwarder, _| forwarder.remove_subscriber(self.1));
    }
}

impl Forwarder {
    pub fn new(forwarder: MoQSubscriptionForwarder) -> Self {
        Self(Arc::new(Shared {
            forwarder: Mutex::new(forwarder),
            changed: Notify::new(),
        }))
    }

    /// For the source: `forwarder.at(now)` takes its items. Everybody looks what is new after this.
    pub fn with<T>(&self, action: impl FnOnce(&mut MoQSubscriptionForwarder, Instant) -> T) -> T {
        let forwarder = self.0.forwarder.lock();
        let mut forwarder = forwarder.unwrap_or_else(PoisonError::into_inner);
        let result = action(&mut forwarder, Instant::now());
        drop(forwarder);
        self.0.changed.notify_waiters();
        result
    }

    /// Until `poll` finds something. Nothing is lost if the future is dropped.
    async fn next<T>(&self, mut poll: impl FnMut(&mut MoQSubscriptionForwarder) -> Option<T>) -> T {
        loop {
            let mut changed = std::pin::pin!(self.0.changed.notified());
            changed.as_mut().enable();
            let deadline = {
                let forwarder = self.0.forwarder.lock();
                let mut forwarder = forwarder.unwrap_or_else(PoisonError::into_inner);
                let now = Instant::now();
                if forwarder.poll_timeout().is_some_and(|at| at <= now) {
                    forwarder.handle_timeout(now);
                    self.0.changed.notify_waiters();
                }
                if let Some(found) = poll(&mut forwarder) {
                    return found;
                }
                forwarder.poll_timeout()
            };
            let timeout = async {
                match deadline {
                    Some(at) => tokio::time::sleep_until(at.into()).await,
                    None => pending().await,
                }
            };
            tokio::select! {
                () = changed => {}
                () = timeout => {}
            }
        }
    }

    /// Answers a SUBSCRIBE for this track, and sends it until one side ends it.
    pub async fn serve(&self, request: IncomingRequest<SubscribeRequest>) -> Result<(), Error> {
        let (id, ok) = match self.with(|forwarder, _| forwarder.add_subscriber(&request)) {
            Ok(added) => added,
            Err(error) => return request.reject(error),
        };
        let _subscriber = Subscriber(self, id);
        let mut track = request.accept(ok)?;
        log::info!("a subscriber has come");
        let mut updates = track.take_updates()?;
        let mut streams = JoinSet::new();
        let mut resets = HashMap::new();
        loop {
            let item = tokio::select! {
                update = updates.next() => {
                    let Some(update) = update? else {
                        return Ok(());
                    };
                    let updated = self.with(|forwarder, _| {
                        forwarder.request_update(id, &update.params)
                    });
                    match updated {
                        Ok(ok) => update.accept(ok)?,
                        Err(error) => return update.reject(error),
                    }
                    continue;
                }
                Some(ended) = streams.join_next() => {
                    if let Ok(data_stream_id) = ended {
                        resets.remove(&data_stream_id);
                    }
                    continue;
                }
                item = self.next(|forwarder| forwarder.poll_read(id)) => item,
            };
            match item {
                TrackItem::BeginSubgroup {
                    data_stream_id,
                    group,
                    subgroup,
                    priority,
                    options,
                } => {
                    let stream = track.begin_subgroup(group, subgroup, priority, options);
                    let stream = stream.await?;
                    let (reset, was_reset) = oneshot::channel();
                    resets.insert(data_stream_id, reset);
                    let this = self.clone();
                    streams.spawn(async move {
                        let sent = this.send(id, data_stream_id, stream, was_reset).await;
                        if let Err(error) = sent {
                            log::debug!("a stream has ended early: {error}");
                        }
                        data_stream_id
                    });
                }
                // It is in the middle of something, and may be waiting there.
                TrackItem::Reset {
                    data_stream_id,
                    code,
                } => {
                    if let Some(reset) = resets.remove(&data_stream_id) {
                        let _ = reset.send(code);
                    }
                }
                TrackItem::Datagram {
                    header,
                    payload,
                    last_in_group,
                    ..
                } => track.datagram(header, payload, last_in_group)?,
                TrackItem::PublishDone(done) => {
                    while streams.join_next().await.is_some() {}
                    return track.publish_done(done);
                }
                _ => {}
            }
        }
    }

    /// One stream of one subscriber.
    async fn send(
        &self,
        id: SubscriberId,
        data_stream_id: DataStreamId,
        mut stream: StreamPublisher,
        was_reset: oneshot::Receiver<ResetStreamErrorCode>,
    ) -> Result<(), Error> {
        let result = tokio::select! {
            result = self.send_objects(id, data_stream_id, &mut stream) => result,
            Ok(code) = was_reset => Ok(Some(code)),
        };
        match result {
            Ok(None) => stream.end_of_subgroup(),
            Ok(Some(code)) => stream.reset(code),
            Err(error) => {
                // Such as a delivery timeout. The other streams go on.
                self.with(|forwarder, _| forwarder.delivery_cancelled(id, data_stream_id));
                Err(error)
            }
        }
    }

    /// Returns at the end, with a code if it is no good one.
    async fn send_objects(
        &self,
        id: SubscriberId,
        data_stream_id: DataStreamId,
        stream: &mut StreamPublisher,
    ) -> Result<Option<ResetStreamErrorCode>, Error> {
        loop {
            let next = self.next(|forwarder| forwarder.poll_stream(id, data_stream_id));
            match next.await {
                TrackItem::BeginObject {
                    header, length, at, ..
                } => stream.begin_object(header, length, at).await?,
                TrackItem::ObjectPayload { payload, .. } => stream.object_payload(payload).await?,
                TrackItem::Reset { code, .. } => return Ok(Some(code)),
                _ => return Ok(None),
            }
        }
    }
}
