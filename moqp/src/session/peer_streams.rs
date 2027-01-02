//! Streams that the peer has opened and that no other part of the session has yet: what they are
//! for is not known, or has not been read.

use std::collections::{BTreeMap, HashMap};

use super::context::Context;
use super::output::Output;
use super::request_stream::{MAX_UNREAD_REQUEST_BYTES, RequestStream};
use crate::codec::{MoQControlCodec, MoQObjectStreamCodec};
use crate::transport::{StreamId, TransportAction};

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
    /// Streams that nobody reads yet, in their order, whoever has them. Before the setup is
    /// complete, those are request and data streams. After it, they are new requests, if the
    /// application is behind with its events.
    early: BTreeMap<u64, EarlyStream>,
    /// Their places there.
    early_places: HashMap<StreamId, u64>,
    next_place: u64,
    early_bytes: usize,
}

#[derive(Debug)]
pub(super) struct EarlyStream {
    stream_id: StreamId,
    /// It has messages, and not objects. Nobody needs more than a few of them in advance.
    is_request: bool,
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

    /// Those that we read. Only a host that is wrong says that the peer has opened one of ours.
    #[cfg(test)]
    pub(super) fn expected_requests(&self) -> impl Iterator<Item = StreamId> {
        let streams = self.streams.keys().copied();
        let streams = streams.filter(|stream_id| matches!(stream_id, StreamId::Peer(_)));
        streams.filter(|stream_id| self.is_request(*stream_id) && !self.is_early(*stream_id))
    }

    // --- Streams that nobody reads yet

    /// Before the setup is complete. `false`: there are too many.
    pub(super) fn add_early(
        &mut self,
        context: &Context,
        output: &mut Output,
        stream_id: StreamId,
        is_request: bool,
        bytes: usize,
        fin: bool,
    ) -> bool {
        if self.early.len() >= MAX_EARLY_STREAMS {
            return false;
        }
        self.push_early(context, output, stream_id, is_request, bytes, fin);
        true
    }

    /// A new request that the application has no room for. The transport says how many there can
    /// be.
    pub(super) fn hold_request(
        &mut self,
        context: &Context,
        output: &mut Output,
        stream_id: StreamId,
        fin: bool,
    ) {
        if let Some(PeerStream::Request(stream)) = self.streams.get_mut(&stream_id) {
            stream.compact();
            let bytes = stream.buffered();
            self.push_early(context, output, stream_id, true, bytes, fin);
        }
    }

    fn push_early(
        &mut self,
        context: &Context,
        output: &mut Output,
        stream_id: StreamId,
        is_request: bool,
        bytes: usize,
        fin: bool,
    ) {
        let early = EarlyStream {
            stream_id,
            is_request,
            bytes: 0,
            fin: false,
            paused: false,
        };
        self.early.insert(self.next_place, early);
        self.early_places.insert(stream_id, self.next_place);
        self.next_place += 1;
        self.on_early_data(context, output, stream_id, bytes, fin);
    }

    pub(super) fn is_early(&self, stream_id: StreamId) -> bool {
        self.early_places.contains_key(&stream_id)
    }

    /// Nobody reads it, and it has enough already.
    pub(super) fn is_paused(&self, stream_id: StreamId) -> bool {
        let place = self.early_places.get(&stream_id);
        let early = place.and_then(|place| self.early.get(place));
        early.is_some_and(|early| early.paused)
    }

    #[cfg(test)]
    pub(super) fn has_early(&self) -> bool {
        !self.early.is_empty()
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
        let place = self.early_places.get(&stream_id);
        let Some(early) = place.and_then(|place| self.early.get_mut(place)) else {
            return false;
        };
        early.bytes += bytes;
        early.fin |= fin;
        self.early_bytes += bytes;
        let limits = context.settings().buffering_thresholds;
        let mut max_bytes = limits.per_stream_receive;
        if early.is_request {
            max_bytes = max_bytes.min(MAX_UNREAD_REQUEST_BYTES);
        }
        let is_full = self.early_bytes >= limits.per_session_receive || early.bytes >= max_bytes;
        if is_full && !early.paused && !early.fin {
            early.paused = true;
            let enabled = false;
            output.act(context, TransportAction::SetReadable { stream_id, enabled });
        }
        true
    }

    /// It has ended, whoever has it.
    pub(super) fn remove_early(&mut self, stream_id: StreamId) {
        if let Some(place) = self.early_places.remove(&stream_id)
            && let Some(early) = self.early.remove(&place)
        {
            self.early_bytes -= early.bytes;
        }
    }

    /// The oldest of them can be read, after `EarlyStream::release`.
    pub(super) fn take_first_early(&mut self) -> Option<EarlyStream> {
        let (_, early) = self.early.pop_first()?;
        self.early_places.remove(&early.stream_id);
        self.early_bytes -= early.bytes;
        Some(early)
    }

    /// The setup is complete, so all of them can be read, after `EarlyStream::release`.
    pub(super) fn take_early(&mut self) -> Vec<EarlyStream> {
        std::iter::from_fn(|| self.take_first_early()).collect()
    }

    #[cfg(test)]
    /// `is_waiting`: nobody reads requests, because the setup is not complete, or the session is
    /// over.
    pub(super) fn check(&self, context: &Context, is_waiting: bool) {
        for (stream_id, stream) in &self.streams {
            match stream {
                PeerStream::Unknown(codec) => codec.check(false),
                PeerStream::Control(codec) => codec.check(false),
                PeerStream::Request(stream) => {
                    // Only a host that is wrong says that the peer has opened one of ours.
                    let is_ours = matches!(stream_id, StreamId::Local(_));
                    let is_waiting = is_waiting || is_ours || self.is_early(*stream_id);
                    stream.check(context, is_waiting);
                }
                PeerStream::Discard => {}
            }
        }
        let bytes = self.early.values().map(|early| early.bytes);
        assert_eq!(self.early_bytes, bytes.sum());
        let places = self.early.iter().map(|(place, it)| (it.stream_id, *place));
        assert_eq!(self.early_places, places.collect());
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
