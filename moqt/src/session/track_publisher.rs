//! A track that we send.

use std::future::poll_fn;

use bytes::Bytes;
use moqp::code::{PublishDoneStatusCode, ResetStreamErrorCode};
use moqp::message::{
    ControlMessage, Goaway, PublishDone, PublishOk, PublishStateNotify, RequestUpdateOk,
};
use moqp::object::{BeginSubgroupOptions, DataStreamId, ObjectHeader, SubgroupIdFormat, TrackItem};
use moqp::parameter::RequestUpdateParameters;
use moqp::{Command, RequestId};

use super::state::Handle;
use super::stream_publisher::ObjectWriter;
use super::subscription_handle::{answer, request_update};
use super::{FetchStreamPublisher, RequestNotices, RequestUpdates, StreamPublisher};
use crate::Error;

/// A track that we send to one subscriber, from
/// [`MoQTSession::publish`](super::MoQTSession::publish), or because we have accepted a SUBSCRIBE.
///
/// End it with [`publish_done`](Self::publish_done): dropping it before that ends the subscription
/// with an error.
///
/// Objects go to streams, one for each subgroup, or into datagrams. Each stream can be in a task of
/// its own, so that an object that is important does not have to wait for others.
///
/// [`Error::DeliveryCancelled`] means that the subscriber has cancelled the subscription.
///
/// # Examples
///
/// ```no_run
/// use moqt::proto::code::PublishDoneStatusCode;
/// use moqt::proto::message::PublishDone;
/// use moqt::proto::object::{BeginSubgroupOptions, ObjectHeader, SubgroupIdFormat};
/// use moqt::{Error, TrackPublisher};
///
/// /// Ten groups with one object each.
/// async fn count(mut track: TrackPublisher) -> Result<(), Error> {
///     for group in 0..10 {
///         let (subgroup, options) = (SubgroupIdFormat::Zero, BeginSubgroupOptions::default());
///         let mut stream = track.begin_subgroup(group, subgroup, None, options).await?;
///         let header = ObjectHeader::new(group, 0).with_subgroup(0);
///         stream.object(header, format!("number {group}").into()).await?;
///         stream.end_of_subgroup()?;
///     }
///     track.publish_done(PublishDone::new(PublishDoneStatusCode::TRACK_ENDED, ""))
/// }
/// ```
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

    /// Returns how the subscriber wants the track that we have offered. `None` if it has begun with
    /// a SUBSCRIBE, which says it instead.
    ///
    /// At draft 22, this has no parameters. They come out of [`take_updates`](Self::take_updates).
    pub fn publish_ok(&self) -> Option<&PublishOk> {
        self.publish_ok.as_ref()
    }

    /// Returns the ID that this request has in the events of
    /// [`MoQTSession::next_event`](super::MoQTSession::next_event).
    pub fn request_id(&self) -> RequestId {
        self.request_id
    }

    /// Begins the stream of a subgroup.
    ///
    /// `priority` is that of the subgroup, or `None` for that of the track. Smaller numbers go
    /// first.
    ///
    /// This returns at once, unless too much of this track is waiting already. If the future is
    /// dropped, there is no stream.
    ///
    /// # Errors
    ///
    /// [`Error::Api`] if the subscriber has turned `forward` off.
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

    /// Begins a fill: a stream with what was published before the subscription, up to the Largest
    /// Object of our answer.
    ///
    /// The subscriber asks for it with `fill` in the parameters of its SUBSCRIBE or of an update.
    /// `update` is the `request_id` of that update, or `None` for the SUBSCRIBE. If we cannot do
    /// it, [`FetchStreamPublisher::reset`] says so.
    ///
    /// Only draft 22 has this. At draft 18, a subscriber asks with a FETCH of its own.
    ///
    /// # Errors
    ///
    /// [`Error::Api`] if nobody has asked for it, or if there is nothing to fill.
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

    /// Sends an object in a datagram.
    ///
    /// This does not wait. The object is thrown away if it is too large, or if the network is too
    /// slow.
    pub fn datagram(
        &mut self,
        header: ObjectHeader,
        payload: Bytes,
        last_in_group: bool,
    ) -> Result<(), Error> {
        self.handle.handles(|handles, core| {
            let at = core.now();
            let item = TrackItem::Datagram {
                header,
                payload,
                last_in_group,
                at,
            };
            handles.publish(core, self.request_id, item)
        })
    }

    /// Returns what the subscriber wants to change: `forward`, the priority, the filter.
    ///
    /// Any answer but `accept` ends the subscription. Only so many updates may wait for an answer,
    /// and then the subscriber cannot send any more.
    ///
    /// Somebody has to read them: an update that waits can hold up everything else on this request.
    ///
    /// # Errors
    ///
    /// [`Error::Api`] if it was taken before.
    pub fn take_updates(&mut self) -> Result<RequestUpdates, Error> {
        RequestUpdates::take(&self.handle, self.request_id)
    }

    /// Changes a PUBLISH of ours, and waits until the subscriber has agreed. If the subscription
    /// has begun with a SUBSCRIBE, only the subscriber can change it.
    ///
    /// The request goes out at once. If the future is dropped, only the answer is lost.
    pub async fn request_update(
        &mut self,
        params: RequestUpdateParameters,
    ) -> Result<RequestUpdateOk, Error> {
        request_update(&self.handle, self.request_id, params).await
    }

    /// Tells the subscriber that something has changed without a request. There is no answer to it.
    ///
    /// Only draft 22 has this.
    pub fn publish_state_notify(&mut self, notify: PublishStateNotify) -> Result<(), Error> {
        let request_id = self.request_id;
        let message = ControlMessage::PublishStateNotify(notify);
        let command = Command::Control {
            request_id,
            message,
        };
        self.handle
            .handles(|handles, core| handles.command(core, command))
    }

    /// Returns where the peer says something about this request itself, for example that it should
    /// be made again somewhere else.
    ///
    /// # Errors
    ///
    /// [`Error::Api`] if it was taken before.
    pub fn take_notices(&mut self) -> Result<RequestNotices, Error> {
        RequestNotices::take(&self.handle, self.request_id)
    }

    /// Asks the subscriber to subscribe again from somewhere else, and to end this subscription.
    ///
    /// If [`Goaway::timeout`] passes before it does, the subscription ends with
    /// [`GOING_AWAY`](ResetStreamErrorCode::GOING_AWAY).
    pub fn goaway(&mut self, goaway: Goaway) -> Result<(), Error> {
        let request_id = self.request_id;
        self.handle
            .handles(|handles, core| handles.goaway(core, request_id, goaway))
    }

    /// Ends the track. The subscriber learns of it when all streams of the track have ended.
    pub fn publish_done(mut self, done: PublishDone) -> Result<(), Error> {
        let request_id = self.request_id;
        let item = TrackItem::PublishDone(done);
        self.handle
            .handles(|handles, core| handles.publish(core, request_id, item))?;
        self.is_done = true;
        Ok(())
    }
}

/// Where a future waits for room to begin a stream. When it is dropped, the others move up.
struct Place<'a> {
    handle: &'a Handle,
    request_id: RequestId,
    is_waiting: bool,
}

impl Drop for Place<'_> {
    fn drop(&mut self) {
        if self.is_waiting {
            self.handle
                .handles(|handles, core| handles.drop_beginner(core, self.request_id));
        }
    }
}

/// `item`: what the stream begins with.
pub(super) async fn begin_stream(
    handle: &Handle,
    request_id: RequestId,
    item: impl Fn(DataStreamId) -> TrackItem,
) -> Result<ObjectWriter, Error> {
    let mut place = Place {
        handle,
        request_id,
        is_waiting: false,
    };
    let begin = poll_fn(|cx| {
        let begun =
            handle.handles(|handles, core| handles.poll_begin_stream(core, request_id, &item, cx));
        place.is_waiting = begun.is_pending();
        begun
    });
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
        self.handle.handles(|handles, core| {
            if self.is_done {
                handles.drop_track(core, request_id, None);
            } else if self.is_accepted {
                let code = PublishDoneStatusCode::INTERNAL_ERROR;
                let done = PublishDone::new(code, "the publisher has stopped");
                // An error: the subscriber was faster.
                let _ = handles.publish(core, request_id, TrackItem::PublishDone(done));
                handles.drop_track(core, request_id, None);
            } else {
                let code = Some(ResetStreamErrorCode::CANCELLED);
                handles.drop_track(core, request_id, Some(Command::Cancel { request_id, code }));
            }
        });
    }
}
