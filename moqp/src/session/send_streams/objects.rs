//! What the application writes, from an object to the bytes that the transport gets.

use std::borrow::Cow;
use std::time::Instant;

use bytes::{Bytes, BytesMut};

use super::send_room::high_water;
use super::stream_publisher::{Flow, Unsent};
use super::{
    MAX_HEADER_BYTES, MAX_IN_TRANSPORT, NewObject, Next, SendRules, SendStreams, StreamName,
};
use crate::code::ResetStreamErrorCode;
use crate::codec::{EndOfRange, MoQObjectStreamWriter};
use crate::compat18::has_timeouts_per_subgroup;
use crate::filter::range_filters::DEFAULT_PUBLISHER_PRIORITY;
use crate::object::ObjectStatus;
use crate::session::api_error;
use crate::session::context::Context;
use crate::session::output::Output;
use crate::track::AbsoluteLocation;
use crate::transport::{FlowControlState, TransportAction};
use crate::{Error, MoQPublishError, RequestId};

/// How a subgroup goes out that has waited for an object that passes.
struct FilteredBegin {
    /// It has written the header and the object.
    writer: MoQObjectStreamWriter,
    encoded_header: Bytes,
    contains_last_in_group: bool,
}

impl SendStreams {
    /// `at`: when its object arrived. Must be followed by `write_unsent`.
    fn push_unsent(&mut self, output: &mut Output, name: StreamName, data: Bytes, at: Instant) {
        let len = data.len();
        if len > 0
            && let Some(stream) = self.get_mut(name)
        {
            stream.unsent.push_back(Unsent { data, at: Some(at) });
            stream.unsent_bytes += len;
            let (lane, rank) = (stream.lane(name.0, name.1), stream.rank);
            self.add_unsent(output, lane, rank, len);
        }
    }

    pub(in crate::session) fn begin_object(
        &mut self,
        context: &Context,
        output: &mut Output,
        name: StreamName,
        rules: SendRules<'_>,
        object: NewObject<'_>,
    ) -> Result<Next, Error> {
        let NewObject { header, length, at } = object;
        let stream = self.open_stream(name)?;
        if stream.missing_payload > 0 {
            return Err(api_error("the object before is not complete"));
        }
        if stream.is_last {
            let reason = "an object after the end of the group";
            return Err(MoQPublishError::MalformedTrack(reason).into());
        }
        let fetch = stream.fetch;
        let location = AbsoluteLocation::new(header.group, header.id);
        let mut header = Cow::Borrowed(header);
        match &fetch {
            None => rules.check_object(&header)?,
            Some(fetch) if fetch.range.is_some_and(|range| !range.contains(location)) => {
                return Err(api_error(
                    "the object is outside of what the subscriber wants",
                ));
            }
            Some(_) => {
                // Here, each object has a priority. Before FETCH_OK, only the application knows
                // that of the track.
                if header.priority.is_none() && rules.accepted {
                    let priority = rules.publisher.default_priority;
                    header.to_mut().priority = Some(priority.unwrap_or(DEFAULT_PUBLISHER_PRIORITY));
                }
            }
        }
        let header = &*header;
        let (passes, is_filtered) = rules.check_range_filters(stream, header);
        let version = context.version();
        let mut buf = BytesMut::new();
        let mut begin = None;
        if passes {
            let headers = if stream.not_begun.is_some() { 2 } else { 1 };
            let additional = headers * MAX_HEADER_BYTES + header.extensions.len();
            self.check_room(context, output, name, additional)?;
            let stream = self.open_stream(name)?;
            if let Some(subgroup) = stream.header_from_here(is_filtered) {
                let mut encoded_header = BytesMut::new();
                let mut writer =
                    MoQObjectStreamWriter::subgroup(&mut encoded_header, version, subgroup);
                writer.write_object(&mut buf, header, length)?;
                begin = Some(FilteredBegin {
                    writer,
                    encoded_header: encoded_header.freeze(),
                    contains_last_in_group: subgroup.options.contains_last_in_group,
                });
            } else {
                stream.writer.write_object(&mut buf, header, length)?;
            }
        }
        let has_begun = begin.is_some();
        if let Some(begin) = begin {
            self.begin_filtered(context, output, name, begin);
        }
        let stream = self.open_stream(name)?;
        stream.filtered_out = (!passes).then_some(location);
        stream.missing_payload = length;
        stream.is_last = header.status != ObjectStatus::Normal;
        let is_first = stream.object_at.replace(at).is_none();
        if is_first && stream.begins_with_first_object && has_timeouts_per_subgroup(version) {
            stream.timeouts.override_with(&header.extensions);
        }
        if fetch.is_some() {
            let new = (header.group, header.priority);
            let old = (stream.group, stream.publisher_priority);
            (stream.group, stream.publisher_priority) = new;
            if old != new {
                self.update_rank(context, output, name, rules, false);
            }
        } else if stream.subgroup.is_none() {
            stream.subgroup = Some(header.id);
            self.update_rank(context, output, name, rules, false);
        }
        if !passes {
            return Ok(Next::Nothing);
        }
        self.push_unsent(output, name, buf.freeze(), at);
        if !has_begun {
            return Ok(Next::Write);
        }
        self.wait_for_credit(name);
        Ok(Next::OpenAndWrite)
    }

    /// The first object passes. Must be followed by that object, and `wait_for_credit`.
    fn begin_filtered(
        &mut self,
        context: &Context,
        output: &mut Output,
        name: StreamName,
        begin: FilteredBegin,
    ) {
        let (lane, _) = self.lane_of(name);
        let Some(stream) = self.get_mut(name) else {
            return;
        };
        let len = begin.encoded_header.len();
        stream.not_begun = None;
        stream.writer = begin.writer;
        stream.contains_last_in_group = begin.contains_last_in_group;
        stream.unsent_bytes += len;
        stream.unsent.push_back(Unsent {
            data: begin.encoded_header,
            at: None,
        });
        let was_unblocked = stream.flow == Flow::Unblocked;
        stream.flow = Flow::WaitsForCredit;
        let rank = stream.rank;
        self.add_unsent(output, lane, rank, len);
        self.room.leave(lane, rank, name.1);
        if was_unblocked {
            output.emit_flow(context, name, FlowControlState::Blocked);
        }
    }

    pub(in crate::session) fn object_payload(
        &mut self,
        context: &Context,
        output: &mut Output,
        name: StreamName,
        payload: Bytes,
    ) -> Result<Option<RequestId>, Error> {
        let len = payload.len();
        let stream = self.open_stream(name)?;
        let (Some(missing), Some(at)) = (
            stream.missing_payload.checked_sub(len as u64),
            stream.object_at,
        ) else {
            return Err(api_error("more payload than the object has"));
        };
        if stream.filtered_out.is_some() {
            stream.missing_payload = missing;
            return Ok(None);
        }
        self.check_room(context, output, name, len)?;
        self.open_stream(name)?.missing_payload = missing;
        self.push_unsent(output, name, payload, at);
        Ok(self.write_unsent(context, output, name))
    }

    /// Objects up to `end` are missing.
    pub(in crate::session) fn end_of_range(
        &mut self,
        context: &Context,
        output: &mut Output,
        name: StreamName,
        kind: EndOfRange,
        end: AbsoluteLocation,
    ) -> Result<Option<RequestId>, Error> {
        let stream = self.open_stream(name)?;
        if stream.missing_payload > 0 {
            return Err(api_error("the object before is not complete"));
        }
        let Some(fetch) = &stream.fetch else {
            return Err(api_error("this item is only for a FETCH or a fill"));
        };
        if fetch.range.is_some_and(|range| !range.contains(end)) {
            return Err(api_error("the end is outside of what the subscriber wants"));
        }
        self.check_room(context, output, name, 2 * MAX_HEADER_BYTES)?;
        let mut buf = BytesMut::new();
        let stream = self.open_stream(name)?;
        let mut writer = stream.writer;
        if let Some(filtered_out) = stream.filtered_out
            && kind != EndOfRange::Unknown
        {
            // The range begins behind the last object that the subscriber gets. But the filters
            // have left out some after that, and those exist.
            writer.write_end_of_range(&mut buf, EndOfRange::Unknown, filtered_out)?;
        }
        writer.write_end_of_range(&mut buf, kind, end)?;
        stream.writer = writer;
        stream.filtered_out = None;
        self.push_unsent(output, name, buf.freeze(), context.now());
        Ok(self.write_unsent(context, output, name))
    }

    /// The application knows that no more objects will come, but may not have
    /// given us all of them.
    pub(in crate::session) fn subgroup_complete(
        &mut self,
        context: &Context,
        output: &mut Output,
        name: StreamName,
        at: Instant,
    ) -> Result<Option<RequestId>, Error> {
        let stream = self.open_stream(name)?;
        if stream.fetch.is_some() {
            return Err(api_error("only a subgroup can be complete"));
        }
        stream.complete_at.get_or_insert(at);
        Ok(self.write_unsent(context, output, name))
    }

    /// The application has written all.
    pub(in crate::session) fn end_of_stream(
        &mut self,
        context: &Context,
        output: &mut Output,
        name: StreamName,
        of_fetch: bool,
    ) -> Result<Option<RequestId>, Error> {
        let stream = self.open_stream(name)?;
        if stream.fetch.is_some() != of_fetch {
            return Err(api_error("this item ends the other kind of stream"));
        }
        if stream.missing_payload > 0 {
            return Err(api_error("the last object is not complete"));
        }
        // Either nobody has heard of the stream, or its header has promised the last object of
        // the group, and the filters that have come since have left that one out. With a FIN, the
        // subscriber would take another one for the last (11.3.1).
        let is_cut_off = stream.contains_last_in_group && stream.filtered_out.is_some();
        if stream.not_begun.is_some() || is_cut_off {
            self.reset_stream(context, output, name, ResetStreamErrorCode::CANCELLED);
            self.update_room(context, output);
            return Ok(Some(name.0));
        }
        stream.fin = true;
        stream.complete_at.get_or_insert(context.now());
        Ok(self.write_unsent(context, output, name))
    }

    /// As much as the transport can take. Also ends the stream, if the
    /// application has, and takes care of timeouts and flow control.
    #[must_use]
    pub(in crate::session) fn write_unsent(
        &mut self,
        context: &Context,
        output: &mut Output,
        name: StreamName,
    ) -> Option<RequestId> {
        let limit = context.settings().buffering_thresholds.per_stream_send;
        let limit = high_water(limit).min(MAX_IN_TRANSPORT);
        loop {
            // Each object is checked before it goes to the transport.
            let ended = self.check_deadline(context, output, name);
            if ended.is_some() {
                return ended;
            }
            let stream = self.get_mut(name)?;
            let Some(stream_id) = stream.stream_id else {
                break;
            };
            let room = limit.saturating_sub(stream.in_transport());
            let Some(next) = stream.unsent.front_mut() else {
                if stream.fin && stream.fetch.is_none_or(|fetch| fetch.reset.is_none()) {
                    self.finish_stream(context, output, name, stream_id);
                    return Some(name.0);
                }
                break;
            };
            if room == 0 {
                break;
            }
            let data = next.data.split_to(room.min(next.data.len()));
            if next.data.is_empty() {
                stream.unsent.pop_front();
            }
            stream.unsent_bytes -= data.len();
            stream.handed += data.len() as u64;
            let write = TransportAction::WriteStreamData {
                stream_id,
                data,
                fin: false,
            };
            output.act(context, write);
        }
        self.update_flow_control(context, output, name);
        None
    }
}
