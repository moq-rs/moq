use std::future::poll_fn;
use std::task::{Context, Poll};

use moqp::{
    Command, ControlMessage, FetchOk, Goaway, ObjectReceiver, ReceivedItem, RequestId,
    RequestUpdateOk, RequestUpdateParameters, ResetStreamErrorCode, TrackConsumer, TrackItem,
};

use super::state::Handle;
use super::subscription_handle::request_update;
use crate::Error;

/// Objects that we fetch. If it is dropped, the FETCH is cancelled.
///
/// The publisher may answer before it sends the objects, or after that. So there are two things
/// to wait for, and `next` is enough if the answer is of no interest.
#[derive(Debug)]
#[must_use = "a FETCH that is dropped is cancelled"]
pub struct FetchHandle {
    handle: Handle,
    request_id: RequestId,
    /// Once it is there. An error: the publisher has refused, or nobody can answer any more.
    answer: Option<Result<FetchOk, Error>>,
    receiver: ObjectReceiver,
}

impl FetchHandle {
    pub(super) fn new(handle: Handle, request_id: RequestId) -> Self {
        Self {
            handle,
            request_id,
            answer: None,
            receiver: ObjectReceiver::default(),
        }
    }

    /// As in the events of `MoQSession::next_event`.
    pub fn request_id(&self) -> RequestId {
        self.request_id
    }

    fn poll_answer(&mut self, cx: &mut Context<'_>) -> Poll<&Result<FetchOk, Error>> {
        if self.answer.is_none() {
            let request_id = self.request_id;
            let answer = self.handle.with(|state| state.poll_answer(request_id, cx));
            self.answer = match answer {
                Poll::Ready(Ok(ControlMessage::FetchOk(ok))) => Some(Ok(ok)),
                Poll::Ready(Err(error)) => Some(Err(error)),
                // The core gives no other answer.
                Poll::Ready(Ok(_)) | Poll::Pending => None,
            };
        }
        self.answer.as_ref().map_or(Poll::Pending, Poll::Ready)
    }

    /// Waits until the publisher has accepted.
    ///
    /// It may send the objects first. If they are too many for `Config::subscription_receive`,
    /// it cannot go on before `next` has taken some. So either wait for this after the last
    /// object, or know that the publisher answers first.
    pub async fn fetch_ok(&mut self) -> Result<FetchOk, Error> {
        poll_fn(|cx| self.poll_answer(cx).map(Clone::clone)).await
    }

    /// The next piece. `BeginFetch` is the first one. `EndOfFetch` is the last one, or `Reset`
    /// if the publisher could not send everything. Then comes `None`.
    ///
    /// Objects that are missing between two others do not exist, unless an `EndOfUnknownRange`
    /// or an `EndOfTimedOutRange` comes in their place.
    pub async fn next(&mut self) -> Result<Option<TrackItem>, Error> {
        poll_fn(|cx| self.poll_next(cx)).await
    }

    /// The next whole object, or what else comes: see `SubscriptionHandle::next_object`. The last
    /// item is `Other`, with `EndOfFetch` or `Reset`.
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

    fn poll_next(&mut self, cx: &mut Context<'_>) -> Poll<Result<Option<TrackItem>, Error>> {
        let request_id = self.request_id;
        // What has come before a refusal is still good.
        let item = self.handle.with(|state| state.poll_item(request_id, cx));
        match (item, self.poll_answer(cx)) {
            (Poll::Pending, Poll::Ready(Err(error))) => Poll::Ready(Err(error.clone())),
            (item, _) => item,
        }
    }

    /// Changes the priority. Returns when the publisher has agreed. If it does not, it also ends
    /// the FETCH.
    ///
    /// The request goes out at once. If the future is dropped, only its answer is lost.
    pub async fn request_update(
        &mut self,
        params: RequestUpdateParameters,
    ) -> Result<RequestUpdateOk, Error> {
        request_update(&self.handle, self.request_id, params).await
    }

    /// Asks the publisher to end this. See `SubscriptionHandle::goaway`.
    pub fn goaway(&mut self, goaway: Goaway) -> Result<(), Error> {
        let request_id = self.request_id;
        self.handle.with(|state| state.goaway(request_id, goaway))
    }

    /// The same as dropping it, with a code for the publisher.
    pub fn fetch_cancel(self, code: ResetStreamErrorCode) {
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

impl Drop for FetchHandle {
    fn drop(&mut self) {
        self.cancel(ResetStreamErrorCode::CANCELLED);
    }
}
