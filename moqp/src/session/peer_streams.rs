//! Streams that the peer has opened and that no other part of the session has yet: what they are
//! for is not known, or has not been read.

use std::collections::HashMap;

use super::context::Context;
use super::output::Output;
use super::request_stream::RequestStream;
use crate::codec::{MoQControlCodec, MoQObjectStreamCodec};
use crate::{StreamId, TransportAction};

/// Streams that wait for the end of the setup. moxygen has the same number.
pub(crate) const MAX_EARLY_STREAMS: usize = 100;

#[derive(Debug)]
pub(super) enum PeerStream {
    /// Unidirectional. What it is for has not arrived yet.
    Unknown(MoQObjectStreamCodec),
    Control(MoQControlCodec),
    /// Its request has not arrived yet, or waits for the end of the setup.
    Request(RequestStream),
    /// Padding, or a request that has ended. What still arrives is thrown away,
    /// but read, so that it does not use up the flow control.
    Discard,
}

#[derive(Debug, Default)]
pub(super) struct PeerStreams {
    streams: HashMap<StreamId, PeerStream>,
    /// Request and data streams that arrived before the setup was complete, in their order,
    /// whoever has them.
    early: Vec<EarlyStream>,
    early_bytes: usize,
}

#[derive(Debug)]
pub(super) struct EarlyStream {
    stream_id: StreamId,
    bytes: usize,
    fin: bool,
    /// We stopped reading it.
    paused: bool,
}

impl PeerStreams {
    pub(super) fn contains(&self, stream_id: StreamId) -> bool {
        self.streams.contains_key(&stream_id)
    }

    pub(super) fn insert(&mut self, stream_id: StreamId, stream: PeerStream) {
        self.streams.insert(stream_id, stream);
    }

    pub(super) fn get(&self, stream_id: StreamId) -> Option<&PeerStream> {
        self.streams.get(&stream_id)
    }

    pub(super) fn get_mut(&mut self, stream_id: StreamId) -> Option<&mut PeerStream> {
        self.streams.get_mut(&stream_id)
    }

    pub(super) fn remove(&mut self, stream_id: StreamId) -> Option<PeerStream> {
        self.streams.remove(&stream_id)
    }

    pub(super) fn is_request(&self, stream_id: StreamId) -> bool {
        matches!(self.get(stream_id), Some(PeerStream::Request(_)))
    }

    pub(super) fn has_requests(&self) -> bool {
        let is_request = |stream: &PeerStream| matches!(stream, PeerStream::Request(_));
        self.streams.values().any(is_request)
    }

    // --- Streams that arrive before the setup is complete

    /// Nobody reads it until `take_early`. `false`: there are too many.
    pub(super) fn add_early(
        &mut self,
        context: &Context,
        output: &mut Output,
        stream_id: StreamId,
        bytes: usize,
        fin: bool,
    ) -> bool {
        if self.early.len() >= MAX_EARLY_STREAMS {
            return false;
        }
        self.early.push(EarlyStream {
            stream_id,
            bytes: 0,
            fin: false,
            paused: false,
        });
        self.on_early_data(context, output, stream_id, bytes, fin);
        true
    }

    pub(super) fn is_early(&self, stream_id: StreamId) -> bool {
        self.early.iter().any(|early| early.stream_id == stream_id)
    }

    /// Stops reading a stream that holds too much, or that makes all of them
    /// hold too much. `false`: it is no early stream.
    pub(super) fn on_early_data(
        &mut self,
        context: &Context,
        output: &mut Output,
        stream_id: StreamId,
        bytes: usize,
        fin: bool,
    ) -> bool {
        let mut early = self.early.iter_mut();
        let Some(early) = early.find(|early| early.stream_id == stream_id) else {
            return false;
        };
        early.bytes += bytes;
        early.fin |= fin;
        self.early_bytes += bytes;
        let limits = context.settings().buffering_thresholds;
        let is_full = self.early_bytes >= limits.per_session_receive
            || early.bytes >= limits.per_stream_receive;
        if is_full && !early.paused && !early.fin {
            early.paused = true;
            let enabled = false;
            output.act(context, TransportAction::SetReadable { stream_id, enabled });
        }
        true
    }

    /// It has ended, whoever has it.
    pub(super) fn remove_early(&mut self, stream_id: StreamId) {
        let find = |early: &EarlyStream| early.stream_id == stream_id;
        if let Some(index) = self.early.iter().position(find) {
            self.early_bytes -= self.early.remove(index).bytes;
        }
    }

    /// The setup is complete, so all of them can be read, after `EarlyStream::release`.
    pub(super) fn take_early(&mut self) -> Vec<EarlyStream> {
        self.early_bytes = 0;
        std::mem::take(&mut self.early)
    }

    #[cfg(test)]
    pub(super) fn check(&self) {
        let bytes = self.early.iter().map(|early| early.bytes);
        assert_eq!(self.early_bytes, bytes.sum());
    }
}

impl EarlyStream {
    /// Returns the stream, and whether it has a FIN. Has to be called before the stream is read,
    /// because reading it may show that it has to wait again.
    pub(super) fn release(self, context: &Context, output: &mut Output) -> (StreamId, bool) {
        let stream_id = self.stream_id;
        if self.paused && !self.fin {
            let enabled = true;
            output.act(context, TransportAction::SetReadable { stream_id, enabled });
        }
        (stream_id, self.fin)
    }
}
