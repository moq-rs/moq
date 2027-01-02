//! What transports share whose library has async streams.

mod library;
mod signals;

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::ops::Bound;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll, Waker, ready};
use std::time::{Duration, Instant};

use bytes::{Buf, Bytes};
use moqp::Timed;
use moqp::code::{ResetStreamErrorCode, SessionCloseErrorCode};
use moqp::transport::{SendPriority, StreamId, TransportAction, TransportInput};

use super::send_queue::SendQueue;
use crate::{AsyncTimer, Runtime, TransportError};

pub(in crate::transport) use library::{
    End, Later, Library, Network, ReadError, ReceiveStream, SendEnd, SendStream,
};
use signals::{Signal, Signals, Wait};

/// At most this much is read or written at a time. Then it is the turn of
/// another stream.
const CHUNK: usize = 4 << 10;

/// Smaller pieces than this are joined with their neighbors.
///
/// `quinn` keeps a list of all pieces that the peer has not acknowledged, and goes through it from
/// the beginning for each piece that it sends. A FETCH of tiny objects had 50,000 of them, and the
/// connection was locked for 0.1 s at a time.
pub(crate) const SMALL: usize = 1 << 10;

/// Data that the library gets beyond its window. There has to be some, or it would think that
/// we have nothing to send. When it is used up, writing goes on after so much is free
/// again: many small writes are slow.
const AHEAD: u64 = 4 << 10;

/// Nobody tells us that a stream was reset whose data waits in the library. So we look this
/// often.
const CHECK: Duration = Duration::from_millis(100);

/// A library does not say when it has sent the end of a connection. So we look this often.
const LOOK: Duration = Duration::from_millis(1);

/// Copies only what is small: of two neighbors in the result, at least one is not.
pub(crate) fn join(pieces: Vec<Bytes>) -> Vec<Bytes> {
    let are_small = |a: &Bytes, b: &Bytes| a.len() < SMALL && b.len() < SMALL;
    if !pieces.windows(2).any(|pair| are_small(&pair[0], &pair[1])) {
        return pieces;
    }
    let groups = pieces.chunk_by(are_small);
    let joined = groups.map(|group| match group {
        [piece] => piece.clone(),
        _ => group.concat().into(),
    });
    joined.collect()
}

type BothHalves<L> = (<L as Library>::Send, <L as Library>::Receive);

/// Everything in a connection after its handshake.
///
/// A library sends in the order of a number for each stream, and that can only come close to
/// the order of MOQT. It also cannot take data back that has become too old. So it gets
/// only a little more than the network can take now. The rest waits here, where the most
/// important data can overtake it.
#[derive(Debug)]
pub(in crate::transport) struct Streams<L: Library> {
    runtime: Arc<dyn Runtime>,
    library: L,
    /// We have closed it, or the session knows that it has ended.
    is_over: bool,
    /// It has ended, but the session does not know yet: it gets the data first.
    end: Option<Option<SessionCloseErrorCode>>,
    error: Option<TransportError>,
    /// When `poll_told` looks again, and when it gives up.
    closing: Option<(Pin<Box<dyn AsyncTimer>>, Instant)>,

    inputs: VecDeque<TransportInput>,
    signals: Signals,
    lost: Wait<End>,
    new_uni: Wait<Option<L::Receive>>,
    new_bidi: Wait<Option<BothHalves<L>>>,
    datagram: Wait<Option<Bytes>>,
    /// No library says how many streams the peer allows. So one of each kind is always
    /// open already, and the session is told that it may open one more.
    open_uni: Wait<Option<L::Send>>,
    open_bidi: Wait<Option<BothHalves<L>>>,
    next_uni: Option<L::Send>,
    next_bidi: Option<BothHalves<L>>,

    streams: HashMap<StreamId, Stream<L>>,
    readable: VecDeque<StreamId>,
    /// They have data that the session does not want now. Checked when the timer says so.
    paused: BTreeSet<StreamId>,
    timer: Option<Pin<Box<dyn AsyncTimer>>>,
    writable: SendQueue,
    /// When data was written last, by subscriber and publisher priority.
    written_at: BTreeMap<(u8, u8), Instant>,
    /// At the begin of `write`.
    now: Instant,
    /// The same.
    network: Network,
    /// What the library has.
    send_window: Option<u64>,
    max_datagram_size: Option<usize>,
}

/// `None`: there is no such direction, or it has ended.
#[derive(Debug)]
struct Stream<L: Library> {
    send: Option<SendHalf<L::Send>>,
    receive: Option<ReceiveHalf<L::Receive>>,
}

#[derive(Debug)]
struct SendHalf<S> {
    stream: S,
    waker: Waker,
    /// For `poll_end`. `None`: it was ready.
    end_waker: Option<Waker>,
    priority: SendPriority,
    /// What the library has.
    number: i32,
    /// Not written yet.
    buffer: VecDeque<Bytes>,
    fin: bool,
    /// The library will say when it can go on.
    is_blocked: bool,
    written: u64,
}

#[derive(Debug)]
struct ReceiveHalf<R> {
    stream: R,
    waker: Waker,
    /// The session wants to have the data.
    is_enabled: bool,
    /// In `readable`.
    is_queued: bool,
}

impl<S> SendHalf<S> {
    fn has_work(&self) -> bool {
        !self.is_blocked && (self.fin || !self.buffer.is_empty())
    }
}

impl<L: Library> Streams<L> {
    pub(in crate::transport) fn new(runtime: Arc<dyn Runtime>, library: L) -> Self {
        let signals = Signals::default();
        let mut lost = Wait::new(signals.waker(Signal::Lost));
        lost.set(library.closed());
        let mut this = Self {
            now: runtime.now(),
            runtime,
            is_over: false,
            end: None,
            error: None,
            closing: None,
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
            network: library.network(),
            send_window: None,
            max_datagram_size: None,
            library,
        };
        this.wait_for_uni();
        this.wait_for_bidi();
        this.wait_for_datagram();
        this.open_next_uni();
        this.open_next_bidi();
        // Each has to be polled once, so that the library knows of it.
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
    pub(in crate::transport) fn error(&self) -> Option<&TransportError> {
        self.error.as_ref()
    }

    pub(in crate::transport) fn library(&self) -> &L {
        &self.library
    }

    /// After `CloseSession`: ready when the peer has been told, or when it is too late.
    pub(in crate::transport) fn poll_told(&mut self, cx: &mut Context<'_>) -> Poll<()> {
        if self.error.is_some() {
            return Poll::Ready(());
        }
        let runtime = &self.runtime;
        let (timer, give_up) = self.closing.get_or_insert_with(|| {
            let now = runtime.now();
            let give_up = now + self.library.patience();
            (runtime.new_timer(now + LOOK), give_up)
        });
        loop {
            ready!(timer.as_mut().poll(cx));
            let now = runtime.now();
            if self.library.has_told() || now >= *give_up {
                return Poll::Ready(());
            }
            timer.as_mut().reset(now + LOOK);
        }
    }

    // --- What the library waits for

    fn wait_for_uni(&mut self) {
        self.new_uni.set(self.library.accept_uni());
    }

    fn wait_for_bidi(&mut self) {
        self.new_bidi.set(self.library.accept_bidi());
    }

    fn wait_for_datagram(&mut self) {
        self.datagram.set(self.library.read_datagram());
    }

    fn open_next_uni(&mut self) {
        self.open_uni.set(self.library.open_uni());
    }

    fn open_next_bidi(&mut self) {
        self.open_bidi.set(self.library.open_bidi());
    }

    fn handle_signals(&mut self, signals: &[Signal]) {
        for signal in signals {
            self.handle_signal(*signal);
        }
    }

    /// It changes when the path does, and nobody says so. Returns whether it has.
    fn check_datagram_size(&mut self) -> bool {
        let size = self.library.max_datagram_size();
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
                if let Some(Some(stream)) = self.open_uni.poll() {
                    self.next_uni = Some(stream);
                    let additional = 1;
                    let credit = TransportInput::UniStreamCredit { additional };
                    self.inputs.push_back(credit);
                }
            }
            Signal::OpenBidi => {
                if let Some(Some(halves)) = self.open_bidi.poll() {
                    self.next_bidi = Some(halves);
                    let additional = 1;
                    let credit = TransportInput::BidiStreamCredit { additional };
                    self.inputs.push_back(credit);
                }
            }
            Signal::NewUni => {
                while let Some(Some(receive)) = self.new_uni.poll() {
                    let stream_id = StreamId::Peer(receive.id());
                    self.add_stream(stream_id, None, Some(receive), SendPriority::Request);
                    self.inputs
                        .push_back(TransportInput::NewUniStream { stream_id });
                    self.begin_to_wait(stream_id);
                    self.wait_for_uni();
                }
            }
            Signal::NewBidi => {
                while let Some(Some((send, receive))) = self.new_bidi.poll() {
                    let stream_id = StreamId::Peer(receive.id());
                    let priority = SendPriority::Request;
                    self.add_stream(stream_id, Some(send), Some(receive), priority);
                    self.inputs
                        .push_back(TransportInput::NewBidiStream { stream_id });
                    self.begin_to_wait(stream_id);
                    self.wait_for_bidi();
                }
            }
            Signal::Datagram => {
                while let Some(Some(datagram)) = self.datagram.poll() {
                    self.inputs.push_back(TransportInput::Datagram(datagram));
                    self.wait_for_datagram();
                }
            }
            Signal::Lost => {
                if let Some(end) = self.lost.poll() {
                    self.on_lost(end);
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
        let Some(waker) = &send.end_waker else {
            return;
        };
        let end = send.stream.poll_end(&mut Context::from_waker(waker));
        let Poll::Ready(end) = end else {
            return;
        };
        send.end_waker = None;
        match end {
            SendEnd::Stopped(code) => {
                let code = ResetStreamErrorCode::new(code);
                self.inputs
                    .push_back(TransportInput::StopSending { stream_id, code });
            }
            SendEnd::Acknowledged => {
                self.end_send(stream_id);
                self.inputs
                    .push_back(TransportInput::Finished { stream_id });
            }
            SendEnd::Sent => {
                self.end_send(stream_id);
            }
            SendEnd::Lost => {} // See `on_lost`.
        }
    }

    /// The session gets what is here before it learns of this, also of streams that it has paused.
    fn on_lost(&mut self, end: End) {
        if self.is_over || self.end.is_some() {
            return;
        }
        log::debug!("the connection has ended: {}", end.error);
        self.error = Some(end.error);
        self.end = Some(end.code);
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

    fn send_half(&mut self, stream_id: StreamId) -> Option<&mut SendHalf<L::Send>> {
        self.streams.get_mut(&stream_id)?.send.as_mut()
    }

    fn receive_half(&mut self, stream_id: StreamId) -> Option<&mut ReceiveHalf<L::Receive>> {
        self.streams.get_mut(&stream_id)?.receive.as_mut()
    }

    fn add_stream(
        &mut self,
        stream_id: StreamId,
        send: Option<L::Send>,
        receive: Option<L::Receive>,
        priority: SendPriority,
    ) {
        let has_send = send.is_some();
        let send = send.map(|stream| SendHalf {
            stream,
            waker: self.signals.waker(Signal::Write(stream_id)),
            end_waker: Some(self.signals.waker(Signal::Stopped(stream_id))),
            priority,
            number: 0,
            buffer: VecDeque::new(),
            fin: false,
            is_blocked: false,
            written: 0,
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

    /// So that the library knows that we wait for news of it. These come after the news that
    /// there is a stream.
    fn begin_to_wait(&mut self, stream_id: StreamId) {
        self.on_stopped(stream_id);
        self.queue_read(stream_id);
    }

    fn end_send(&mut self, stream_id: StreamId) -> Option<SendHalf<L::Send>> {
        let send = self.streams.get_mut(&stream_id)?.send.take()?;
        self.writable.close(stream_id, &send.priority);
        self.forget_ended(stream_id);
        Some(send)
    }

    fn end_receive(&mut self, stream_id: StreamId) -> Option<ReceiveHalf<L::Receive>> {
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
        // Nobody can hold back the peer any more, and all that is left is here already.
        let is_lost = self.end.is_some();
        while let Some(stream_id) = self.readable.pop_front() {
            let Some(receive) = self.receive_half(stream_id) else {
                continue;
            };
            receive.is_queued = false;
            // The data can wait, but not the news that there will be no more. An empty read
            // finds that.
            let is_enabled = receive.is_enabled || is_lost;
            let max_length = if is_enabled { CHUNK } else { 0 };
            let mut cx = Context::from_waker(&receive.waker);
            let (data, fin) = match receive.stream.poll_read(&mut cx, max_length) {
                Poll::Pending => continue,
                Poll::Ready(Ok(Some(_))) if !is_enabled => {
                    self.paused.insert(stream_id);
                    continue;
                }
                Poll::Ready(Ok(Some(data))) => (data, false),
                Poll::Ready(Ok(None)) => (Bytes::new(), true),
                Poll::Ready(Err(ReadError::Reset(code))) => {
                    self.end_receive(stream_id);
                    let code = ResetStreamErrorCode::new(code);
                    return Some(TransportInput::ResetStream { stream_id, code });
                }
                Poll::Ready(Err(ReadError::Lost)) => continue,
                Poll::Ready(Err(ReadError::Other(error))) => {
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

    // --- Writing

    fn queue_write(&mut self, stream_id: StreamId) {
        if let Some(stream) = self.streams.get(&stream_id)
            && let Some(send) = &stream.send
            && send.has_work()
        {
            self.writable.push(stream_id, &send.priority);
        }
    }

    /// How much data the library may hold that is not acknowledged yet.
    ///
    /// Data that is more important than other data under way gets more room. The library
    /// sends it first, so it must not wait here until the other data is through. After a loss
    /// that would take long.
    fn window(network: &Network, is_urgent: bool) -> u64 {
        let window = network.window;
        // After a loss it also holds what has to be sent again. A larger window does
        // not use a link better, but data gets too old in it.
        let window = if network.is_slow_start {
            // The library sends again before this task runs. If it had nothing left then, it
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
        // Each call wakes a task of the library.
        if self.send_window != Some(window) {
            self.send_window = Some(window);
            self.library.set_send_window(window);
        }
    }

    /// Whether less important data may still be under way.
    fn is_urgent(&self, level: (u8, u8)) -> bool {
        let after = (Bound::Excluded(level), Bound::Unbounded);
        let mut less_important = self.written_at.range(after);
        less_important.any(|(_, at)| *at + 3 * self.network.rtt > self.now)
    }

    fn note_written(&mut self, level: (u8, u8)) {
        self.written_at.insert(level, self.now);
        if self.written_at.len() > 16 {
            let (now, recently) = (self.now, 3 * self.network.rtt);
            self.written_at.retain(|_, at| *at + recently > now);
        }
    }

    /// As much as the network can take, the most important first.
    fn write(&mut self) {
        if self.writable.first().is_none() {
            return;
        }
        self.now = self.runtime.now();
        self.network = self.library.network();
        while let Some(stream_id) = self.writable.first() {
            let Some(send) = self.send_half(stream_id) else {
                break;
            };
            let priority = send.priority;
            if send.buffer.is_empty() {
                // Only the end is missing.
                send.fin = false;
                send.stream.finish();
                self.writable.remove(stream_id, &priority);
            } else if self.write_chunk(stream_id, priority) && !self.inputs.is_empty() {
                // The session may have more of it. If the others went on alone, they would get
                // more than their share.
                return;
            }
        }
        // It tells which streams can go on. With more room than that, they would be woken
        // all the time, and could not write.
        self.set_send_window(Self::window(&self.network, false));
    }

    /// Returns whether the stream has nothing more to write, but has not ended.
    fn write_chunk(&mut self, stream_id: StreamId, priority: SendPriority) -> bool {
        let level = match priority {
            SendPriority::Data {
                subscriber,
                publisher,
                ..
            } => Some((subscriber, publisher)),
            _ => None,
        };
        self.set_send_window(match level {
            Some(level) => {
                let is_urgent = self.is_urgent(level);
                Self::window(&self.network, is_urgent).saturating_add(AHEAD)
            }
            // Control messages and requests are small and have no limit.
            None => u64::MAX,
        });
        let Some(send) = self.send_half(stream_id) else {
            return false;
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
        let mut chunks = join(chunks);
        let mut cx = Context::from_waker(&send.waker);
        let written = match send.stream.poll_write(&mut cx, &mut chunks) {
            Poll::Ready(Ok(written)) => written,
            Poll::Pending => {
                send.is_blocked = true;
                0
            }
            Poll::Ready(Err(end)) => {
                // The session will reset it, or the connection is lost.
                log::debug!("{stream_id:?} takes no data: {end:?}");
                send.buffer.clear();
                send.fin &= end == SendEnd::Lost;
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
        let is_dry = written > 0 && send.buffer.is_empty() && !send.fin;
        if !send.has_work() {
            self.writable.remove(stream_id, &priority);
        }
        if written > 0 {
            self.writable.on_written(&priority, written);
            if let Some(level) = level {
                self.note_written(level);
            }
            if priority != SendPriority::Control {
                self.inputs
                    .push_back(TransportInput::Written { stream_id, total });
            }
        }
        is_dry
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

    /// For what the library has already.
    fn number_streams(&mut self, priority: &SendPriority) {
        for (stream_id, number) in self.writable.numbers(priority) {
            if let Some(stream) = self.streams.get_mut(&stream_id)
                && let Some(send) = &mut stream.send
                && send.number != number
            {
                send.number = number;
                send.stream.set_priority(number);
            }
        }
    }

    // --- To and from the session

    pub(in crate::transport) fn poll_input(
        &mut self,
        cx: &mut Context<'_>,
    ) -> Poll<Timed<TransportInput>> {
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

    pub(in crate::transport) fn handle_action(&mut self, action: TransportAction) {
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
                    send.stream.reset(code.0);
                }
            }
            TransportAction::StopSending { stream_id, code } => {
                if let Some(mut receive) = self.end_receive(stream_id) {
                    receive.stream.stop(code.0);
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
                if let Err(error) = self.library.send_datagram(data) {
                    log::debug!("a datagram was not sent: {error}");
                }
            }
            TransportAction::CloseSession { code, reason } => {
                self.close(code, &reason);
            }
            _ => log::error!("an action that this transport does not know"),
        }
    }

    fn close(&mut self, code: SessionCloseErrorCode, reason: &str) {
        self.is_over = true;
        self.library.close(code, reason);
    }
}

/// Without a session. With one, that closes it.
impl<L: Library> Drop for Streams<L> {
    fn drop(&mut self) {
        if !self.is_over {
            self.close(SessionCloseErrorCode::NO_ERROR, "");
        }
    }
}

fn without_credit(stream_id: StreamId) {
    log::error!("the session opens {stream_id:?} without credit");
    debug_assert!(false, "a stream without credit");
}
