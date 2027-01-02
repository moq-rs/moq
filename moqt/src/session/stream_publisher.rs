//! The streams of a track that we send.

use std::future::poll_fn;
use std::time::Instant;

use bytes::Bytes;
use moqp::RequestId;
use moqp::code::ResetStreamErrorCode;
use moqp::object::{DataStreamId, ObjectHeader, TrackItem};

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

    pub(super) async fn await_ready_to_consume(&mut self) -> Result<PayloadPermit<'_>, Error> {
        let key = self.key();
        poll_fn(|cx| {
            self.handle
                .handles(|handles, core| handles.poll_flushed(core, key, cx))
        })
        .await?;
        Ok(PayloadPermit { writer: self })
    }

    /// Nothing waits between the permit and the write, so this is ready in the poll that accepts
    /// the payload.
    pub(super) async fn object_payload(&mut self, payload: Bytes) -> Result<(), Error> {
        self.await_ready_to_consume().await?.object_payload(payload)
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

/// The right to send one piece of an object without waiting, from
/// [`StreamPublisher::await_ready_to_consume`] or
/// [`FetchStreamPublisher::await_ready_to_consume`](super::FetchStreamPublisher::await_ready_to_consume).
///
/// While it exists, nothing else can be written to the stream. Dropping it changes nothing.
#[derive(Debug)]
#[must_use = "a permit that is dropped has written nothing"]
pub struct PayloadPermit<'a> {
    writer: &'a mut ObjectWriter,
}

impl PayloadPermit<'_> {
    /// Sends a piece of the object that was begun, and does not wait.
    ///
    /// `Ok` means that the piece is accepted: it goes out in its place, unless the stream is reset
    /// or ends early. It does not say that the peer has it.
    ///
    /// # Errors
    ///
    /// Nothing of the piece was written then.
    ///
    /// - [`Error::DeliveryCancelled`] if the stream has ended early since there is this permit, for
    ///   example because the subscriber does not want it any more.
    /// - [`Error::Api`] if no object was begun, or if the piece is longer than what is missing of it.
    /// - Any other error says why the session has ended.
    pub fn object_payload(self, payload: Bytes) -> Result<(), Error> {
        let key = self.writer.key();
        self.writer
            .handle
            .handles(|handles, core| handles.write_payload(core, key, &payload))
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

    /// Waits until the next piece of an object can be sent, and returns a permit for it.
    ///
    /// [`object_payload`](Self::object_payload) takes the piece before it waits. This does not, so
    /// the piece stays with the caller until the stream takes it.
    ///
    /// # Errors
    ///
    /// The same as of [`object_payload`](Self::object_payload) if the stream or the session has
    /// ended.
    ///
    /// # Cancel safety
    ///
    /// If the future is dropped, nothing has changed. The same is true of a permit that is not used.
    ///
    /// # Examples
    ///
    /// Passes on the payload of an object, and goes on reading while the stream is full. If the other
    /// branch is faster, all pieces are still in `waiting`:
    ///
    /// ```no_run
    /// use std::collections::VecDeque;
    ///
    /// use bytes::Bytes;
    /// use moqt::{Error, StreamPublisher};
    /// use tokio::sync::mpsc;
    ///
    /// async fn pass_on(
    ///     mut source: mpsc::Receiver<Bytes>,
    ///     stream: &mut StreamPublisher,
    /// ) -> Result<(), Error> {
    ///     let (mut waiting, mut has_ended) = (VecDeque::new(), false);
    ///     while !has_ended || !waiting.is_empty() {
    ///         tokio::select! {
    ///             permit = stream.await_ready_to_consume(), if !waiting.is_empty() => {
    ///                 let permit = permit?;
    ///                 if let Some(piece) = waiting.pop_front() {
    ///                     permit.object_payload(piece)?;
    ///                 }
    ///             }
    ///             piece = source.recv(), if !has_ended && waiting.len() < 16 => match piece {
    ///                 Some(piece) => waiting.push_back(piece),
    ///                 None => has_ended = true,
    ///             },
    ///         }
    ///     }
    ///     Ok(())
    /// }
    /// ```
    pub async fn await_ready_to_consume(&mut self) -> Result<PayloadPermit<'_>, Error> {
        self.writer.await_ready_to_consume().await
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
