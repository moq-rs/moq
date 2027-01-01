//! The streams of a track that we send.

use std::future::poll_fn;
use std::time::Instant;

use bytes::Bytes;
use moqp::{DataStreamId, ObjectHeader, RequestId, ResetStreamErrorCode, TrackItem};

use super::state::Handle;
use crate::Error;

/// A stream with objects, of any kind. If it is dropped before its end, it is reset.
#[derive(Debug)]
pub(super) struct ObjectWriter {
    handle: Handle,
    request_id: RequestId,
    pub(super) data_stream_id: DataStreamId,
    has_ended: bool,
}

impl ObjectWriter {
    pub(super) fn new(handle: Handle, request_id: RequestId, data_stream_id: DataStreamId) -> Self {
        Self {
            handle,
            request_id,
            data_stream_id,
            has_ended: false,
        }
    }

    fn key(&self) -> (RequestId, DataStreamId) {
        (self.request_id, self.data_stream_id)
    }

    pub(super) async fn object(
        &mut self,
        header: ObjectHeader,
        payload: Bytes,
    ) -> Result<(), Error> {
        let at = self.handle.with(|state| state.now());
        self.write_object(header, payload.len() as u64, at, payload)
            .await
    }

    pub(super) async fn begin_object(
        &mut self,
        header: ObjectHeader,
        length: u64,
        at: Instant,
    ) -> Result<(), Error> {
        self.write_object(header, length, at, Bytes::new()).await
    }

    async fn write_object(
        &mut self,
        header: ObjectHeader,
        length: u64,
        at: Instant,
        payload: Bytes,
    ) -> Result<(), Error> {
        let item = TrackItem::BeginObject {
            data_stream_id: self.data_stream_id,
            header,
            length,
            at,
        };
        self.write(item, payload).await
    }

    /// `item` and the payload that belongs to it, together or not at all. Like
    /// [`object_payload`](Self::object_payload), this is ready in the poll that accepts them, so
    /// a future that is dropped has written nothing.
    pub(super) async fn write(&mut self, item: TrackItem, payload: Bytes) -> Result<(), Error> {
        let key = self.key();
        poll_fn(|cx| {
            self.handle
                .handles(|handles, core| handles.poll_write(core, key, &item, &payload, cx))
        })
        .await
    }

    pub(super) async fn object_payload(&mut self, payload: Bytes) -> Result<(), Error> {
        let key = self.key();
        poll_fn(|cx| {
            self.handle
                .handles(|handles, core| handles.poll_payload(core, key, &payload, cx))
        })
        .await
    }

    /// If this is an error, the stream is reset.
    pub(super) fn end(mut self) -> Result<(), Error> {
        let key = self.key();
        self.handle
            .handles(|handles, core| handles.end_stream(core, key))?;
        self.has_ended = true;
        Ok(())
    }

    pub(super) fn reset(mut self, code: ResetStreamErrorCode) -> Result<(), Error> {
        self.reset_with(code)
    }

    fn reset_with(&mut self, code: ResetStreamErrorCode) -> Result<(), Error> {
        self.has_ended = true;
        let key = self.key();
        self.handle
            .handles(|handles, core| handles.reset_stream(core, key, code))
    }
}

impl Drop for ObjectWriter {
    fn drop(&mut self) {
        if !self.has_ended {
            // An error: it was cancelled before.
            let _ = self.reset_with(ResetStreamErrorCode::CANCELLED);
        }
    }
}

/// The stream of one subgroup, from
/// [`TrackPublisher::begin_subgroup`](super::TrackPublisher::begin_subgroup).
///
/// Several of them can be open at the same time, each in a task of its own. End it with
/// [`end_of_subgroup`](Self::end_of_subgroup): dropping it before that resets the stream.
///
/// [`Error::DeliveryCancelled`] means that this stream has ended early, by a timeout or because the
/// subscriber does not want it. The track goes on.
#[derive(Debug)]
#[must_use = "a stream that is dropped is reset"]
pub struct StreamPublisher {
    writer: ObjectWriter,
}

impl StreamPublisher {
    pub(super) fn new(writer: ObjectWriter) -> Self {
        Self { writer }
    }

    /// Returns the ID that this stream has in the events of
    /// [`MoQTSession::next_event`](super::MoQTSession::next_event).
    pub fn data_stream_id(&self) -> DataStreamId {
        self.writer.data_stream_id
    }

    /// Sends a whole object that was made just now. Waits until there is room for it.
    ///
    /// The delivery timeouts count from now. To pass on an object that is older, use
    /// [`begin_object`](Self::begin_object).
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
    /// `at` is when the object was made, or when it has arrived if we only pass it on. The delivery
    /// timeouts count from there.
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
    /// with the future, so keep a clone if the future may be dropped, for example in a `select!`.
    /// Then send the same piece again, or [`reset`](Self::reset) the stream: an object that is not
    /// complete cannot be followed by another one.
    ///
    /// Once this has returned `Ok`, do not send the piece again. It goes out in its place, unless
    /// the stream is reset or ends early.
    pub async fn object_payload(&mut self, payload: Bytes) -> Result<(), Error> {
        self.writer.object_payload(payload).await
    }

    /// Says that no more objects will join this subgroup, although some may still have to be
    /// written. Its delivery timeout counts from now on.
    pub fn subgroup_complete(&mut self) -> Result<(), Error> {
        let key = self.writer.key();
        self.writer
            .handle
            .handles(|handles, core| handles.write_complete(core, key))
    }

    /// Ends the stream in good order. This does not wait: what was written goes out first.
    ///
    /// # Errors
    ///
    /// [`Error::Api`] if the last object is not complete. Then the stream is reset.
    pub fn end_of_subgroup(self) -> Result<(), Error> {
        self.writer.end()
    }

    /// Ends the stream at once. What has not arrived yet is lost.
    pub fn reset(self, code: ResetStreamErrorCode) -> Result<(), Error> {
        self.writer.reset(code)
    }
}
