//! A track that we receive.

use std::future::poll_fn;

use moqp::code::ResetStreamErrorCode;
use moqp::message::{ControlMessage, Goaway, RequestUpdate, RequestUpdateOk, SubscribeOk};
use moqp::object::{ObjectReceiver, ReceivedItem, TrackConsumer, TrackItem};
use moqp::parameter::RequestUpdateParameters;
use moqp::{Command, RequestId};

use super::state::Handle;
use super::{RequestNotices, RequestUpdates};
use crate::Error;

/// A track that we receive, from [`MoQTSession::subscribe`](super::MoQTSession::subscribe), or
/// because we have accepted a PUBLISH.
///
/// Dropping it cancels the subscription.
///
/// # Reading
///
/// [`next_object`](Self::next_object) returns whole objects, and [`next`](Self::next) returns them
/// in pieces as they arrive. Use only one of the two.
///
/// Objects of one stream come in order. Streams can come in any order, and mixed.
///
/// # Slow readers
///
/// Whoever does not read slows down the publisher of this track, and the other tracks go on. But
/// the streams that wait count for all tracks together, because the peer may open only so many. If
/// there are more than [`max_unread_streams`](moqp::settings::MoQSettings::max_unread_streams),
/// those that have waited longest are given up. Then groups are missing here, as if the publisher
/// had left them out.
///
/// # Examples
///
/// ```no_run
/// use moqt::proto::message::SubscribeRequest;
/// use moqt::proto::object::ReceivedItem;
/// use moqt::proto::track::{FullTrackName, TrackNamespace};
/// use moqt::{Error, MoQTSession};
///
/// async fn watch(session: &MoQTSession) -> Result<(), Error> {
///     let track = FullTrackName::new(TrackNamespace::new(["clock"]), "date");
///     let mut subscription = session.subscribe(SubscribeRequest::new(track)).await?;
///     while let Some(item) = subscription.next_object().await? {
///         if let ReceivedItem::Object(object) = item {
///             println!("group {}: {} bytes", object.header.group, object.payload.len());
///         }
///     }
///     Ok(())
/// }
/// ```
#[derive(Debug)]
#[must_use = "a subscription that is dropped is cancelled"]
pub struct SubscriptionHandle {
    handle: Handle,
    request_id: RequestId,
    subscribe_ok: Option<SubscribeOk>,
    receiver: ObjectReceiver,
}

impl SubscriptionHandle {
    pub(super) fn new(handle: Handle, request_id: RequestId) -> Self {
        Self {
            handle,
            request_id,
            subscribe_ok: None,
            receiver: ObjectReceiver::default(),
        }
    }

    pub(super) async fn wait_for_ok(&mut self) -> Result<(), Error> {
        if let ControlMessage::SubscribeOk(ok) = answer(&self.handle, self.request_id).await? {
            self.subscribe_ok = Some(ok);
        }
        Ok(())
    }

    /// Returns what the publisher has said about the track. `None` if the subscription has begun
    /// with a PUBLISH, which says it instead.
    pub fn subscribe_ok(&self) -> Option<&SubscribeOk> {
        self.subscribe_ok.as_ref()
    }

    /// Returns the ID that this request has in the events of
    /// [`MoQTSession::next_event`](super::MoQTSession::next_event).
    pub fn request_id(&self) -> RequestId {
        self.request_id
    }

    /// Waits for the next piece of the track. Returns `None` after the last one, which is
    /// [`TrackItem::PublishDone`].
    ///
    /// That one also comes if the subscription ends in another way, for example with the session.
    ///
    /// If a fill was asked for, it is one more stream, from [`TrackItem::BeginFill`] to
    /// [`TrackItem::EndOfFetch`] or [`TrackItem::Reset`]. It has what was published before the
    /// subscription, and does not come if nothing was. Together with the filter `NextObject`, each
    /// object comes exactly once.
    pub async fn next(&mut self) -> Result<Option<TrackItem>, Error> {
        let request_id = self.request_id;
        poll_fn(|cx| {
            self.handle
                .handles(|handles, core| handles.poll_item(core, request_id, cx))
        })
        .await
    }

    /// Waits for the next whole object, or for what else happens in the track. Returns `None` after
    /// the last item, which is [`ReceivedItem::Other`] with [`TrackItem::PublishDone`].
    ///
    /// An object above 64 MiB is left out, as [`ReceivedItem::TooLarge`] says. For another limit,
    /// use an [`ObjectReceiver`] with [`next`](Self::next).
    pub async fn next_object(&mut self) -> Result<Option<ReceivedItem>, Error> {
        loop {
            if let Some(item) = self.receiver.poll_read() {
                return Ok(Some(item));
            }
            let Some(item) = self.next().await? else {
                return Ok(None);
            };
            // An error: a piece of what `next` has begun.
            let _ = self.receiver.consume(self.request_id, item);
        }
    }

    /// Changes the subscription, and waits until the publisher has agreed. If it does not agree, it
    /// also ends the subscription.
    ///
    /// The request goes out at once. If the future is dropped, only the answer is lost.
    pub async fn request_update(
        &mut self,
        params: RequestUpdateParameters,
    ) -> Result<RequestUpdateOk, Error> {
        request_update(&self.handle, self.request_id, params).await
    }

    /// Returns what the publisher wants to change. Only one that has begun with a PUBLISH can want
    /// anything.
    ///
    /// Somebody has to read them: an update that waits can hold up everything else on this request.
    ///
    /// # Errors
    ///
    /// [`Error::Api`] if it was taken before.
    pub fn take_updates(&mut self) -> Result<RequestUpdates, Error> {
        RequestUpdates::take(&self.handle, self.request_id)
    }

    /// Returns where the peer says something about this request itself, for example that the publisher has changed it, or that
    /// it should be made again somewhere else.
    ///
    /// # Errors
    ///
    /// [`Error::Api`] if it was taken before.
    pub fn take_notices(&mut self) -> Result<RequestNotices, Error> {
        RequestNotices::take(&self.handle, self.request_id)
    }

    /// Asks the publisher to end this subscription, because we are going away.
    ///
    /// If [`Goaway::timeout`] passes before it does, the subscription ends with
    /// [`GOING_AWAY`](ResetStreamErrorCode::GOING_AWAY).
    pub fn goaway(&mut self, goaway: Goaway) -> Result<(), Error> {
        let request_id = self.request_id;
        self.handle
            .handles(|handles, core| handles.goaway(core, request_id, goaway))
    }

    /// Cancels the subscription with a code for the publisher. Dropping the handle does the same
    /// with [`CANCELLED`](ResetStreamErrorCode::CANCELLED).
    pub fn unsubscribe(self, code: ResetStreamErrorCode) {
        self.cancel(code);
    }

    fn cancel(&self, code: ResetStreamErrorCode) {
        let request_id = self.request_id;
        let command = Command::Cancel {
            request_id,
            code: Some(code),
        };
        self.handle
            .handles(|handles, core| handles.drop_track(core, request_id, Some(command)));
    }
}

impl Drop for SubscriptionHandle {
    fn drop(&mut self) {
        self.cancel(ResetStreamErrorCode::CANCELLED);
    }
}

pub(super) async fn answer(
    handle: &Handle,
    request_id: RequestId,
) -> Result<ControlMessage, Error> {
    poll_fn(|cx| handle.handles(|handles, core| handles.poll_answer(core, request_id, cx))).await
}

pub(super) async fn request_update(
    handle: &Handle,
    request_id: RequestId,
    params: RequestUpdateParameters,
) -> Result<RequestUpdateOk, Error> {
    struct Waiting<'a>(&'a Handle, RequestId);
    impl Drop for Waiting<'_> {
        fn drop(&mut self) {
            self.0
                .handles(|handles, core| handles.abandon_answer(core, self.1));
        }
    }
    let message = ControlMessage::RequestUpdate(RequestUpdate::new(request_id, params));
    let update_id = handle.handles(|handles, core| handles.request(core, message))?;
    let _waiting = Waiting(handle, update_id);
    match answer(handle, update_id).await? {
        ControlMessage::RequestUpdateOk(ok) => Ok(ok),
        _ => Ok(RequestUpdateOk::default()), // The core gives no other answer.
    }
}
