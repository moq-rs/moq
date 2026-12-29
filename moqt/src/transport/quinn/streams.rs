use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::ops::Bound;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll, Waker};
use std::time::{Duration, Instant};

use bytes::{Buf, Bytes};
use moqp::{
    ResetStreamErrorCode, SendPriority, SessionCloseErrorCode, StreamId, Timed, TransportAction,
    TransportInput,
};
use quinn::{
    ConnectionError, ReadError, RecvStream, Runtime, SendStream, StoppedError, VarInt, WriteError,
};

use super::signals::{Signal, Signals, Wait, poll_once};
use crate::transport::send_queue::SendQueue;
use crate::{AsyncTimer, TransportError};

/// At most this much is read or written at a time. Then it is the turn of
/// another stream.
const CHUNK: usize = 4 << 10;

/// Data that `quinn` gets beyond its window. There has to be some, or it would think that
/// we have nothing to send. When it is used up, writing goes on after so much is free
/// again: many small writes are slow.
const AHEAD: u64 = 4 << 10;

/// Nobody tells us that a stream was reset whose data waits in `quinn`. So we look this
/// often.
const CHECK: Duration = Duration::from_millis(100);

type BothHalves = (SendStream, RecvStream);

/// Everything in a connection after its handshake.
///
/// `quinn` sends in the order of a number for each stream, and that can only come close to
/// the order of MOQT. It also cannot take data back that has become too old. So it gets
/// only a little more than the network can take now. The rest waits here, where the most
/// important data can overtake it.
#[derive(Debug)]
pub(super) struct Streams {
    runtime: Arc<dyn Runtime>,
    quinn: quinn::Connection,
    /// We have closed it, or the session knows that it has ended.
    is_over: bool,
    /// It has ended, but the session does not know yet: it gets the data first.
    end: Option<Option<SessionCloseErrorCode>>,
    error: Option<TransportError>,
    /// Packets that were sent before we have closed it.
    sent: u64,

    inputs: VecDeque<TransportInput>,
    signals: Signals,
    lost: Wait<ConnectionError>,
    new_uni: Wait<Result<RecvStream, ConnectionError>>,
    new_bidi: Wait<Result<BothHalves, ConnectionError>>,
    datagram: Wait<Result<Bytes, ConnectionError>>,
    /// `quinn` cannot say how many streams the peer allows. So one of each kind is always
    /// open already, and the session is told that it may open one more.
    open_uni: Wait<Result<SendStream, ConnectionError>>,
    open_bidi: Wait<Result<BothHalves, ConnectionError>>,
    next_uni: Option<SendStream>,
    next_bidi: Option<BothHalves>,

    streams: HashMap<StreamId, Stream>,
    readable: VecDeque<StreamId>,
    /// They have data that the session does not want now. Checked when the timer says so.
    paused: BTreeSet<StreamId>,
    timer: Option<Pin<Box<dyn AsyncTimer>>>,
    writable: SendQueue,
    /// When data was written last, by subscriber and publisher priority.
    written_at: BTreeMap<(u8, u8), Instant>,
    /// Of the network, at the begin of `write`.
    now: Instant,
    congestion_window: u64,
    /// The window grows by all that is acknowledged.
    is_slow_start: bool,
    rtt: Duration,
    /// What `quinn` has.
    send_window: Option<u64>,
    max_datagram_size: Option<usize>,
}

/// `None`: there is no such direction, or it has ended.
#[derive(Debug)]
struct Stream {
    send: Option<SendHalf>,
    receive: Option<ReceiveHalf>,
}

#[derive(Debug)]
struct SendHalf {
    stream: SendStream,
    waker: Waker,
    stopped: Wait<Result<Option<VarInt>, StoppedError>>,
    priority: SendPriority,
    /// What `quinn` has.
    number: i32,
    /// Not written yet.
    buffer: VecDeque<Bytes>,
    fin: bool,
    /// `quinn` will say when it can go on.
    is_blocked: bool,
    written: u64,
}

#[derive(Debug)]
struct ReceiveHalf {
    stream: RecvStream,
    waker: Waker,
    /// The session wants to have the data.
    is_enabled: bool,
    /// In `readable`.
    is_queued: bool,
}

impl SendHalf {
    fn has_work(&self) -> bool {
        !self.is_blocked && (self.fin || !self.buffer.is_empty())
    }
}

impl Streams {
    pub(super) fn new(runtime: Arc<dyn Runtime>, quinn: quinn::Connection) -> Self {
        let signals = Signals::default();
        let mut lost = Wait::new(signals.waker(Signal::Lost));
        let connection = quinn.clone();
        lost.set(async move { connection.closed().await });
        let mut this = Self {
            now: runtime.now(),
            runtime,
            is_over: false,
            end: None,
            error: None,
            sent: 0,
            inputs: VecDeque::new(),
            lost,
            new_uni: Wait::new(signals.waker(Signal::NewUni)),
            new_bidi: Wait::new(signals.waker(Signal::NewBidi)),
            datagram: Wait::new(signals.waker(Signal::Datagram)),
            open_uni: Wait::new(signals.waker(Signal::OpenUni)),
            open_bidi: Wait::new(signals.waker(Signal::OpenBidi)),
            signals,
            next_uni: None,
            next_bidi: None,
            streams: HashMap::new(),
            readable: VecDeque::new(),
            paused: BTreeSet::new(),
            timer: None,
            writable: SendQueue::default(),
            written_at: BTreeMap::new(),
            congestion_window: 0,
            is_slow_start: true,
            rtt: quinn.rtt(),
            send_window: None,
            max_datagram_size: None,
            quinn,
        };
        this.wait_for_uni();
        this.wait_for_bidi();
        this.wait_for_datagram();
        this.open_next_uni();
        this.open_next_bidi();
        // Each has to be polled once, so that `quinn` knows of it.
        this.handle_signals(&[
            Signal::OpenUni,
            Signal::OpenBidi,
            Signal::NewUni,
            Signal::NewBidi,
            Signal::Datagram,
            Signal::Lost,
        ]);
        this.check_datagram_size();
        this
    }

    /// Why the connection was lost.
    pub(super) fn error(&self) -> Option<&TransportError> {
        self.error.as_ref()
    }

    pub(super) fn quinn(&self) -> &quinn::Connection {
        &self.quinn
    }

    /// After `CloseSession`: a packet that says so has left.
    pub(super) fn has_told(&self) -> bool {
        self.quinn.stats().udp_tx.datagrams > self.sent
    }

    // --- What `quinn` waits for

    fn wait_for_uni(&mut self) {
        let quinn = self.quinn.clone();
        self.new_uni.set(async move { quinn.accept_uni().await });
    }

    fn wait_for_bidi(&mut self) {
        let quinn = self.quinn.clone();
        self.new_bidi.set(async move { quinn.accept_bi().await });
    }

    fn wait_for_datagram(&mut self) {
        let quinn = self.quinn.clone();
        self.datagram
            .set(async move { quinn.read_datagram().await });
    }

    fn open_next_uni(&mut self) {
        let quinn = self.quinn.clone();
        self.open_uni.set(async move { quinn.open_uni().await });
    }

    fn open_next_bidi(&mut self) {
        let quinn = self.quinn.clone();
        self.open_bidi.set(async move { quinn.open_bi().await });
    }

    fn handle_signals(&mut self, signals: &[Signal]) {
        for signal in signals {
            self.handle_signal(*signal);
        }
    }

    /// It changes when the path does, and `quinn` does not say so. Returns whether it has.
    fn check_datagram_size(&mut self) -> bool {
        let size = self.quinn.max_datagram_size();
        if self.max_datagram_size != size {
            self.max_datagram_size = size;
            self.inputs.push_back(TransportInput::MaxDatagramSize(size));
            return true;
        }
        false
    }

    fn handle_signal(&mut self, signal: Signal) {
        match signal {
            Signal::OpenUni => {
                if let Some(Ok(stream)) = self.open_uni.poll() {
                    self.next_uni = Some(stream);
                    let additional = 1;
                    let credit = TransportInput::UniStreamCredit { additional };
                    self.inputs.push_back(credit);
                }
            }
            Signal::OpenBidi => {
                if let Some(Ok(halves)) = self.open_bidi.poll() {
                    self.next_bidi = Some(halves);
                    let additional = 1;
                    let credit = TransportInput::BidiStreamCredit { additional };
                    self.inputs.push_back(credit);
                }
            }
            Signal::NewUni => {
                while let Some(Ok(receive)) = self.new_uni.poll() {
                    let stream_id = peer(receive.id());
                    self.add_stream(stream_id, None, Some(receive), SendPriority::Request);
                    self.inputs
                        .push_back(TransportInput::NewUniStream { stream_id });
                    self.begin_to_wait(stream_id);
                    self.wait_for_uni();
                }
            }
            Signal::NewBidi => {
                while let Some(Ok((send, receive))) = self.new_bidi.poll() {
                    let stream_id = peer(receive.id());
                    let priority = SendPriority::Request;
                    self.add_stream(stream_id, Some(send), Some(receive), priority);
                    self.inputs
                        .push_back(TransportInput::NewBidiStream { stream_id });
                    self.begin_to_wait(stream_id);
                    self.wait_for_bidi();
                }
            }
            Signal::Datagram => {
                while let Some(Ok(datagram)) = self.datagram.poll() {
                    self.inputs.push_back(TransportInput::Datagram(datagram));
                    self.wait_for_datagram();
                }
            }
            Signal::Lost => {
                if let Some(reason) = self.lost.poll() {
                    self.on_lost(reason);
                }
            }
            Signal::Read(stream_id) => self.queue_read(stream_id),
            Signal::Write(stream_id) => {
                if let Some(send) = self.send_half(stream_id) {
                    send.is_blocked = false;
                    self.queue_write(stream_id);
                }
            }
            Signal::Stopped(stream_id) => self.on_stopped(stream_id),
        }
    }

    fn on_stopped(&mut self, stream_id: StreamId) {
        let Some(send) = self.send_half(stream_id) else {
            return;
        };
        match send.stopped.poll() {
            Some(Ok(Some(code))) => {
                let code = ResetStreamErrorCode::new(code.into_inner());
                self.inputs
                    .push_back(TransportInput::StopSending { stream_id, code });
            }
            // The peer has all of it.
            Some(Ok(None)) => {
                self.end_send(stream_id);
                self.inputs
                    .push_back(TransportInput::Finished { stream_id });
            }
            Some(Err(_)) | None => {} // See `on_lost`.
        }
    }

    /// The session gets what is here before it learns of this.
    fn on_lost(&mut self, reason: ConnectionError) {
        if self.is_over || self.end.is_some() {
            return;
        }
        let code = match &reason {
            ConnectionError::ApplicationClosed(close) => {
                Some(SessionCloseErrorCode::new(close.error_code.into_inner()))
            }
            _ => None,
        };
        log::debug!("the connection has ended: {reason}");
        self.error = Some(TransportError::new(reason));
        self.end = Some(code);
        for signal in [Signal::NewUni, Signal::NewBidi, Signal::Datagram] {
            self.handle_signal(signal);
        }
        let mut stream_ids: Vec<_> = self.streams.keys().copied().collect();
        stream_ids.sort_unstable();
        for stream_id in stream_ids {
            self.queue_read(stream_id);
        }
    }

    // --- Streams

    fn send_half(&mut self, stream_id: StreamId) -> Option<&mut SendHalf> {
        self.streams.get_mut(&stream_id)?.send.as_mut()
    }

    fn receive_half(&mut self, stream_id: StreamId) -> Option<&mut ReceiveHalf> {
        self.streams.get_mut(&stream_id)?.receive.as_mut()
    }

    fn add_stream(
        &mut self,
        stream_id: StreamId,
        send: Option<SendStream>,
        receive: Option<RecvStream>,
        priority: SendPriority,
    ) {
        let has_send = send.is_some();
        let send = send.map(|stream| {
            let mut stopped = Wait::new(self.signals.waker(Signal::Stopped(stream_id)));
            stopped.set(stream.stopped());
            SendHalf {
                stream,
                waker: self.signals.waker(Signal::Write(stream_id)),
                stopped,
                priority,
                number: 0,
                buffer: VecDeque::new(),
                fin: false,
                is_blocked: false,
                written: 0,
            }
        });
        let receive = receive.map(|stream| ReceiveHalf {
            stream,
            waker: self.signals.waker(Signal::Read(stream_id)),
            is_enabled: true,
            is_queued: false,
        });
        self.streams.insert(stream_id, Stream { send, receive });
        if has_send {
            self.writable.open(stream_id, &priority);
            self.number_streams(&priority);
        }
    }

    /// So that `quinn` knows that we wait for news of it. These come after the news that
    /// there is a stream.
    fn begin_to_wait(&mut self, stream_id: StreamId) {
        self.on_stopped(stream_id);
        self.queue_read(stream_id);
    }

    fn end_send(&mut self, stream_id: StreamId) -> Option<SendHalf> {
        let send = self.streams.get_mut(&stream_id)?.send.take()?;
        self.writable.close(stream_id, &send.priority);
        self.forget_ended(stream_id);
        Some(send)
    }

    fn end_receive(&mut self, stream_id: StreamId) -> Option<ReceiveHalf> {
        let receive = self.streams.get_mut(&stream_id)?.receive.take();
        self.paused.remove(&stream_id);
        self.forget_ended(stream_id);
        receive
    }

    fn forget_ended(&mut self, stream_id: StreamId) {
        if let Some(stream) = self.streams.get(&stream_id)
            && stream.send.is_none()
            && stream.receive.is_none()
        {
            self.streams.remove(&stream_id);
        }
    }

    // --- Reading

    fn queue_read(&mut self, stream_id: StreamId) {
        if let Some(receive) = self.receive_half(stream_id)
            && !receive.is_queued
        {
            receive.is_queued = true;
            self.readable.push_back(stream_id);
        }
    }

    /// The next piece of data. Every stream gets its turn.
    fn read(&mut self) -> Option<TransportInput> {
        while let Some(stream_id) = self.readable.pop_front() {
            let Some(receive) = self.receive_half(stream_id) else {
                continue;
            };
            receive.is_queued = false;
            // The data can wait, but not the news that there will be no more. An empty read
            // finds that. `received_reset` would also wake us, but until version 0.11.12,
            // `quinn` never forgets its waker if the rest is read without a pause.
            let is_enabled = receive.is_enabled;
            let max_length = if is_enabled { CHUNK } else { 0 };
            let read = receive.stream.read_chunk(max_length, true);
            let (data, fin) = match poll_once(&receive.waker, read) {
                Poll::Pending => continue,
                Poll::Ready(Ok(Some(_))) if !is_enabled => {
                    self.paused.insert(stream_id);
                    continue;
                }
                Poll::Ready(Ok(Some(chunk))) => (chunk.bytes, false),
                Poll::Ready(Ok(None)) => (Bytes::new(), true),
                Poll::Ready(Err(ReadError::Reset(code))) => {
                    return Some(self.on_reset(stream_id, code));
                }
                Poll::Ready(Err(ReadError::ConnectionLost(_))) => continue,
                Poll::Ready(Err(error)) => {
                    log::debug!("{stream_id:?} cannot be read: {error}");
                    self.end_receive(stream_id);
                    continue;
                }
            };
            if fin {
                self.end_receive(stream_id);
            } else {
                self.queue_read(stream_id);
            }
            return Some(TransportInput::StreamData {
                stream_id,
                data,
                fin,
            });
        }
        None
    }

    /// Returns whether it was time to look at the paused streams.
    fn check_paused(&mut self, cx: &mut Context<'_>) -> bool {
        if self.paused.is_empty() {
            return false;
        }
        let next = self.runtime.now() + CHECK;
        let timer = self
            .timer
            .get_or_insert_with(|| self.runtime.new_timer(next));
        if timer.as_mut().poll(cx).is_pending() {
            return false;
        }
        timer.as_mut().reset(next);
        for stream_id in std::mem::take(&mut self.paused) {
            self.queue_read(stream_id);
        }
        true
    }

    fn on_reset(&mut self, stream_id: StreamId, code: VarInt) -> TransportInput {
        self.end_receive(stream_id);
        let code = ResetStreamErrorCode::new(code.into_inner());
        TransportInput::ResetStream { stream_id, code }
    }

    // --- Writing

    fn queue_write(&mut self, stream_id: StreamId) {
        if let Some(stream) = self.streams.get(&stream_id)
            && let Some(send) = &stream.send
            && send.has_work()
        {
            self.writable.push(stream_id, &send.priority);
        }
    }

    /// How much data `quinn` may hold that is not acknowledged yet.
    ///
    /// Data that is more important than other data under way gets more room. `quinn` sends
    /// it first, so it must not wait here until the other data is through. After a loss
    /// that would take long.
    fn window(&self, is_urgent: bool) -> u64 {
        let window = self.congestion_window;
        // After a loss it also holds what has to be sent again. A larger window does
        // not use a link better, but data gets too old in it.
        let window = if self.is_slow_start {
            // `quinn` sends again before this task runs. If it had nothing left then, it
            // would not let the window grow.
            window.saturating_mul(2)
        } else {
            window.saturating_add(window / 4)
        };
        if is_urgent {
            window.saturating_mul(3)
        } else {
            window
        }
    }

    fn set_send_window(&mut self, window: u64) {
        // Each call wakes a task of `quinn`.
        if self.send_window != Some(window) {
            self.send_window = Some(window);
            self.quinn.set_send_window(window);
        }
    }

    /// Whether less important data may still be under way.
    fn is_urgent(&self, level: (u8, u8)) -> bool {
        let after = (Bound::Excluded(level), Bound::Unbounded);
        let mut less_important = self.written_at.range(after);
        less_important.any(|(_, at)| *at + 3 * self.rtt > self.now)
    }

    fn note_written(&mut self, level: (u8, u8)) {
        self.written_at.insert(level, self.now);
        if self.written_at.len() > 16 {
            let (now, recently) = (self.now, 3 * self.rtt);
            self.written_at.retain(|_, at| *at + recently > now);
        }
    }

    /// As much as the network can take, the most important first.
    fn write(&mut self) {
        if self.writable.first().is_none() {
            return;
        }
        self.now = self.runtime.now();
        let congestion = self.quinn.congestion_state();
        self.congestion_window = congestion.window();
        let threshold = congestion.metrics().ssthresh;
        self.is_slow_start = threshold.is_none_or(|bytes| self.congestion_window < bytes);
        self.rtt = self.quinn.rtt();
        while let Some(stream_id) = self.writable.first() {
            let Some(send) = self.send_half(stream_id) else {
                break;
            };
            let priority = send.priority;
            if send.buffer.is_empty() {
                // Only the end is missing.
                send.fin = false;
                if let Err(error) = send.stream.finish() {
                    log::debug!("{stream_id:?} cannot be finished: {error}");
                }
                self.writable.remove(stream_id, &priority);
            } else {
                self.write_chunk(stream_id, priority);
            }
        }
        // It tells which streams can go on. With more room than that, they would be woken
        // all the time, and could not write.
        self.set_send_window(self.window(false));
    }

    fn write_chunk(&mut self, stream_id: StreamId, priority: SendPriority) {
        let level = match priority {
            SendPriority::Data {
                subscriber,
                publisher,
                ..
            } => Some((subscriber, publisher)),
            _ => None,
        };
        let is_urgent = level.is_some_and(|level| self.is_urgent(level));
        // Control messages and requests are small and have no limit.
        self.set_send_window(match level {
            Some(_) => self.window(is_urgent).saturating_add(AHEAD),
            None => VarInt::MAX.into_inner(),
        });
        let Some(send) = self.send_half(stream_id) else {
            return;
        };
        // Headers are small, so there are often several pieces.
        let mut room = CHUNK;
        let mut chunks = Vec::new();
        for data in &send.buffer {
            chunks.push(data.slice(..data.len().min(room)));
            room = room.saturating_sub(data.len());
            if room == 0 {
                break;
            }
        }
        let result = poll_once(&send.waker, send.stream.write_chunks(&mut chunks));
        let written = match result {
            Poll::Ready(Ok(written)) => written.bytes,
            Poll::Pending => {
                send.is_blocked = true;
                0
            }
            Poll::Ready(Err(error)) => {
                // The session will reset it, or the connection is lost.
                log::debug!("{stream_id:?} takes no data: {error}");
                send.buffer.clear();
                send.fin &= matches!(error, WriteError::ConnectionLost(_));
                send.is_blocked |= send.fin;
                0
            }
        };
        let mut left = written;
        while left > 0
            && let Some(data) = send.buffer.front_mut()
        {
            let len = data.len().min(left);
            data.advance(len);
            left -= len;
            if data.is_empty() {
                send.buffer.pop_front();
            }
        }
        send.written += written as u64;
        let total = send.written;
        if !send.has_work() {
            self.writable.remove(stream_id, &priority);
        }
        if written > 0 {
            self.writable.on_written(&priority, written);
            if let Some(level) = level {
                self.note_written(level);
                self.inputs
                    .push_back(TransportInput::Written { stream_id, total });
            }
        }
    }

    fn set_priority(&mut self, stream_id: StreamId, new: SendPriority) {
        let Some(send) = self.send_half(stream_id) else {
            return;
        };
        let old = std::mem::replace(&mut send.priority, new);
        self.writable.close(stream_id, &old);
        self.writable.open(stream_id, &new);
        self.queue_write(stream_id);
        self.number_streams(&new);
    }

    /// For what `quinn` has already.
    fn number_streams(&mut self, priority: &SendPriority) {
        for (stream_id, number) in self.writable.numbers(priority) {
            if let Some(stream) = self.streams.get_mut(&stream_id)
                && let Some(send) = &mut stream.send
                && send.number != number
            {
                send.number = number;
                let _ = send.stream.set_priority(number);
            }
        }
    }

    // --- To and from the session

    pub(super) fn poll_input(&mut self, cx: &mut Context<'_>) -> Poll<Timed<TransportInput>> {
        if self.is_over {
            return Poll::Pending; // Nothing comes any more.
        }
        loop {
            // First: the peer may not want what we would write.
            let signals = self.signals.take(cx);
            if !signals.is_empty() {
                self.handle_signals(&signals);
            }
            if self.inputs.is_empty() && self.end.is_none() {
                self.write();
            }
            let input = self.inputs.pop_front().or_else(|| self.read());
            if let Some(input) = input {
                return Poll::Ready(Timed::new(self.runtime.now(), input));
            }
            if signals.is_empty() && !self.check_paused(cx) && !self.check_datagram_size() {
                break;
            }
        }
        let Some(code) = self.end.take() else {
            return Poll::Pending;
        };
        self.is_over = true;
        let end = TransportInput::SessionEnd { code };
        Poll::Ready(Timed::new(self.runtime.now(), end))
    }

    pub(super) fn handle_action(&mut self, action: TransportAction) {
        if self.is_over {
            return;
        }
        match action {
            TransportAction::CreateUniStream {
                stream_id,
                priority,
            } => {
                let Some(send) = self.next_uni.take() else {
                    return without_credit(stream_id);
                };
                self.add_stream(stream_id, Some(send), None, priority);
                self.begin_to_wait(stream_id);
                self.open_next_uni();
                self.handle_signal(Signal::OpenUni);
            }
            TransportAction::CreateBidiStream {
                stream_id,
                priority,
            } => {
                let Some((send, receive)) = self.next_bidi.take() else {
                    return without_credit(stream_id);
                };
                self.add_stream(stream_id, Some(send), Some(receive), priority);
                self.begin_to_wait(stream_id);
                self.open_next_bidi();
                self.handle_signal(Signal::OpenBidi);
            }
            TransportAction::WriteStreamData {
                stream_id,
                data,
                fin,
            } => {
                if let Some(send) = self.send_half(stream_id) {
                    if !data.is_empty() {
                        send.buffer.push_back(data);
                    }
                    send.fin |= fin;
                    self.queue_write(stream_id);
                }
            }
            TransportAction::SetPriority {
                stream_id,
                priority,
            } => self.set_priority(stream_id, priority),
            TransportAction::ResetStream { stream_id, code } => {
                if let Some(mut send) = self.end_send(stream_id) {
                    // An error: it has ended already.
                    let _ = send.stream.reset(to_var_int(code.0));
                }
            }
            TransportAction::StopSending { stream_id, code } => {
                if let Some(mut receive) = self.end_receive(stream_id) {
                    let _ = receive.stream.stop(to_var_int(code.0));
                }
            }
            TransportAction::SetReadable { stream_id, enabled } => {
                if let Some(receive) = self.receive_half(stream_id) {
                    receive.is_enabled = enabled;
                    self.paused.remove(&stream_id);
                    // Also if not: from now on we only wait for its end.
                    self.queue_read(stream_id);
                }
            }
            TransportAction::SendDatagram(data) => {
                // If there is no room, the oldest ones go. They are the least useful.
                if let Err(error) = self.quinn.send_datagram(data) {
                    log::debug!("a datagram was not sent: {error}");
                }
            }
            TransportAction::CloseSession { code, reason } => {
                self.close(to_var_int(code.0), reason.as_bytes());
            }
            _ => log::error!("an action that this transport does not know"),
        }
    }

    fn close(&mut self, code: VarInt, reason: &[u8]) {
        self.is_over = true;
        self.sent = self.quinn.stats().udp_tx.datagrams;
        self.quinn.close(code, reason);
    }
}

/// Without a session. With one, that closes it.
impl Drop for Streams {
    fn drop(&mut self) {
        if !self.is_over {
            self.close(to_var_int(SessionCloseErrorCode::NO_ERROR.0), b"");
        }
    }
}

fn peer(id: quinn::StreamId) -> StreamId {
    StreamId::Peer(VarInt::from(id).into_inner())
}

fn without_credit(stream_id: StreamId) {
    log::error!("the session opens {stream_id:?} without credit");
    debug_assert!(false, "a stream without credit");
}

fn to_var_int(code: u64) -> VarInt {
    VarInt::from_u64(code).unwrap_or(VarInt::MAX)
}
