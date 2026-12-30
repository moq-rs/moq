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

    async fn wait_for_room(&mut self) -> Result<(), Error> {
        let key = self.key();
        poll_fn(|cx| self.handle.with(|state| state.poll_stream(key, cx))).await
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

    /// `item` and the payload that belongs to it, together or not at all.
    pub(super) async fn write(&mut self, item: TrackItem, payload: Bytes) -> Result<(), Error> {
        let key = self.key();
        loop {
            self.wait_for_room().await?;
            // Nothing can come between the two, not even the end of the future.
            let is_written = self.handle.with(|state| {
                let is_written = state.write_header(key, item.clone())?;
                if is_written && !payload.is_empty() {
                    state.write_payload(key, payload.clone())?;
                }
                Ok::<_, Error>(is_written)
            })?;
            if is_written {
                return self.wait_until_flushed().await;
            }
        }
    }

    pub(super) async fn object_payload(&mut self, payload: Bytes) -> Result<(), Error> {
        let key = self.key();
        // One that is still there comes first.
        self.wait_until_flushed().await?;
        self.handle
            .with(|state| state.write_payload(key, payload))?;
        self.wait_until_flushed().await
    }

    async fn wait_until_flushed(&mut self) -> Result<(), Error> {
        let key = self.key();
        poll_fn(|cx| self.handle.with(|state| state.poll_flushed(key, cx))).await
    }

    /// If this is an error, the stream is reset.
    pub(super) fn end(mut self) -> Result<(), Error> {
        let key = self.key();
        self.handle.with(|state| state.end_stream(key))?;
        self.has_ended = true;
        Ok(())
    }

    pub(super) fn reset(mut self, code: ResetStreamErrorCode) -> Result<(), Error> {
        self.reset_with(code)
    }

    fn reset_with(&mut self, code: ResetStreamErrorCode) -> Result<(), Error> {
        self.has_ended = true;
        let key = self.key();
        self.handle.with(|state| state.reset_stream(key, code))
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
    /// [`MoQSession::next_event`](super::MoQSession::next_event).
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
    /// If the future is dropped, the object goes out whole, or not at all.
    pub async fn object(&mut self, header: ObjectHeader, payload: Bytes) -> Result<(), Error> {
        self.writer.object(header, payload).await
    }

    /// Begins an object with a payload of `length` bytes, which
    /// [`object_payload`](Self::object_payload) sends. Waits until there is room for it.
    ///
    /// `at` is when the object was made, or when it has arrived if we only pass it on. The delivery
    /// timeouts count from there.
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
    /// If the future is dropped, the payload goes out nevertheless. Do not send it again.
    pub async fn object_payload(&mut self, payload: Bytes) -> Result<(), Error> {
        self.writer.object_payload(payload).await
    }

    /// Says that no more objects will join this subgroup, although some may still have to be
    /// written. Its delivery timeout counts from now on.
    pub fn subgroup_complete(&mut self) -> Result<(), Error> {
        let key = self.writer.key();
        self.writer.handle.with(|state| state.write_complete(key))
    }

    /// Ends the stream in good order. This does not wait: what was written goes out first.
    pub fn end_of_subgroup(self) -> Result<(), Error> {
        self.writer.end()
    }

    /// Ends the stream at once. What has not arrived yet is lost.
    pub fn reset(self, code: ResetStreamErrorCode) -> Result<(), Error> {
        self.writer.reset(code)
    }
}
