use std::future::poll_fn;

use bytes::Bytes;
use moqp::{
    BeginSubgroupOptions, Command, ControlMessage, ObjectHeader, PublishDone,
    PublishDoneStatusCode, PublishOk, RequestId, RequestUpdate, RequestUpdateOk,
    RequestUpdateParameters, ResetStreamErrorCode, SubgroupIdFormat, TrackItem,
};

use super::state::Handle;
use super::subscription_handle::{answer, next_update, request_update};
use super::{IncomingRequest, StreamPublisher};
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
        let request_id = self.request_id;
        let item = |data_stream_id| TrackItem::BeginSubgroup {
            data_stream_id,
            group,
            subgroup,
            priority,
            options,
        };
        let begin = poll_fn(|cx| {
            self.handle
                .with(|state| state.poll_begin_stream(request_id, item, cx))
        });
        let data_stream_id = begin.await?;
        let handle = self.handle.clone();
        Ok(StreamPublisher::new(handle, request_id, data_stream_id))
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

    /// The end. It goes out when all streams of the track have ended.
    pub fn publish_done(mut self, done: PublishDone) -> Result<(), Error> {
        let request_id = self.request_id;
        let item = TrackItem::PublishDone(done);
        self.handle.with(|state| state.publish(request_id, item))?;
        self.is_done = true;
        Ok(())
    }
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
