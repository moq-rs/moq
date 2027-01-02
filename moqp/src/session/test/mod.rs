//! The parts of a session, each on its own. What they do together is in `crate::test`.

mod control_streams_test;
mod output_test;
mod peer_streams_test;
mod receive_streams_test;
mod request_stream_test;
mod requests_test;
mod send_streams_test;

use std::time::{Duration, Instant};

use super::Role;
use super::context::Context;
use super::output::Output;
use crate::settings::MoQSettings;
use crate::transport::{StreamId, TransportAction, TransportType};
use crate::{Event, Version};

const OURS: StreamId = StreamId::Local(0);
const THEIRS: StreamId = StreamId::Peer(0);

/// What every part needs. Anything that comes out is in here.
struct Host {
    context: Context,
    output: Output,
}

impl Host {
    fn new() -> Self {
        Self::with(MoQSettings::default())
    }

    fn with(settings: MoQSettings) -> Self {
        let transport = TransportType::Quic;
        let now = Instant::now();
        Self {
            context: Context::new(now, Version::Draft22, Role::Client, transport, settings),
            output: Output::default(),
        }
    }

    fn wait(&mut self, time: Duration) {
        self.context.advance(self.context.now() + time);
    }

    fn actions(&mut self) -> Vec<TransportAction> {
        let actions = std::iter::from_fn(|| self.output.poll_action());
        actions.map(|action| action.message).collect()
    }

    fn events(&mut self) -> Vec<Event> {
        let events = std::iter::from_fn(|| self.output.poll_event(false));
        events.map(|event| event.1.message).collect()
    }
}
