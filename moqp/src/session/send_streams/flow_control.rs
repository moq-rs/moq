//! Which stream the application may write to: [`SendRoom`](super::send_room::SendRoom) at work.

use super::send_room::{Level, fits, high_water, low_water};
use super::stream_publisher::Flow;
use super::{SendStreams, StreamName, to_send_priority};
use crate::object::DataStreamId;
use crate::session::context::Context;
use crate::session::output::Output;
use crate::transport::{FlowControlState, SendPriority};
use crate::uni_stream_queue::{Lane, StreamRank};
use crate::{Error, MoQPublishError};

impl SendStreams {
    /// Whether this many more bytes can wait. If not, nothing has changed, and
    /// the application may try again after the next `Unblocked`.
    pub(super) fn check_room(
        &mut self,
        context: &Context,
        output: &mut Output,
        name: StreamName,
        additional: usize,
    ) -> Result<(), Error> {
        let limits = context.settings().buffering_thresholds;
        let stream = self.get(name).ok_or(Error::UnknownId)?;
        let is_unblocked = stream.flow == Flow::Unblocked;
        if !fits(stream.buffered(), additional, limits.per_stream_send) {
            return Err(MoQPublishError::TooFarBehind.into());
        }
        if fits(self.unsent.total(), additional, limits.per_session_send) {
            return Ok(());
        }
        if is_unblocked {
            self.wait_for_room(context, output, name);
        }
        self.room.level = Level::Full;
        Err(MoQPublishError::TooFarBehind.into())
    }

    /// After anything that changes how much waits.
    pub(super) fn update_flow_control(
        &mut self,
        context: &Context,
        output: &mut Output,
        name: StreamName,
    ) {
        let limit = context.settings().buffering_thresholds.per_stream_send;
        // First, because the stream itself may be what fills the session.
        self.update_level(context, output);
        let (level, granted) = (self.room.level, self.room.granted);
        let Some(stream) = self.get_mut(name) else {
            return;
        };
        let (buffered, rank) = (stream.buffered(), stream.rank);
        let lane = stream.lane(name.0, name.1);
        let is_busy = stream.stream_id.is_some() && buffered > 0;
        let was_busy = std::mem::replace(&mut stream.is_busy, is_busy);
        if stream.fin {
            // The application does not write any more, so it needs no room.
            if stream.flow != Flow::WaitsForCredit {
                stream.flow = Flow::Blocked;
                self.room.leave(lane, rank, name.1);
            }
        } else if stream.flow == Flow::Unblocked && buffered >= high_water(limit) {
            stream.flow = Flow::Blocked;
            self.room.leave(lane, rank, name.1);
            output.emit_flow(context, name, FlowControlState::Blocked);
        } else if stream.flow == Flow::Unblocked && level != Level::Open {
            let (_, subscriber) = self.lane_of(name);
            let priority = to_send_priority(name.0, subscriber, rank);
            let may_use_reserve = self.may_use_reserve(context, lane, rank);
            let is_granted = granted == Some(name);
            if may_use_reserve
                && (is_granted || level == Level::Reserve && self.beats_granted(priority))
            {
                self.room.granted = Some(name);
            } else if level == Level::Reserve
                && self.unsent.of(lane) < self.share(context)
                && self.beats_shared(lane, rank, name.1)
            {
                self.room.shared.insert(lane, name.1);
            } else {
                self.wait_for_room(context, output, name);
            }
        } else if stream.flow == Flow::Blocked && buffered <= low_water(limit) {
            stream.flow = Flow::WaitsForRoom;
            let (lane, subscriber) = self.lane_of(name);
            self.room.wait(lane, subscriber, rank, name.1);
        }
        self.room.set_busy(lane, was_busy, is_busy);
        self.update_room(context, output);
    }

    /// An unblocked stream has to stop, because the session is full.
    pub(super) fn wait_for_room(
        &mut self,
        context: &Context,
        output: &mut Output,
        name: StreamName,
    ) {
        let (lane, subscriber) = self.lane_of(name);
        let Some(stream) = self.get_mut(name) else {
            return;
        };
        stream.flow = Flow::WaitsForRoom;
        let rank = stream.rank;
        self.room.leave(lane, rank, name.1);
        self.room.wait(lane, subscriber, rank, name.1);
        output.emit_flow(context, name, FlowControlState::Blocked);
    }

    /// How much more the whole session may have.
    pub(super) fn free(&self, context: &Context) -> usize {
        let limit = context.settings().buffering_thresholds.per_session_send;
        limit.saturating_sub(self.unsent.total())
    }

    /// A lane that has as much as is free gets nothing out of the reserve. Otherwise equal streams
    /// would take turns until nothing is left of it, and then nobody could go on. But what comes
    /// before the rest of its lane, like the newest group, must not wait for that rest.
    pub(super) fn may_use_reserve(&self, context: &Context, lane: Lane, rank: StreamRank) -> bool {
        let limit = if self.unsent.is_first(lane, rank) {
            self.free(context).saturating_mul(3)
        } else {
            self.free(context)
        };
        self.unsent.of(lane) < limit
    }

    /// What a lane may have while others fill the session. Otherwise one with a single stream,
    /// which has a limit of its own, would get less of the network than one with many. It
    /// becomes less when many lanes need it, and leaves something for the most important
    /// stream.
    pub(super) fn share(&self, context: &Context) -> usize {
        self.free(context) / 64
    }

    /// Whether a stream is the one that uses the share of its lane, or comes before it.
    pub(super) fn beats_shared(
        &self,
        lane: Lane,
        rank: StreamRank,
        data_stream_id: DataStreamId,
    ) -> bool {
        let Some(&shared) = self.room.shared.get(&lane) else {
            return true;
        };
        let stream = self.get((lane.0, shared));
        shared == data_stream_id || stream.is_none_or(|stream| rank < stream.rank)
    }

    /// Unblocks a stream of each lane that has little, although the session has much.
    pub(super) fn share_room(&mut self, context: &Context, output: &mut Output) {
        for lane in std::mem::take(&mut self.room.to_check) {
            if self.unsent.of(lane) <= self.share(context) / 2
                && let Some((rank, data_stream_id)) = self.room.waiting.first_of(lane)
                && self.beats_shared(lane, rank, data_stream_id)
                && self.room.waiting.pop_first_of(lane)
            {
                self.room.shared.insert(lane, data_stream_id);
                self.unblock(context, output, (lane.0, data_stream_id));
            }
        }
    }

    pub(super) fn unblock(&mut self, context: &Context, output: &mut Output, name: StreamName) {
        if let Some(stream) = self.get_mut(name) {
            stream.flow = Flow::Unblocked;
            output.emit_flow(context, name, FlowControlState::Unblocked);
        }
    }

    /// Whether a stream is more important than the one that has the rest of the
    /// room. If they are equal, it has to wait for its turn.
    pub(super) fn beats_granted(&self, priority: SendPriority) -> bool {
        let Some(name) = self.room.granted else {
            return true;
        };
        let (_, subscriber) = self.lane_of(name);
        let granted = self.get(name);
        granted.is_none_or(|granted| priority < to_send_priority(name.0, subscriber, granted.rank))
    }

    pub(super) fn update_level(&mut self, context: &Context, output: &mut Output) {
        let limit = context.settings().buffering_thresholds.per_session_send;
        let bytes = self.unsent.total();
        let before = self.room.level;
        let level = if bytes <= low_water(limit) {
            Level::Open
        } else if bytes < high_water(limit) {
            // It goes on when there is more room than this.
            match before {
                Level::Open => Level::Open,
                Level::Reserve | Level::Full => Level::Reserve,
            }
        } else if bytes >= limit || before == Level::Full {
            Level::Full
        } else {
            Level::Reserve
        };
        self.room.level = level;
        if (before == Level::Open) != (level == Level::Open) {
            output.emit_buffered(context);
        }
    }

    /// Unblocks those that there is room for.
    pub(in crate::session) fn update_room(&mut self, context: &Context, output: &mut Output) {
        self.update_level(context, output);
        if self.room.level == Level::Open {
            self.room.granted = None;
            self.room.shared.clear();
        }
        if self.room.waiting.is_empty() {
            return;
        }
        while let Some((subscriber, rank, request_id, data_stream_id)) = self.room.waiting.peek() {
            let priority = to_send_priority(request_id, subscriber, rank);
            let is_next = match self.room.level {
                Level::Open => true,
                Level::Reserve => {
                    let (lane, _) = self.lane_of((request_id, data_stream_id));
                    self.may_use_reserve(context, lane, rank) && self.beats_granted(priority)
                }
                Level::Full => false,
            };
            if !is_next {
                break;
            }
            let Some(next) = self.room.waiting.pop() else {
                break;
            };
            if self.room.level == Level::Reserve {
                self.room.granted = Some(next);
            }
            self.unblock(context, output, next);
        }
        match self.room.level {
            Level::Open => self.room.to_check.clear(),
            Level::Reserve => self.share_room(context, output),
            Level::Full => {}
        }
    }
}
