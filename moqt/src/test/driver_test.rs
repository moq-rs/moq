//! The driver on a connection that is only a script.

use std::collections::VecDeque;
use std::pin::pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::Instant;

use moqp::code::SessionCloseErrorCode;
use moqp::transport::{StreamId, TransportAction, TransportInput, TransportType};
use moqp::{Role, Timed, Version};

use super::mock_test::{MockRuntime, Wakes};
use crate::driver::{INPUTS, MoQDriver, ROUNDS};
use crate::session::Config;
use crate::session::state::{FrontEnd, Handle, MoQTSessionRef};
use crate::{Connected, Connection, TransportError};

#[derive(Debug, Default)]
struct Script {
    is_connected: bool,
    inputs: VecDeque<TransportInput>,
    /// There is always one more input.
    is_endless: bool,
    /// What the driver has done: how many inputs were read before each action.
    actions: Vec<(usize, TransportAction)>,
    read: usize,
}

#[derive(Debug)]
struct ScriptedConnection(Arc<Mutex<Script>>);

impl Connection for ScriptedConnection {
    fn poll_connected(&mut self, _: &mut Context<'_>) -> Poll<Result<Connected, TransportError>> {
        if !self.0.lock().unwrap().is_connected {
            return Poll::Pending;
        }
        let version = Some(Version::Draft22);
        Poll::Ready(Ok(Connected::new(version, TransportType::Quic, true)))
    }

    fn poll_read(&mut self, _: &mut Context<'_>) -> Poll<Timed<TransportInput>> {
        let mut script = self.0.lock().unwrap();
        let input = script.inputs.pop_front().or_else(|| {
            // One that changes nothing.
            let stream_id = StreamId::Local(1000);
            let nothing = TransportInput::Finished { stream_id };
            script.is_endless.then_some(nothing)
        });
        let Some(input) = input else {
            return Poll::Pending;
        };
        script.read += 1;
        Poll::Ready(Timed::new(Instant::now(), input))
    }

    fn handle_write(&mut self, action: Timed<TransportAction>) {
        let mut script = self.0.lock().unwrap();
        let read = script.read;
        script.actions.push((read, action.message));
    }

    fn poll_closed(&mut self, _: &mut Context<'_>) -> Poll<()> {
        Poll::Ready(())
    }

    fn error(&self) -> Option<TransportError> {
        None
    }
}

fn start(script: Script) -> (Arc<Mutex<Script>>, MoQDriver, Handle) {
    let script = Arc::new(Mutex::new(script));
    let inner = Arc::new(MoQTSessionRef::new(MockRuntime::new(), FrontEnd::handles()));
    let handle = Handle::new(inner.clone());
    let connection = Box::new(ScriptedConnection(script.clone()));
    let driver = MoQDriver::new(inner, connection, Role::Client, Config::default());
    (script, driver, handle)
}

/// The future of `connect` was dropped. The driver does not wait for the handshake.
#[test]
fn a_handshake_that_nobody_wants_any_more() {
    let (script, driver, handle) = start(Script::default());
    let (wakes, mut driver) = (Arc::new(Wakes::default()), pin!(driver));
    assert!(wakes.poll(driver.as_mut()).is_pending());
    drop(handle);
    assert!(wakes.take() > 0);
    assert!(wakes.poll(driver).is_ready());
    let close = TransportAction::CloseSession {
        code: SessionCloseErrorCode::NO_ERROR,
        reason: String::new(),
    };
    assert_eq!(script.lock().unwrap().actions, [(0, close)]);
}

#[test]
fn a_busy_connection_leaves_time_for_other_tasks() {
    let (script, driver, _handle) = start(Script {
        is_connected: true,
        is_endless: true,
        ..Script::default()
    });
    let (wakes, mut driver) = (Arc::new(Wakes::default()), pin!(driver));
    for _ in 0..3 {
        assert!(wakes.poll(driver.as_mut()).is_pending());
        assert!(wakes.take() > 0, "it has more to do");
        let read = std::mem::take(&mut script.lock().unwrap().read);
        assert!((1..=INPUTS * ROUNDS).contains(&read), "{read}");
    }
}

/// An action may say how the next input has to be.
#[test]
fn actions_go_out_before_the_next_input() {
    let additional = 10;
    let inputs = [
        TransportInput::UniStreamCredit { additional },
        TransportInput::BidiStreamCredit { additional },
    ];
    let (script, driver, _handle) = start(Script {
        is_connected: true,
        inputs: inputs.into(),
        ..Script::default()
    });
    assert!(Arc::new(Wakes::default()).poll(pin!(driver)).is_pending());
    let script = script.lock().unwrap();
    assert_eq!(script.read, 2);
    // The control stream, which waited for the first input.
    let create = &script.actions[0];
    assert!(
        matches!(create, (1, TransportAction::CreateUniStream { .. })),
        "{create:?}"
    );
}
