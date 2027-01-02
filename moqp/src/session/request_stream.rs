//! The bidirectional stream of a request (6.4.2), as the transport sees it: what is under way in
//! each direction, whatever the messages mean.

use bytes::Bytes;

use super::context::Context;
use super::output::Output;
use crate::code::ResetStreamErrorCode;
use crate::codec::MoQControlCodec;
use crate::error::ParseError;
use crate::framer::RawFrame;
use crate::stats::Direction;
use crate::transport::{SendPriority, StreamId, TransportAction};

/// Bytes of messages that wait until we have answered what came before them, or until the
/// application has read it. Not even one large message has to fit: when they can be read, the
/// stream goes on.
pub(crate) const MAX_UNREAD_REQUEST_BYTES: usize = 16 << 10;

/// Bytes of our messages that the transport has not accepted. Above that, we send no update, and
/// read none that would need an answer.
pub(crate) const MAX_UNWRITTEN_REQUEST_BYTES: u64 = 256 << 10;

#[derive(Debug)]
pub(super) struct RequestStream {
    place: Place,
    /// Bytes of our messages, and how many of them the transport has accepted.
    handed: u64,
    written: u64,
    /// Too many of them were waiting, and it is still more than half as many.
    is_behind: bool,
    /// Our half has ended, by FIN or by a reset.
    send_ended: bool,
    codec: MoQControlCodec,
    receiving: Receiving,
    /// Something is missing behind what the codec has, so nothing that comes later counts.
    is_cut: bool,
}

#[derive(Debug)]
enum Place {
    /// For credit, with these messages. `true`: a FIN is behind it.
    Waits(Vec<(Bytes, bool)>),
    Open(StreamId),
}

/// The half of the peer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Receiving {
    Open,
    /// We stopped reading it.
    Paused,
    /// By FIN or by a reset.
    Ended,
}

/// This stream has a FIN from us now, so somebody has to wait for its acknowledgement.
pub(super) type Finished = Option<StreamId>;

impl RequestStream {
    fn at(place: Place) -> Self {
        Self {
            place,
            handed: 0,
            written: 0,
            is_behind: false,
            send_ended: false,
            codec: MoQControlCodec::new(),
            receiving: Receiving::Open,
            is_cut: false,
        }
    }

    /// For a request of ours. It waits for credit.
    pub(super) fn waiting() -> Self {
        Self::at(Place::Waits(Vec::new()))
    }

    /// The peer has opened it.
    pub(super) fn of_peer(stream_id: StreamId) -> Self {
        Self::at(Place::Open(stream_id))
    }

    /// `None`: it waits for credit.
    pub(super) fn stream_id(&self) -> Option<StreamId> {
        match self.place {
            Place::Waits(_) => None,
            Place::Open(stream_id) => Some(stream_id),
        }
    }

    // --- Our half

    pub(super) fn has_send_ended(&self) -> bool {
        self.send_ended
    }

    /// There is credit for it. Sends what has waited.
    #[must_use]
    pub(super) fn open(
        &mut self,
        context: &Context,
        output: &mut Output,
        stream_id: StreamId,
    ) -> Finished {
        let waiting = std::mem::replace(&mut self.place, Place::Open(stream_id));
        let create = TransportAction::CreateBidiStream {
            stream_id,
            priority: SendPriority::Request,
        };
        output.act(context, create);
        let mut finished = None;
        if let Place::Waits(messages) = waiting {
            for (message, fin) in messages {
                output.send_message(context, stream_id, message, fin);
                finished = fin.then_some(stream_id).or(finished);
            }
        }
        finished
    }

    /// Nothing happens if the peer has stopped listening, or if we have said the last of it.
    #[must_use]
    pub(super) fn send(
        &mut self,
        context: &Context,
        output: &mut Output,
        message: Bytes,
        fin: bool,
    ) -> Finished {
        if self.send_ended {
            return None;
        }
        self.send_ended = fin;
        self.handed += message.len() as u64;
        self.is_behind |= self.is_too_far_behind(context);
        match &mut self.place {
            Place::Waits(messages) => {
                messages.push((message, fin));
                None
            }
            Place::Open(stream_id) => {
                output.send_message(context, *stream_id, message, fin);
                fin.then_some(*stream_id)
            }
        }
    }

    /// We have nothing more to say.
    #[must_use]
    pub(super) fn finish(&mut self, context: &Context, output: &mut Output) -> Finished {
        let stream_id = self.stream_id().filter(|_| !self.send_ended)?;
        self.send_ended = true;
        let fin = TransportAction::WriteStreamData {
            stream_id,
            data: Bytes::new(),
            fin: true,
        };
        output.act(context, fin);
        Some(stream_id)
    }

    /// The peer does not listen any more, or the request ends without a message.
    pub(super) fn reset(
        &mut self,
        context: &Context,
        output: &mut Output,
        code: ResetStreamErrorCode,
    ) {
        if let Some(stream_id) = self.stream_id()
            && !std::mem::replace(&mut self.send_ended, true)
        {
            output.act(context, TransportAction::ResetStream { stream_id, code });
            // The transport throws the rest away.
            self.handed = self.written;
            self.is_behind = false;
        }
    }

    pub(super) fn on_written(&mut self, context: &Context, total: u64) {
        self.written = self.written.max(total);
        self.is_behind &= self.unwritten() > context.max_unwritten_request_bytes() / 2;
    }

    /// Bytes that the transport has not accepted.
    pub(super) fn unwritten(&self) -> u64 {
        self.handed.saturating_sub(self.written)
    }

    /// The peer does not read what we send, so we should not make it more. Ends when half of it
    /// is written.
    pub(super) fn is_behind(&self) -> bool {
        self.is_behind
    }

    /// More waits than may.
    pub(super) fn is_too_far_behind(&self, context: &Context) -> bool {
        self.unwritten() > context.max_unwritten_request_bytes()
    }

    /// Whether a message may wait too, which we could do without.
    pub(super) fn has_room_for(&self, context: &Context, message: &Bytes) -> bool {
        self.unwritten() + message.len() as u64 <= context.max_unwritten_request_bytes()
    }

    #[cfg(test)]
    pub(super) fn check(&self, context: &Context, is_waiting: bool) {
        self.codec.check(is_waiting);
        let max = context.max_unwritten_request_bytes();
        // In between, it depends on what was before.
        let least = if self.is_behind { max / 2 + 1 } else { 0 };
        let most = if self.is_behind { u64::MAX } else { max };
        assert!((least..=most).contains(&self.unwritten()), "{self:?}");
    }

    // --- The half of the peer

    /// Keeps nothing of a stream that we have stopped reading, and nothing behind that. This only
    /// happens when the connection has ended: the transport hands over what it has, and the peer
    /// cannot be held back. Returns whether `fin` counts.
    #[must_use]
    pub(super) fn push(&mut self, data: Bytes, fin: bool) -> bool {
        self.is_cut |= self.receiving == Receiving::Paused && !data.is_empty();
        if !self.is_cut {
            self.codec.push(data);
        }
        fin && !self.is_cut
    }

    /// The same for one that somebody else has stopped reading.
    pub(super) fn cut(&mut self) {
        self.is_cut = true;
    }

    pub(super) fn on_receive_ended(&mut self) {
        self.receiving = Receiving::Ended;
    }

    pub(super) fn has_receive_ended(&self) -> bool {
        self.receiving == Receiving::Ended
    }

    /// Nobody reads the next message for now.
    pub(super) fn compact(&mut self) {
        self.codec.compact();
    }

    /// Bytes that are no message yet, or that nobody has read.
    pub(super) fn buffered(&self) -> usize {
        self.codec.buffered()
    }

    pub(super) fn poll_frame(
        &mut self,
        context: &Context,
        output: &mut Output,
    ) -> Result<Option<RawFrame>, ParseError> {
        let Some((raw, message)) = self.codec.poll_raw_frame()? else {
            return Ok(None);
        };
        if let Some(stream_id) = self.stream_id() {
            output.emit_frame(context, Direction::Received, stream_id, &message);
        }
        Ok(Some(raw))
    }

    /// Stops reading if too much waits, and goes on when the messages may be read.
    pub(super) fn limit(&mut self, context: &Context, output: &mut Output, may_read: bool) {
        if !may_read {
            self.codec.compact();
        }
        let is_full = !may_read && self.codec.buffered() >= MAX_UNREAD_REQUEST_BYTES;
        match self.receiving {
            Receiving::Open if is_full => {
                self.receiving = Receiving::Paused;
                self.set_readable(context, output, false);
            }
            Receiving::Paused if may_read => {
                self.receiving = Receiving::Open;
                self.set_readable(context, output, true);
            }
            Receiving::Open | Receiving::Paused | Receiving::Ended => {}
        }
    }

    fn set_readable(&self, context: &Context, output: &mut Output, enabled: bool) {
        if let Some(stream_id) = self.stream_id() {
            let action = TransportAction::SetReadable { stream_id, enabled };
            output.act(context, action);
        }
    }

    // --- Both halves

    /// Ends without a message what has not ended.
    pub(super) fn abandon(
        &mut self,
        context: &Context,
        output: &mut Output,
        code: ResetStreamErrorCode,
    ) {
        self.reset(context, output, code);
        if let Some(stream_id) = self.stream_id()
            && !self.has_receive_ended()
        {
            output.act(context, TransportAction::StopSending { stream_id, code });
        }
    }

    /// The request is over. Nobody reads the rest, but it must not block the connection.
    pub(super) fn release(mut self, context: &Context, output: &mut Output) {
        self.limit(context, output, true);
    }
}
