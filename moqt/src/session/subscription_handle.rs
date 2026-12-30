use std::future::poll_fn;

use moqp::{
    Command, ControlMessage, Goaway, ObjectReceiver, ReceivedItem, RequestId, RequestUpdate,
    RequestUpdateOk, RequestUpdateParameters, ResetStreamErrorCode, SubscribeOk, TrackConsumer,
    TrackItem,
};

use super::IncomingRequest;
use super::state::Handle;
use crate::Error;

/// A track that we receive. If it is dropped, the subscription is cancelled.
///
/// Who does not read slows down the publisher of this track, and the others go on. But the
/// streams that wait count for all tracks, because the peer may only open so many. If there are
/// more than `MoQSettings::max_unread_streams`, those that have waited for longer than
/// `MoQSettings::unread_stream_timeout` are given up, the oldest one first. Then groups are
/// missing here, as if the publisher had left them out.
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

    /// What the publisher has said about the track. `None`: it has begun with a PUBLISH,
    /// which says it.
    pub fn subscribe_ok(&self) -> Option<&SubscribeOk> {
        self.subscribe_ok.as_ref()
    }

    /// As in the events of `MoQSession::next_event`.
    pub fn request_id(&self) -> RequestId {
        self.request_id
    }

    /// The next piece of the track. `PublishDone` is the last one, and then comes
    /// `None`. There is a `PublishDone` also if the subscription ends in another way, for
    /// example with the session.
    ///
    /// The items of one stream are in order. Streams can come in any order, and mixed.
    ///
    /// If a fill was asked for, it is one more stream, from `BeginFill` to `EndOfFetch` or
    /// `Reset`. It has what was published before the subscription. There is none if nothing
    /// was. Together with the filter `NextObject`, each object comes once.
    pub async fn next(&mut self) -> Result<Option<TrackItem>, Error> {
        let request_id = self.request_id;
        poll_fn(|cx| self.handle.with(|state| state.poll_item(request_id, cx))).await
    }

    /// The next whole object, or what else happens in the track. It puts together what `next`
    /// gives in pieces, so use either this or `next`.
    ///
    /// The last item is `Other` with `PublishDone`, and then comes `None`. An object above 64 MiB is
    /// left out, as `TooLarge` says. For another limit, use an `ObjectReceiver` with `next`.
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

    /// Changes the subscription. Returns when the publisher has agreed. If it does not,
    /// it also ends the subscription.
    ///
    /// The request goes out at once. If the future is dropped, only its answer is lost.
    pub async fn request_update(
        &mut self,
        params: RequestUpdateParameters,
    ) -> Result<RequestUpdateOk, Error> {
        request_update(&self.handle, self.request_id, params).await
    }

    /// The next REQUEST_UPDATE of the publisher. Only one that has made a PUBLISH can
    /// send any. `None`: there will be no more.
    pub async fn next_update(&mut self) -> Result<Option<IncomingRequest<RequestUpdate>>, Error> {
        next_update(&self.handle, self.request_id).await
    }

    /// Asks the publisher to end this, as we go away. If `Goaway::timeout` is over before that,
    /// the subscription ends with GOING_AWAY.
    pub fn goaway(&mut self, goaway: Goaway) -> Result<(), Error> {
        let request_id = self.request_id;
        self.handle.with(|state| state.goaway(request_id, goaway))
    }

    /// The same as dropping it, with a code for the publisher.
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
            .with(|state| state.drop_track(request_id, Some(command)));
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
    poll_fn(|cx| handle.with(|state| state.poll_answer(request_id, cx))).await
}

pub(super) async fn next_update(
    handle: &Handle,
    request_id: RequestId,
) -> Result<Option<IncomingRequest<RequestUpdate>>, Error> {
    let next = poll_fn(|cx| handle.with(|state| state.poll_update(request_id, cx))).await?;
    Ok(next.map(|(update_id, update)| IncomingRequest::update(handle, update_id, update)))
}

pub(super) async fn request_update(
    handle: &Handle,
    request_id: RequestId,
    params: RequestUpdateParameters,
) -> Result<RequestUpdateOk, Error> {
    struct Waiting<'a>(&'a Handle, RequestId);
    impl Drop for Waiting<'_> {
        fn drop(&mut self) {
            self.0.with(|state| state.abandon_answer(self.1));
        }
    }
    let message = ControlMessage::RequestUpdate(RequestUpdate::new(request_id, params));
    let update_id = handle.with(|state| state.request(message))?;
    let _waiting = Waiting(handle, update_id);
    match answer(handle, update_id).await? {
        ControlMessage::RequestUpdateOk(ok) => Ok(ok),
        _ => Ok(RequestUpdateOk::default()), // The core gives no other answer.
    }
}
