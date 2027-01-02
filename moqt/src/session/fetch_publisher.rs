//! The answer to a FETCH, and streams with objects of the past.

use std::time::Instant;

use bytes::Bytes;
use moqp::code::{RequestErrorCode, ResetStreamErrorCode};
use moqp::message::{ControlMessage, FetchOk, Goaway, RequestError};
use moqp::object::{DataStreamId, ObjectHeader, TrackItem};
use moqp::track::AbsoluteLocation;
use moqp::{Command, RequestId};

use super::state::Handle;
use super::stream_publisher::{ObjectWriter, PayloadPermit};
use super::track_publisher::begin_stream;
use super::{RequestNotices, RequestUpdates};
use crate::Error;

/// A FETCH that we answer, from `accept` or [`accept_later`](super::IncomingRequest::accept_later)
/// of its request.
///
/// The objects go to the stream of [`begin_fetch`](Self::begin_fetch), which can be in a task of
/// its own.
///
/// Keep this until the answer was given and the stream has begun. If it is dropped before, the
/// FETCH ends with an error. After that, the stream goes on without it.
///
/// [`Error::DeliveryCancelled`] means that the subscriber has cancelled the FETCH.
///
/// # Examples
///
/// ```no_run
/// use moqt::proto::message::{Fetch, FetchOk};
/// use moqt::proto::object::ObjectHeader;
/// use moqt::proto::track::AbsoluteLocation;
/// use moqt::{Error, IncomingRequest};
///
/// /// Answers with a single object.
/// async fn serve(request: IncomingRequest<Fetch>) -> Result<(), Error> {
///     let end = AbsoluteLocation::new(0, 0);
///     let mut fetch = request.accept(FetchOk::new(end, false))?;
///     let mut stream = fetch.begin_fetch().await?;
///     let header = ObjectHeader::new(end.group, end.object).with_subgroup(0);
///     stream.object(header, "the first one".into()).await?;
///     stream.end_of_fetch()
/// }
/// ```
#[derive(Debug)]
#[must_use = "a FETCH that is dropped ends"]
pub struct FetchPublisher {
    handle: Handle,
    request_id: RequestId,
    is_answered: bool,
    has_begun: bool,
}

impl FetchPublisher {
    pub(super) fn new(handle: Handle, request_id: RequestId, is_answered: bool) -> Self {
        Self {
            handle,
            request_id,
            is_answered,
            has_begun: false,
        }
    }

    /// Returns the ID that this request has in the events of
    /// [`MoQTSession::next_event`](super::MoQTSession::next_event).
    pub fn request_id(&self) -> RequestId {
        self.request_id
    }

    /// Gives the answer, after [`accept_later`](super::IncomingRequest::accept_later).
    ///
    /// It may come at any time: before the objects, between them, or when all of them have gone.
    pub fn fetch_ok(&mut self, ok: FetchOk) -> Result<(), Error> {
        let request_id = self.request_id;
        let message = ControlMessage::FetchOk(ok);
        let command = Command::Control {
            request_id,
            message,
        };
        self.handle
            .handles(|handles, core| handles.answer(core, request_id, command))?;
        self.is_answered = true;
        Ok(())
    }

    /// Begins the only stream of a FETCH. It is needed even if there is no object.
    ///
    /// This returns at once, unless too much is waiting already. If the future is dropped, there is
    /// no stream yet.
    pub async fn begin_fetch(&mut self) -> Result<FetchStreamPublisher, Error> {
        let item = |data_stream_id| TrackItem::BeginFetch { data_stream_id };
        let writer = begin_stream(&self.handle, self.request_id, item).await?;
        self.has_begun = true;
        Ok(FetchStreamPublisher { writer })
    }

    /// Returns what the subscriber wants to change, which can only be the priority.
    ///
    /// Any answer but `accept` ends the FETCH.
    ///
    /// Somebody has to read them: an update that waits can hold up everything else on this request.
    ///
    /// # Errors
    ///
    /// [`Error::Api`] if it was taken before.
    pub fn take_updates(&mut self) -> Result<RequestUpdates, Error> {
        RequestUpdates::take(&self.handle, self.request_id)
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

    /// Asks the subscriber to fetch again from somewhere else, as
    /// [`TrackPublisher::goaway`](super::TrackPublisher::goaway) does for a track.
    pub fn goaway(&mut self, goaway: Goaway) -> Result<(), Error> {
        let request_id = self.request_id;
        self.handle
            .handles(|handles, core| handles.goaway(core, request_id, goaway))
    }
}

impl Drop for FetchPublisher {
    fn drop(&mut self) {
        let request_id = self.request_id;
        let command = if !self.is_answered {
            let code = RequestErrorCode::INTERNAL_ERROR;
            let error = RequestError::new(code, "the publisher has stopped");
            Some(Command::Control {
                request_id,
                message: ControlMessage::RequestError(error),
            })
        } else if !self.has_begun {
            let code = Some(ResetStreamErrorCode::INTERNAL_ERROR);
            Some(Command::Cancel { request_id, code })
        } else {
            None
        };
        self.handle
            .handles(|handles, core| handles.drop_track(core, request_id, command));
    }
}

/// The stream of a FETCH or of a fill, with objects in the order that was asked for.
///
/// End it with [`end_of_fetch`](Self::end_of_fetch): dropping it before that resets the stream.
///
/// Objects that are left out do not exist, as far as the subscriber can tell. If that is not so,
/// one of the methods `end_of_…_range` has to say it. If the future of one is dropped before it is
/// ready, it has said nothing.
///
/// [`Error::DeliveryCancelled`] means that this stream has ended early.
#[derive(Debug)]
#[must_use = "a stream that is dropped is reset"]
pub struct FetchStreamPublisher {
    writer: ObjectWriter,
}

impl FetchStreamPublisher {
    pub(super) fn new(writer: ObjectWriter) -> Self {
        Self { writer }
    }

    /// Returns the ID that this stream has in the events of
    /// [`MoQTSession::next_event`](super::MoQTSession::next_event).
    pub fn data_stream_id(&self) -> DataStreamId {
        self.writer.data_stream_id
    }

    /// Sends a whole object. Waits until there is room for it.
    ///
    /// `header.subgroup` is the subgroup that the object belongs to, or `None` if it was sent as a
    /// datagram originally.
    ///
    /// # Cancel safety
    ///
    /// If the future is dropped before it is ready, nothing of the object was written. Once this
    /// has returned `Ok`, the object goes out whole, unless the stream is reset or ends early.
    pub async fn object(&mut self, header: ObjectHeader, payload: Bytes) -> Result<(), Error> {
        self.writer.object(header, payload).await
    }

    /// Begins an object with a payload of `length` bytes, which
    /// [`object_payload`](Self::object_payload) sends. Waits until there is room for it.
    ///
    /// `at` is as in [`StreamPublisher::begin_object`](super::StreamPublisher::begin_object), but
    /// no delivery timeout counts from there.
    ///
    /// # Cancel safety
    ///
    /// If the future is dropped before it is ready, the object has not begun.
    pub async fn begin_object(
        &mut self,
        header: ObjectHeader,
        length: u64,
        at: Instant,
    ) -> Result<(), Error> {
        self.writer.begin_object(header, length, at).await
    }

    /// Sends a piece of the object that was begun. Waits until there is room for it.
    ///
    /// # Cancel safety
    ///
    /// If the future is dropped before it is ready, nothing of this piece was written. It is lost
    /// with the future, so use [`await_ready_to_consume`](Self::await_ready_to_consume) if the
    /// future may be dropped, for example in a `select!`. Or keep a clone, and send the same piece
    /// again, or [`reset`](Self::reset) the stream: an object that is not complete cannot be followed
    /// by another one.
    ///
    /// Once this has returned `Ok`, do not send the piece again. It goes out in its place, unless
    /// the stream is reset or ends early.
    pub async fn object_payload(&mut self, payload: Bytes) -> Result<(), Error> {
        self.writer.object_payload(payload).await
    }

    /// Waits until the next piece of an object can be sent, and returns a permit for it. Until then,
    /// the piece stays with the caller, as with
    /// [`StreamPublisher::await_ready_to_consume`](super::StreamPublisher::await_ready_to_consume),
    /// which has an example.
    ///
    /// # Cancel safety
    ///
    /// If the future is dropped, nothing has changed. The same is true of a permit that is not used.
    pub async fn await_ready_to_consume(&mut self) -> Result<PayloadPermit<'_>, Error> {
        self.writer.await_ready_to_consume().await
    }

    /// Says that up to `end`, inclusive, there is no object besides those that were sent.
    pub async fn end_of_non_existent_range(&mut self, end: AbsoluteLocation) -> Result<(), Error> {
        let data_stream_id = self.data_stream_id();
        let item = TrackItem::EndOfNonExistentRange {
            data_stream_id,
            end,
        };
        self.writer.write(item, Bytes::new()).await
    }

    /// Says that up to `end`, inclusive, there may be objects that we do not know.
    pub async fn end_of_unknown_range(&mut self, end: AbsoluteLocation) -> Result<(), Error> {
        let data_stream_id = self.data_stream_id();
        let item = TrackItem::EndOfUnknownRange {
            data_stream_id,
            end,
        };
        self.writer.write(item, Bytes::new()).await
    }

    /// Says that up to `end`, inclusive, objects may be missing because we have waited for them too
    /// long.
    ///
    /// Only draft 22 has this. At draft 18, use
    /// [`end_of_unknown_range`](Self::end_of_unknown_range).
    pub async fn end_of_timed_out_range(&mut self, end: AbsoluteLocation) -> Result<(), Error> {
        let data_stream_id = self.data_stream_id();
        let item = TrackItem::EndOfTimedOutRange {
            data_stream_id,
            end,
        };
        self.writer.write(item, Bytes::new()).await
    }

    /// Ends the stream in good order. This does not wait: what was written goes out first.
    ///
    /// # Errors
    ///
    /// [`Error::Api`] if the last object is not complete. Then the stream is reset.
    pub fn end_of_fetch(self) -> Result<(), Error> {
        self.writer.end()
    }

    /// Ends the stream at once. What has not arrived yet is lost.
    pub fn reset(self, code: ResetStreamErrorCode) -> Result<(), Error> {
        self.writer.reset(code)
    }
}
