//! The two control streams (6.3): how far the setup is, and whether the session is ending.

use bytes::Bytes;

use super::context::Context;
use super::output::Output;
use crate::message::Setup;
use crate::transport::{SendPriority, StreamId, TransportAction};

#[derive(Debug)]
pub(super) struct ControlStreams {
    ours: OurStream,
    peer: PeerStream,
    peer_setup: Option<Setup>,
    ending: Ending,
    /// The peer wants no new requests.
    goaway_received: bool,
}

#[derive(Debug)]
enum OurStream {
    /// For credit, with our SETUP and maybe a GOAWAY.
    Waits(Vec<Bytes>),
    Open(StreamId),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PeerStream {
    Missing,
    Open,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Ending {
    No,
    /// The session ends with its last request.
    Draining,
    /// The same, and the peer knows.
    GoawaySent,
}

impl ControlStreams {
    pub(super) fn new(setup: Bytes) -> Self {
        Self {
            ours: OurStream::Waits(vec![setup]),
            peer: PeerStream::Missing,
            peer_setup: None,
            ending: Ending::No,
            goaway_received: false,
        }
    }

    // --- Our stream

    /// No other stream goes before it.
    pub(super) fn is_open(&self) -> bool {
        matches!(self.ours, OurStream::Open(_))
    }

    pub(super) fn is_ours(&self, stream_id: StreamId) -> bool {
        matches!(self.ours, OurStream::Open(ours) if ours == stream_id)
    }

    /// There is credit for it. Sends what has waited.
    pub(super) fn open(&mut self, context: &Context, output: &mut Output, stream_id: StreamId) {
        let waiting = std::mem::replace(&mut self.ours, OurStream::Open(stream_id));
        let create = TransportAction::CreateUniStream {
            stream_id,
            priority: SendPriority::Control,
        };
        output.act(context, create);
        if let OurStream::Waits(messages) = waiting {
            for message in messages {
                output.send_message(context, stream_id, message, false);
            }
        }
    }

    fn send(&mut self, context: &Context, output: &mut Output, message: Bytes) {
        match &mut self.ours {
            OurStream::Waits(messages) => messages.push(message),
            OurStream::Open(stream_id) => output.send_message(context, *stream_id, message, false),
        }
    }

    // --- That of the peer

    /// `false`: there is one already.
    pub(super) fn on_peer_stream(&mut self) -> bool {
        let is_first = self.peer == PeerStream::Missing;
        if is_first {
            self.peer = PeerStream::Open;
        }
        is_first
    }

    pub(super) fn has_peer_setup(&self) -> bool {
        self.peer_setup.is_some()
    }

    pub(super) fn peer_setup(&self) -> Option<&Setup> {
        self.peer_setup.as_ref()
    }

    pub(super) fn on_peer_setup(&mut self, setup: Setup) {
        self.peer_setup = Some(setup);
    }

    /// Both SETUPs are on their way or there.
    pub(super) fn is_setup_complete(&self) -> bool {
        self.has_peer_setup() && self.is_open()
    }

    // --- The end

    pub(super) fn is_draining(&self) -> bool {
        self.ending != Ending::No
    }

    pub(super) fn drain(&mut self) {
        if self.ending == Ending::No {
            self.ending = Ending::Draining;
        }
    }

    pub(super) fn has_sent_goaway(&self) -> bool {
        self.ending == Ending::GoawaySent
    }

    /// `message`: the GOAWAY. The session drains from now on.
    pub(super) fn send_goaway(&mut self, context: &Context, output: &mut Output, message: Bytes) {
        self.send(context, output, message);
        self.ending = Ending::GoawaySent;
    }

    pub(super) fn has_received_goaway(&self) -> bool {
        self.goaway_received
    }

    pub(super) fn on_goaway(&mut self) {
        self.goaway_received = true;
    }
}
