//! Objects of the past that we receive.

use std::future::poll_fn;
use std::task::{Context, Poll};

use moqp::code::ResetStreamErrorCode;
use moqp::message::{ControlMessage, FetchOk, Goaway, RequestUpdateOk};
use moqp::object::{ObjectReceiver, ReceivedItem, TrackConsumer, TrackItem};
use moqp::parameter::RequestUpdateParameters;
use moqp::{Command, RequestId};

use super::RequestNotices;
use super::state::Handle;
use super::subscription_handle::request_update;
use crate::Error;

/// Objects that we fetch, from [`MoQTSession::fetch`](super::MoQTSession::fetch).
///
/// Dropping it cancels the FETCH.
///
/// The publisher may answer before it sends the objects, or after that. So there are two things to
/// wait for: [`fetch_ok`](Self::fetch_ok) and the objects. [`next`](Self::next) or
/// [`next_object`](Self::next_object) is enough if the answer is of no interest: they also report a
/// refusal.
///
/// # Examples
///
/// ```no_run
/// use moqt::proto::filter::LocationFilter;
/// use moqt::proto::message::Fetch;
/// use moqt::proto::object::ReceivedItem;
/// use moqt::proto::track::FullTrackName;
/// use moqt::{Error, MoQTSession};
///
/// /// The last three groups that are published.
/// async fn catch_up(session: &MoQTSession, track: FullTrackName) -> Result<(), Error> {
///     let mut request = Fetch::new(track);
///     request.params.filter = Some(LocationFilter::RelativeStart(3));
///     let mut fetch = session.fetch(request)?;
///     while let Some(item) = fetch.next_object().await? {
///         if let ReceivedItem::Object(object) = item {
///             println!("group {}, object {}", object.header.group, object.header.id);
///         }
///     }
///     Ok(())
/// }
/// ```
///
/// If the answer matters, read the objects first. Whoever waits for the answer does not read, and a
/// publisher that sends the objects first would wait for the reader:
///
/// ```no_run
/// # use moqt::proto::message::Fetch;
/// # use moqt::proto::object::{ReceivedItem, ReceivedObject};
/// # use moqt::{Error, MoQTSession};
/// /// The objects, and whether the track has ended with them.
/// async fn rest(session: &MoQTSession, request: Fetch) -> Result<(Vec<ReceivedObject>, bool), Error> {
///     let mut fetch = session.fetch(request)?;
///     let mut objects = Vec::new();
///     while let Some(item) = fetch.next_object().await? {
///         if let ReceivedItem::Object(object) = item {
///             objects.push(object);
///         }
///     }
///     // It is here by now, or nothing holds it up any more.
///     let ok = fetch.fetch_ok().await?;
///     Ok((objects, ok.end_of_track))
/// }
/// ```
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

    /// Returns the ID that this request has in the events of
    /// [`MoQTSession::next_event`](super::MoQTSession::next_event).
    pub fn request_id(&self) -> RequestId {
        self.request_id
    }

    fn poll_answer(&mut self, cx: &mut Context<'_>) -> Poll<&Result<FetchOk, Error>> {
        if self.answer.is_none() {
            let request_id = self.request_id;
            let answer = self
                .handle
                .handles(|handles, core| handles.poll_answer(core, request_id, cx));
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
    /// The publisher may send the objects first. If they are too many for
    /// [`per_request_receive`](moqp::settings::BufferingThresholds::per_request_receive), it cannot
    /// go on before [`next`](Self::next) has taken some, and both sides wait for ever. So call this
    /// after the last object, as in the [example](Self#examples), or if it is known that the
    /// publisher answers first.
    ///
    /// # Errors
    ///
    /// [`Error::Request`] if the publisher refuses.
    pub async fn fetch_ok(&mut self) -> Result<FetchOk, Error> {
        poll_fn(|cx| self.poll_answer(cx).map(Clone::clone)).await
    }

    /// Waits for the next piece. Returns `None` after the last one.
    ///
    /// The first one is [`TrackItem::BeginFetch`]. The last one is [`TrackItem::EndOfFetch`], or
    /// [`TrackItem::Reset`] if the publisher could not send everything.
    ///
    /// Objects that are missing between two others do not exist, unless a
    /// [`TrackItem::EndOfUnknownRange`] or a [`TrackItem::EndOfTimedOutRange`] comes in their
    /// place.
    pub async fn next(&mut self) -> Result<Option<TrackItem>, Error> {
        poll_fn(|cx| self.poll_next(cx)).await
    }

    /// Waits for the next whole object, or for what else comes. Returns `None` after the last item.
    ///
    /// It puts together what [`next`](Self::next) returns in pieces, so use only one of the two.
    /// The last item is [`ReceivedItem::Other`] with [`TrackItem::EndOfFetch`] or
    /// [`TrackItem::Reset`]. An object above 64 MiB is left out, as [`ReceivedItem::TooLarge`]
    /// says.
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
        let item = self
            .handle
            .handles(|handles, core| handles.poll_item(core, request_id, cx));
        match (item, self.poll_answer(cx)) {
            (Poll::Pending, Poll::Ready(Err(error))) => Poll::Ready(Err(error.clone())),
            (item, _) => item,
        }
    }

    /// Changes the priority, and waits until the publisher has agreed. If it does not agree, it
    /// also ends the FETCH.
    ///
    /// The request goes out at once. If the future is dropped, only the answer is lost.
    pub async fn request_update(
        &mut self,
        params: RequestUpdateParameters,
    ) -> Result<RequestUpdateOk, Error> {
        request_update(&self.handle, self.request_id, params).await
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

    /// Asks the publisher to end this FETCH, as
    /// [`SubscriptionHandle::goaway`](super::SubscriptionHandle::goaway) does for a subscription.
    pub fn goaway(&mut self, goaway: Goaway) -> Result<(), Error> {
        let request_id = self.request_id;
        self.handle
            .handles(|handles, core| handles.goaway(core, request_id, goaway))
    }

    /// Cancels the FETCH with a code for the publisher. Dropping the handle does the same with
    /// [`CANCELLED`](ResetStreamErrorCode::CANCELLED).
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
            .handles(|handles, core| handles.drop_track(core, request_id, Some(command)));
    }
}

impl Drop for FetchHandle {
    fn drop(&mut self) {
        self.cancel(ResetStreamErrorCode::CANCELLED);
    }
}
