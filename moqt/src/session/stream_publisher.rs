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

/// One subgroup on its stream. If it is dropped before its end, the stream is reset.
///
/// `Error::DeliveryCancelled` means that this stream has ended early. The track goes on.
#[derive(Debug)]
#[must_use = "a stream that is dropped is reset"]
pub struct StreamPublisher {
    writer: ObjectWriter,
}

impl StreamPublisher {
    pub(super) fn new(writer: ObjectWriter) -> Self {
        Self { writer }
    }

    /// As in the events of `MoQSession::next_event`.
    pub fn data_stream_id(&self) -> DataStreamId {
        self.writer.data_stream_id
    }

    /// Sends a whole object that was made now. Waits until there is room for it.
    ///
    /// If the future is dropped, the object goes out whole, or not at all.
    pub async fn object(&mut self, header: ObjectHeader, payload: Bytes) -> Result<(), Error> {
        self.writer.object(header, payload).await
    }

    /// Begins an object with a payload of `length` bytes, which `object_payload` sends.
    /// `at`: when it was made, or when it came if we only pass it on. The delivery
    /// timeouts count from there.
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

    /// No more objects will join this subgroup, but some may still have to be written.
    /// From now on its delivery timeout counts.
    pub fn subgroup_complete(&mut self) -> Result<(), Error> {
        let key = self.writer.key();
        self.writer.handle.with(|state| state.write_complete(key))
    }

    /// The end of the stream. It does not wait: what was written goes out first.
    pub fn end_of_subgroup(self) -> Result<(), Error> {
        self.writer.end()
    }

    /// Ends the stream at once. What has not arrived yet is lost.
    pub fn reset(self, code: ResetStreamErrorCode) -> Result<(), Error> {
        self.writer.reset(code)
    }
}
