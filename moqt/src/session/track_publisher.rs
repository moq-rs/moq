use std::future::poll_fn;

use bytes::Bytes;
use moqp::{
    BeginSubgroupOptions, Command, ControlMessage, DataStreamId, Goaway, ObjectHeader, PublishDone,
    PublishDoneStatusCode, PublishOk, PublishStateNotify, RequestId, RequestUpdate,
    RequestUpdateOk, RequestUpdateParameters, ResetStreamErrorCode, SubgroupIdFormat, TrackItem,
};

use super::state::Handle;
use super::stream_publisher::ObjectWriter;
use super::subscription_handle::{answer, next_update, request_update};
use super::{FetchStreamPublisher, IncomingRequest, StreamPublisher};
use crate::Error;

/// A track that we send. If it is dropped, the subscription ends with INTERNAL_ERROR:
/// use `publish_done` to say why.
///
/// If the subscriber has cancelled the subscription, `Error::DeliveryCancelled` says so.
#[derive(Debug)]
#[must_use = "a track that is dropped ends"]
pub struct TrackPublisher {
    handle: Handle,
    request_id: RequestId,
    publish_ok: Option<PublishOk>,
    is_accepted: bool,
    is_done: bool,
}

impl TrackPublisher {
    /// For a PUBLISH that has no answer yet.
    pub(super) fn new(handle: Handle, request_id: RequestId) -> Self {
        Self {
            handle,
            request_id,
            publish_ok: None,
            is_accepted: false,
            is_done: false,
        }
    }

    /// For a SUBSCRIBE.
    pub(super) fn accepted(handle: Handle, request_id: RequestId) -> Self {
        let mut publisher = Self::new(handle, request_id);
        publisher.is_accepted = true;
        publisher
    }

    pub(super) async fn wait_for_ok(&mut self) -> Result<(), Error> {
        if let ControlMessage::PublishOk(ok) = answer(&self.handle, self.request_id).await? {
            self.publish_ok = Some(ok);
        }
        self.is_accepted = true;
        Ok(())
    }

    /// How the subscriber wants the track that we have offered. `None`: it has begun with
    /// a SUBSCRIBE, which says it.
    ///
    /// At draft 22 this has no parameters. They come from `next_update`.
    pub fn publish_ok(&self) -> Option<&PublishOk> {
        self.publish_ok.as_ref()
    }

    /// As in the events of `MoQSession::next_event`.
    pub fn request_id(&self) -> RequestId {
        self.request_id
    }

    /// Begins a stream. Several can be open at a time, and each may be in a task of its
    /// own. So a new one that is more important does not have to wait for an old one.
    ///
    /// This returns at once, unless too much of this track waits already. What waits for
    /// room is `StreamPublisher::object`.
    ///
    /// `priority`: `None` is that of the track. It is an error if the subscriber has
    /// turned `forward` off.
    ///
    /// If the future is dropped, there is no stream.
    pub async fn begin_subgroup(
        &mut self,
        group: u64,
        subgroup: SubgroupIdFormat,
        priority: Option<u8>,
        options: BeginSubgroupOptions,
    ) -> Result<StreamPublisher, Error> {
        let item = |data_stream_id| TrackItem::BeginSubgroup {
            data_stream_id,
            group,
            subgroup,
            priority,
            options,
        };
        let writer = begin_stream(&self.handle, self.request_id, item).await?;
        Ok(StreamPublisher::new(writer))
    }

    /// Begins a fill: what was published before the subscription, up to the Largest Object of
    /// our answer. The subscriber asks for it with `fill` in the parameters of its SUBSCRIBE or
    /// of an update. `update`: the `request_id` of that update. `None`: it was the SUBSCRIBE.
    ///
    /// It is an error if nobody has asked, or if there is nothing to fill. If we cannot do it,
    /// `FetchStreamPublisher::reset` says so.
    ///
    /// Only draft 22 has this. At draft 18, a subscriber asks with a FETCH of its own.
    pub async fn begin_fill(
        &mut self,
        update: Option<RequestId>,
    ) -> Result<FetchStreamPublisher, Error> {
        let item = |data_stream_id| TrackItem::BeginFill {
            data_stream_id,
            update,
        };
        let writer = begin_stream(&self.handle, self.request_id, item).await?;
        Ok(FetchStreamPublisher::new(writer))
    }

    /// Sends an object in a datagram, or never: if it is too large, or the network is too
    /// slow.
    pub fn datagram(
        &mut self,
        header: ObjectHeader,
        payload: Bytes,
        last_in_group: bool,
    ) -> Result<(), Error> {
        self.handle.with(|state| {
            let at = state.now();
            let item = TrackItem::Datagram {
                header,
                payload,
                last_in_group,
                at,
            };
            state.publish(self.request_id, item)
        })
    }

    /// What the subscriber wants to change: `forward`, the priority, the filter. An
    /// answer that is no `accept` ends the subscription. `None`: there will be no more,
    /// because the subscriber has cancelled the subscription.
    ///
    /// Only so many may wait for an answer, and then the subscriber cannot send any more.
    /// So a task should wait here while others write to the streams.
    pub async fn next_update(&mut self) -> Result<Option<IncomingRequest<RequestUpdate>>, Error> {
        next_update(&self.handle, self.request_id).await
    }

    /// Changes our own PUBLISH. For a SUBSCRIBE, only the subscriber can do that.
    ///
    /// The request goes out at once. If the future is dropped, only its answer is lost.
    pub async fn request_update(
        &mut self,
        params: RequestUpdateParameters,
    ) -> Result<RequestUpdateOk, Error> {
        request_update(&self.handle, self.request_id, params).await
    }

    /// Tells the subscriber what has changed without a request. It has no answer.
    pub fn publish_state_notify(&mut self, notify: PublishStateNotify) -> Result<(), Error> {
        let request_id = self.request_id;
        let message = ControlMessage::PublishStateNotify(notify);
        let command = Command::Control {
            request_id,
            message,
        };
        self.handle.with(|state| state.command(command))
    }

    /// Asks the subscriber to subscribe again, from somewhere else, and to end this. If
    /// `Goaway::timeout` is over before that, the subscription ends with GOING_AWAY.
    pub fn goaway(&mut self, goaway: Goaway) -> Result<(), Error> {
        let request_id = self.request_id;
        self.handle.with(|state| state.goaway(request_id, goaway))
    }

    /// The end. It goes out when all streams of the track have ended.
    pub fn publish_done(mut self, done: PublishDone) -> Result<(), Error> {
        let request_id = self.request_id;
        let item = TrackItem::PublishDone(done);
        self.handle.with(|state| state.publish(request_id, item))?;
        self.is_done = true;
        Ok(())
    }
}

/// `item`: what the stream begins with.
pub(super) async fn begin_stream(
    handle: &Handle,
    request_id: RequestId,
    item: impl Fn(DataStreamId) -> TrackItem,
) -> Result<ObjectWriter, Error> {
    let begin = poll_fn(|cx| handle.with(|state| state.poll_begin_stream(request_id, &item, cx)));
    let data_stream_id = begin.await?;
    Ok(ObjectWriter::new(
        handle.clone(),
        request_id,
        data_stream_id,
    ))
}

impl Drop for TrackPublisher {
    fn drop(&mut self) {
        let request_id = self.request_id;
        self.handle.with(|state| {
            if self.is_done {
                state.drop_track(request_id, None);
            } else if self.is_accepted {
                let code = PublishDoneStatusCode::INTERNAL_ERROR;
                let done = PublishDone::new(code, "the publisher has stopped");
                // An error: the subscriber was faster.
                let _ = state.publish(request_id, TrackItem::PublishDone(done));
                state.drop_track(request_id, None);
            } else {
                let code = Some(ResetStreamErrorCode::CANCELLED);
                state.drop_track(request_id, Some(Command::Cancel { request_id, code }));
            }
        });
    }
}
