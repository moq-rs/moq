//! The streams that the handles of a session write.
//!
//! The core says with an event whether there is room in a stream. So whoever writes here has to
//! pass on the events after each write.

use std::collections::{BTreeMap, VecDeque};
use std::task::{Context, Poll, Waker};

use bytes::Bytes;
use moqp::code::ResetStreamErrorCode;
use moqp::object::{DataStreamId, TrackItem};
use moqp::transport::FlowControlState;
use moqp::{MoQPublishError, RequestId};

use super::core_session::{CoreSession, is_too_far_behind};
use super::wakes::Wakes;
use crate::Error;

pub(super) type StreamKey = (RequestId, DataStreamId);

#[derive(Debug, Default)]
pub(super) struct Writers {
    writers: BTreeMap<StreamKey, Writer>,
    next_data_stream_id: u64,
    /// Those who wait for room to begin a stream, in the order in which they came. There is no
    /// stream yet, so there is no event for it either.
    ///
    /// One of them is woken at a time, and the next one when that one has begun its stream, or has
    /// gone. It keeps its place until then, in case that somebody else was faster.
    beginners: VecDeque<Beginner>,
}

#[derive(Debug)]
struct Beginner {
    request_id: RequestId,
    /// `None`: it was woken.
    waker: Option<Waker>,
}

#[derive(Debug)]
struct Writer {
    kind: StreamKind,
    is_unblocked: bool,
    /// Payload that we have accepted, but not the core. Its header has gone already. The next
    /// write waits until this is gone too.
    pending: Option<Bytes>,
    /// Of the object that was begun: what nobody has written yet.
    missing_payload: u64,
    /// The end follows `pending`. The application knows this stream no more.
    fin: bool,
    cancelled: Option<ResetStreamErrorCode>,
    waker: Option<Waker>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum StreamKind {
    Subgroup,
    Fill,
    /// The only stream of its request.
    Fetch,
}

impl StreamKind {
    fn of(begin: &TrackItem) -> Self {
        match begin {
            TrackItem::BeginFill { .. } => Self::Fill,
            TrackItem::BeginFetch { .. } => Self::Fetch,
            _ => Self::Subgroup,
        }
    }

    fn end(self, data_stream_id: DataStreamId) -> TrackItem {
        match self {
            Self::Subgroup => TrackItem::EndOfSubgroup { data_stream_id },
            Self::Fill | Self::Fetch => TrackItem::EndOfFetch { data_stream_id },
        }
    }
}

impl Writers {
    fn remove(&mut self, key: StreamKey, wakes: &mut Wakes) -> Option<StreamKind> {
        let writer = self.writers.remove(&key)?;
        // It can be of a future that is gone.
        wakes.retire(writer.waker);
        Some(writer.kind)
    }

    /// Of one request.
    pub(super) fn keys(&self, request_id: RequestId) -> Vec<StreamKey> {
        let first = (request_id, DataStreamId::new(0));
        let last = (request_id, DataStreamId::new(u64::MAX));
        let streams = self.writers.range(first..=last);
        streams.map(|(key, _)| *key).collect()
    }

    // --- To begin a stream

    /// Returns what the stream begins with. [`on_begun`](Self::on_begun) has to follow.
    pub(super) fn begin(
        &mut self,
        request_id: RequestId,
        item: impl FnOnce(DataStreamId) -> TrackItem,
        wakes: &mut Wakes,
    ) -> (StreamKey, TrackItem) {
        // It is here, so it need not be woken.
        let mut beginners = self.beginners.iter_mut();
        if let Some(beginner) = beginners.find(|it| it.request_id == request_id) {
            wakes.retire(beginner.waker.take());
        }
        let data_stream_id = DataStreamId::new(self.next_data_stream_id);
        self.next_data_stream_id += 1;
        let key = (request_id, data_stream_id);
        let item = item(data_stream_id);
        let writer = Writer {
            kind: StreamKind::of(&item),
            is_unblocked: false,
            pending: None,
            missing_payload: 0,
            fin: false,
            cancelled: None,
            waker: None,
        };
        self.writers.insert(key, writer);
        (key, item)
    }

    /// `result`: what the core says to it.
    pub(super) fn on_begun(
        &mut self,
        key: StreamKey,
        result: Result<(), Error>,
        core: &mut CoreSession,
        cx: &Context<'_>,
    ) -> Poll<Result<DataStreamId, Error>> {
        let (request_id, data_stream_id) = key;
        let Err(error) = result else {
            self.remove_beginner(request_id, core);
            return Poll::Ready(Ok(data_stream_id));
        };
        self.remove(key, core.wakes());
        if !is_too_far_behind(&error) {
            self.remove_beginner(request_id, core);
            return Poll::Ready(Err(error));
        }
        let mut beginners = self.beginners.iter_mut();
        if let Some(beginner) = beginners.find(|it| it.request_id == request_id) {
            core.wakes().park(&mut beginner.waker, cx);
        } else {
            self.beginners.push_back(Beginner {
                request_id,
                waker: Some(cx.waker().clone()),
            });
        }
        Poll::Pending
    }

    /// Wakes the next one if there is room now. This has to follow everything that may have made
    /// some.
    ///
    /// Normally, that is the first one. If that one was woken before and has done nothing since, it
    /// may be in a future that nobody polls, which must not hold up the others.
    pub(super) fn wake_beginner(&mut self, core: &mut CoreSession) {
        let mut beginners = self.beginners.iter_mut();
        if let Some(beginner) = beginners.find(|beginner| beginner.waker.is_some())
            && core.can_begin_stream()
        {
            core.wakes().wake(&mut beginner.waker);
        }
    }

    /// Whoever begins a stream for this request does not wait any more, so it is the turn of the
    /// next one.
    pub(super) fn remove_beginner(&mut self, request_id: RequestId, core: &mut CoreSession) {
        let place = self
            .beginners
            .iter()
            .position(|it| it.request_id == request_id);
        if let Some(beginner) = place.and_then(|place| self.beginners.remove(place)) {
            core.wakes().retire(beginner.waker);
            self.wake_beginner(core);
        }
    }

    /// The peer has cancelled the request, which whoever waits for room has to hear.
    pub(super) fn cancel_beginner(&mut self, request_id: RequestId, wakes: &mut Wakes) {
        let mut beginners = self.beginners.iter_mut();
        if let Some(beginner) = beginners.find(|it| it.request_id == request_id) {
            wakes.wake(&mut beginner.waker);
        }
    }

    // --- To write

    fn check(&self, key: StreamKey, core: &CoreSession) -> Result<&Writer, Error> {
        let writer = self.writers.get(&key);
        if let Some(writer) = writer
            && writer.cancelled.is_none()
            && core.end().is_none()
        {
            return Ok(writer);
        }
        // The core cancels all streams when the session ends.
        Err(
            match (core.end(), writer.and_then(|writer| writer.cancelled)) {
                (Some(end), _) => end.clone(),
                (None, Some(code)) => Error::DeliveryCancelled(code),
                (None, None) => Error::Api(moqp::Error::UnknownId),
            },
        )
    }

    /// Ready when the stream takes an object.
    pub(super) fn poll_stream(
        &mut self,
        key: StreamKey,
        core: &mut CoreSession,
        cx: &Context<'_>,
    ) -> Poll<Result<(), Error>> {
        let writer = self.check(key, core)?;
        if writer.pending.is_none() && writer.is_unblocked {
            return Poll::Ready(Ok(()));
        }
        self.park(key, core, cx)
    }

    /// Ready when all payload has gone.
    pub(super) fn poll_flushed(
        &mut self,
        key: StreamKey,
        core: &mut CoreSession,
        cx: &Context<'_>,
    ) -> Poll<Result<(), Error>> {
        if self.check(key, core)?.pending.is_none() {
            return Poll::Ready(Ok(()));
        }
        self.park(key, core, cx)
    }

    fn park<T>(&mut self, key: StreamKey, core: &mut CoreSession, cx: &Context<'_>) -> Poll<T> {
        if let Some(writer) = self.writers.get_mut(&key) {
            core.wakes().park(&mut writer.waker, cx);
        }
        Poll::Pending
    }

    /// `result`: what the core says to `item`, which begins an object or is a whole one. `false`:
    /// there is no room now, and nothing has changed.
    pub(super) fn on_header(
        &mut self,
        key: StreamKey,
        item: &TrackItem,
        result: Result<(), Error>,
    ) -> Result<bool, Error> {
        let writer = self.writers.get_mut(&key);
        match result {
            Ok(()) => {
                if let Some(writer) = writer {
                    writer.missing_payload = match item {
                        TrackItem::BeginObject { length, .. } => *length,
                        _ => 0,
                    };
                }
                Ok(true)
            }
            // It has said that there is room again later. Otherwise nobody would wake us.
            Err(error)
                if is_too_far_behind(&error) && writer.is_some_and(|it| !it.is_unblocked) =>
            {
                Ok(false)
            }
            Err(error) => Err(error),
        }
    }

    /// Returns what to write for a piece of the object that was begun.
    pub(super) fn payload(
        &self,
        key: StreamKey,
        payload: &Bytes,
        core: &CoreSession,
    ) -> Result<TrackItem, Error> {
        self.check(key, core)?;
        Ok(TrackItem::ObjectPayload {
            data_stream_id: key.1,
            payload: payload.clone(),
        })
    }

    /// `result`: what the core says to this piece. It is taken, unless the object is not that
    /// long. If there is no room now, it goes out later, also if nobody waits for that.
    pub(super) fn on_payload(
        &mut self,
        key: StreamKey,
        payload: &Bytes,
        result: Result<(), Error>,
    ) -> Result<(), Error> {
        // The core looks at the length first, so this says that only the room is missing.
        let pending = match result {
            Ok(()) => None,
            Err(error) if is_too_far_behind(&error) => Some(payload.clone()),
            Err(error) => return Err(error),
        };
        if let Some(writer) = self.writers.get_mut(&key) {
            writer.pending = pending;
            writer.missing_payload -= payload.len() as u64;
        }
        Ok(())
    }

    /// An event of the core.
    pub(super) fn on_flow_control(
        &mut self,
        key: StreamKey,
        state: FlowControlState,
        core: &mut CoreSession,
    ) {
        if let Some(writer) = self.writers.get_mut(&key) {
            writer.is_unblocked = state == FlowControlState::Unblocked;
            if writer.is_unblocked {
                core.wakes().wake(&mut writer.waker);
                self.flush(key, core);
            }
        }
    }

    /// Writes what has waited for room.
    fn flush(&mut self, key: StreamKey, core: &mut CoreSession) {
        let Some(writer) = self.writers.get_mut(&key) else {
            return;
        };
        let (request_id, data_stream_id) = key;
        if let Some(payload) = &writer.pending {
            let payload = payload.clone();
            let item = TrackItem::ObjectPayload {
                data_stream_id,
                payload,
            };
            let result = core.write(request_id, item);
            if result.is_err_and(|error| is_too_far_behind(&error)) {
                return;
            }
            writer.pending = None;
        }
        if writer.fin {
            // An error: it was cancelled in this moment.
            let _ = core.write(request_id, writer.kind.end(data_stream_id));
            self.remove(key, core.wakes());
        }
    }

    pub(super) fn is_open(&self, key: StreamKey, core: &CoreSession) -> Result<(), Error> {
        self.check(key, core).map(drop)
    }

    // --- The end of a stream

    /// Returns what to write, unless it has to wait for the payload. [`on_end`](Self::on_end) has
    /// to follow if the core has taken it.
    pub(super) fn end(
        &mut self,
        key: StreamKey,
        core: &CoreSession,
    ) -> Result<Option<TrackItem>, Error> {
        let writer = self.check(key, core)?;
        if writer.pending.is_none() {
            return Ok(Some(writer.kind.end(key.1)));
        }
        if writer.missing_payload > 0 {
            // The core would say so only when the payload has gone, and then nobody listens.
            let error = MoQPublishError::ApiError("the last object is not complete");
            return Err(Error::Api(error.into()));
        }
        if let Some(writer) = self.writers.get_mut(&key) {
            writer.fin = true;
        }
        Ok(None)
    }

    /// Returns which kind of stream has ended.
    pub(super) fn on_end(&mut self, key: StreamKey, wakes: &mut Wakes) -> Option<StreamKind> {
        match self.writers.get(&key) {
            Some(writer) if writer.fin => Some(writer.kind),
            _ => self.remove(key, wakes),
        }
    }

    /// Forgets the stream. An error: it has ended already.
    pub(super) fn reset(
        &mut self,
        key: StreamKey,
        core: &mut CoreSession,
    ) -> Result<StreamKind, Error> {
        let kind = self.check(key, core).map(|writer| writer.kind);
        self.remove(key, core.wakes());
        kind
    }

    /// The peer does not want it any more. Returns which kind of stream has ended.
    pub(super) fn cancel(
        &mut self,
        key: StreamKey,
        code: ResetStreamErrorCode,
        wakes: &mut Wakes,
    ) -> Option<StreamKind> {
        let writer = self.writers.get_mut(&key)?;
        writer.cancelled.get_or_insert(code);
        writer.pending = None;
        wakes.wake(&mut writer.waker);
        let kind = writer.kind;
        if writer.fin {
            self.remove(key, wakes); // The application knows it no more.
        }
        Some(kind)
    }

    /// The session has ended. Wakes everybody.
    pub(super) fn finish(&mut self, wakes: &mut Wakes) {
        self.writers.retain(|_, writer| {
            writer.pending = None; // It cannot go out any more.
            wakes.wake(&mut writer.waker);
            !writer.fin
        });
        for beginner in &mut self.beginners {
            wakes.wake(&mut beginner.waker);
        }
    }

    // --- For tests

    #[cfg(test)]
    pub(super) fn len(&self) -> usize {
        self.writers.len()
    }

    /// How much each of them has accepted, but not the core.
    #[cfg(test)]
    pub(super) fn pending(&self) -> Vec<usize> {
        let pending = self.writers.values().filter_map(|it| it.pending.as_ref());
        pending.map(Bytes::len).collect()
    }
}
