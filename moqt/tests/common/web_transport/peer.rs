//! The other side of a test, when it is one without our HTTP/3 and WebTransport: the bare
//! streams of QUIC. It works on every `QuicTransport`.

use std::collections::{BTreeMap, VecDeque};
use std::future::poll_fn;
use std::sync::{Arc, Mutex, MutexGuard};
use std::task::{Context, Poll, Waker};

use bytes::Bytes;
use moqt::proto::Timed;
use moqt::proto::code::{ResetStreamErrorCode, SessionCloseErrorCode};
use moqt::proto::transport::{SendPriority, StreamId, TransportAction, TransportInput};
use moqt::{Connection, Runtime};

use crate::common::runtime::TestRuntime;

/// A connection that a task keeps going, as a library for QUIC would. If this is dropped, the
/// connection ends.
pub struct Peer(Arc<Mutex<State>>);

#[derive(Default)]
struct State {
    actions: VecDeque<TransportAction>,
    next_stream: u64,
    is_connected: bool,
    /// Those that the other side has opened and nobody has accepted yet.
    uni_streams: VecDeque<StreamId>,
    bidi_streams: VecDeque<StreamId>,
    received: BTreeMap<StreamId, Vec<u8>>,
    /// The code inside is that of the application, if it has closed the connection.
    end: Option<Option<SessionCloseErrorCode>>,
    is_dropped: bool,
    driver: Option<Waker>,
    /// Of whoever waits for something. In these tests that is one task.
    waiting: Option<Waker>,
}

impl State {
    fn handle_input(&mut self, input: TransportInput) {
        match input {
            TransportInput::NewUniStream { stream_id } => self.uni_streams.push_back(stream_id),
            TransportInput::NewBidiStream { stream_id } => self.bidi_streams.push_back(stream_id),
            TransportInput::StreamData {
                stream_id, data, ..
            } => self.received.entry(stream_id).or_default().extend(data),
            TransportInput::SessionEnd { code } => self.end = Some(code),
            _ => {}
        }
    }

    fn wake(&mut self) {
        if let Some(waker) = self.waiting.take() {
            waker.wake();
        }
    }
}

fn poll_driver(
    state: &Mutex<State>,
    connection: &mut dyn Connection,
    runtime: &TestRuntime,
    cx: &mut Context<'_>,
) -> Poll<()> {
    let mut state = state.lock().unwrap();
    if state.is_dropped {
        return Poll::Ready(());
    }
    state.driver = Some(cx.waker().clone());
    if !state.is_connected {
        std::task::ready!(connection.poll_connected(cx)).unwrap();
        state.is_connected = true;
        state.wake();
    }
    while state.end.is_none() {
        while let Some(action) = state.actions.pop_front() {
            connection.handle_write(Timed::new(runtime.now(), action));
        }
        let input = std::task::ready!(connection.poll_read(cx));
        state.handle_input(input.message);
        state.wake();
    }
    connection.poll_closed(cx)
}

impl Peer {
    /// Waits for the handshake.
    pub async fn new(runtime: &TestRuntime, mut connection: impl Connection) -> Self {
        let state = Arc::new(Mutex::new(State::default()));
        let (same, clock) = (state.clone(), runtime.clone());
        runtime.spawn(Box::pin(async move {
            poll_fn(|cx| poll_driver(&same, &mut connection, &clock, cx)).await;
        }));
        let this = Self(state);
        this.wait(|state| state.is_connected.then_some(())).await;
        this
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.0.lock().unwrap()
    }

    async fn wait<T>(&self, mut ready: impl FnMut(&mut State) -> Option<T>) -> T {
        poll_fn(|cx| {
            let mut state = self.lock();
            if let Some(value) = ready(&mut state) {
                return Poll::Ready(value);
            }
            state.waiting = Some(cx.waker().clone());
            Poll::Pending
        })
        .await
    }

    fn act(&self, action: TransportAction) {
        let mut state = self.lock();
        state.actions.push_back(action);
        if let Some(waker) = state.driver.take() {
            waker.wake();
        }
    }

    fn next_stream(&self) -> StreamId {
        let mut state = self.lock();
        state.next_stream += 1;
        StreamId::Local(state.next_stream)
    }

    pub fn open_uni(&self) -> StreamId {
        let stream_id = self.next_stream();
        self.act(TransportAction::CreateUniStream {
            stream_id,
            priority: SendPriority::Control,
        });
        stream_id
    }

    pub fn open_bidi(&self) -> StreamId {
        let stream_id = self.next_stream();
        self.act(TransportAction::CreateBidiStream {
            stream_id,
            priority: SendPriority::Control,
        });
        stream_id
    }

    pub fn write(&self, stream_id: StreamId, data: &[u8]) {
        self.act(TransportAction::WriteStreamData {
            stream_id,
            data: Bytes::copy_from_slice(data),
            fin: false,
        });
    }

    pub fn finish(&self, stream_id: StreamId) {
        self.act(TransportAction::WriteStreamData {
            stream_id,
            data: Bytes::new(),
            fin: true,
        });
    }

    pub fn reset(&self, stream_id: StreamId, code: u64) {
        let code = ResetStreamErrorCode::new(code);
        self.act(TransportAction::ResetStream { stream_id, code });
    }

    pub fn stop(&self, stream_id: StreamId, code: u64) {
        let code = ResetStreamErrorCode::new(code);
        self.act(TransportAction::StopSending { stream_id, code });
    }

    pub async fn accept_uni(&self) -> StreamId {
        self.wait(|state| state.uni_streams.pop_front()).await
    }

    pub async fn accept_bidi(&self) -> StreamId {
        self.wait(|state| state.bidi_streams.pop_front()).await
    }

    /// All that is there, and at least one byte.
    pub async fn read(&self, stream_id: StreamId) -> Vec<u8> {
        self.wait(|state| {
            let received = state.received.get_mut(&stream_id)?;
            (!received.is_empty()).then(|| std::mem::take(received))
        })
        .await
    }

    /// Returns the code of the application on the other side. `None`: it was not the one that
    /// closed the connection.
    pub async fn closed(&self) -> Option<u64> {
        self.wait(|state| state.end).await.map(|code| code.0)
    }
}

impl Drop for Peer {
    fn drop(&mut self) {
        let mut state = self.lock();
        state.is_dropped = true;
        if let Some(waker) = state.driver.take() {
            waker.wake();
        }
    }
}
