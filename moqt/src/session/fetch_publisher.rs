use std::time::Instant;

use bytes::Bytes;
use moqp::{
    AbsoluteLocation, Command, ControlMessage, DataStreamId, FetchOk, Goaway, ObjectHeader,
    RequestError, RequestErrorCode, RequestId, RequestUpdate, ResetStreamErrorCode, TrackItem,
};

use super::IncomingRequest;
use super::state::Handle;
use super::stream_publisher::ObjectWriter;
use super::subscription_handle::next_update;
use super::track_publisher::begin_stream;
use crate::Error;

/// A FETCH that we answer. The objects go to the stream of `begin_fetch`, which can be in a
/// task of its own.
///
/// It has to stay until `begin_fetch` and `fetch_ok` were called. If it is dropped before, the
/// FETCH ends with INTERNAL_ERROR. After that, the stream goes on without it.
///
/// If the subscriber has cancelled the FETCH, `Error::DeliveryCancelled` says so.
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

    /// As in the events of `MoQSession::next_event`.
    pub fn request_id(&self) -> RequestId {
        self.request_id
    }

    /// The answer, after `IncomingRequest::accept_later`. It may come at any time: before the
    /// objects, between them, or when all of them have gone.
    pub fn fetch_ok(&mut self, ok: FetchOk) -> Result<(), Error> {
        let request_id = self.request_id;
        let message = ControlMessage::FetchOk(ok);
        let command = Command::Control {
            request_id,
            message,
        };
        self.handle
            .with(|state| state.answer(request_id, command))?;
        self.is_answered = true;
        Ok(())
    }

    /// Begins the only stream of a FETCH. It is needed also if there is no object. This returns
    /// at once, unless too much waits already.
    ///
    /// If the future is dropped, there is no stream yet.
    pub async fn begin_fetch(&mut self) -> Result<FetchStreamPublisher, Error> {
        let item = |data_stream_id| TrackItem::BeginFetch { data_stream_id };
        let writer = begin_stream(&self.handle, self.request_id, item).await?;
        self.has_begun = true;
        Ok(FetchStreamPublisher { writer })
    }

    /// The subscriber wants another priority. An answer that is no `accept` ends the FETCH.
    /// `None`: there will be no more, because the FETCH has ended.
    pub async fn next_update(&mut self) -> Result<Option<IncomingRequest<RequestUpdate>>, Error> {
        next_update(&self.handle, self.request_id).await
    }

    /// Asks the subscriber to fetch again, from somewhere else. See `TrackPublisher::goaway`.
    pub fn goaway(&mut self, goaway: Goaway) -> Result<(), Error> {
        let request_id = self.request_id;
        self.handle.with(|state| state.goaway(request_id, goaway))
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
            .with(|state| state.drop_track(request_id, command));
    }
}

/// The objects of a FETCH or of a fill, in the order that was asked for. If it is dropped before
/// its end, the stream is reset.
///
/// Objects that are left out do not exist, as far as the subscriber can tell. If that is not
/// so, an `end_of_...` says it.
///
/// `Error::DeliveryCancelled` means that this stream has ended early.
#[derive(Debug)]
#[must_use = "a stream that is dropped is reset"]
pub struct FetchStreamPublisher {
    writer: ObjectWriter,
}

impl FetchStreamPublisher {
    pub(super) fn new(writer: ObjectWriter) -> Self {
        Self { writer }
    }

    /// As in the events of `MoQSession::next_event`.
    pub fn data_stream_id(&self) -> DataStreamId {
        self.writer.data_stream_id
    }

    /// Sends a whole object. Waits until there is room for it. `header.subgroup`: `None` if it
    /// was sent as a datagram.
    ///
    /// If the future is dropped, the object goes out whole, or not at all.
    pub async fn object(&mut self, header: ObjectHeader, payload: Bytes) -> Result<(), Error> {
        self.writer.object(header, payload).await
    }

    /// As `StreamPublisher::begin_object`. Here, no delivery timeout counts from `at`.
    pub async fn begin_object(
        &mut self,
        header: ObjectHeader,
        length: u64,
        at: Instant,
    ) -> Result<(), Error> {
        self.writer.begin_object(header, length, at).await
    }

    /// A piece of the object that was begun. Waits until there is room for it.
    ///
    /// If the future is dropped, the payload goes out nevertheless.
    pub async fn object_payload(&mut self, payload: Bytes) -> Result<(), Error> {
        self.writer.object_payload(payload).await
    }

    /// Up to `end`, and with it, there is no object besides those that were sent.
    pub async fn end_of_non_existent_range(&mut self, end: AbsoluteLocation) -> Result<(), Error> {
        let data_stream_id = self.data_stream_id();
        let item = TrackItem::EndOfNonExistentRange {
            data_stream_id,
            end,
        };
        self.writer.write(item, Bytes::new()).await
    }

    /// Up to `end`, and with it, there may be objects that we do not know.
    pub async fn end_of_unknown_range(&mut self, end: AbsoluteLocation) -> Result<(), Error> {
        let data_stream_id = self.data_stream_id();
        let item = TrackItem::EndOfUnknownRange {
            data_stream_id,
            end,
        };
        self.writer.write(item, Bytes::new()).await
    }

    /// The same, because we have waited for them too long. Only at draft 22: at draft 18, use
    /// `end_of_unknown_range`.
    pub async fn end_of_timed_out_range(&mut self, end: AbsoluteLocation) -> Result<(), Error> {
        let data_stream_id = self.data_stream_id();
        let item = TrackItem::EndOfTimedOutRange {
            data_stream_id,
            end,
        };
        self.writer.write(item, Bytes::new()).await
    }

    /// The end of the stream. It does not wait: what was written goes out first.
    pub fn end_of_fetch(self) -> Result<(), Error> {
        self.writer.end()
    }

    /// Ends the stream at once. What has not arrived yet is lost.
    pub fn reset(self, code: ResetStreamErrorCode) -> Result<(), Error> {
        self.writer.reset(code)
    }
}
