//! Streams with objects that the peer sends: what is on them, and who gets it.

use std::collections::VecDeque;
use std::time::Instant;

use bytes::Bytes;

use super::expected_fetch::{ExpectedFetch, FetchData, FetchKind};
use super::tracks::{Destination, ReceivedTrack};
use super::{Ended, MAX_HELD_STREAMS, ReceiveStreams};
use crate::RequestId;
use crate::code::ResetStreamErrorCode;
use crate::codec::{EndOfRange, MoQObjectStreamCodec, ObjectStreamItem};
use crate::compat18::object_starts_with_payload;
use crate::error::ParseError;
use crate::filter::{SubscribeRange, to_fetch_range};
use crate::framer::SubgroupHeader;
use crate::object::consumers::ITEM_BYTES;
use crate::object::{
    BeginSubgroupOptions, DataStreamId, ObjectHeader, SubgroupIdFormat, TrackItem,
};
use crate::session::context::Context;
use crate::session::output::Output;
use crate::stats::MoQStatsEvent;
use crate::timers::TimerId;
use crate::track::AbsoluteLocation;
use crate::transport::{StreamId, TransportAction};

/// What a data stream carries.
#[derive(Debug)]
pub(in crate::session) enum DataHeader {
    Subgroup(SubgroupHeader),
    /// A FETCH or a fill.
    Fetch(ExpectedFetch),
}

/// Objects that the peer sends.
#[derive(Debug)]
pub(super) struct DataStream {
    pub(super) codec: MoQObjectStreamCodec,
    pub(super) header: DataHeader,
    pub(super) data_stream_id: DataStreamId,
    /// We have looked up who wants it.
    pub(super) is_started: bool,
    /// Nobody can take the data yet, so a subgroup is in `held`, and a fill in `codec`.
    pub(super) is_held: bool,
    pub(super) held: VecDeque<(ObjectStreamItem, Instant)>,
    /// Bytes in `codec`, if they count in `bytes`.
    pub(super) unread: usize,
    /// The other bytes in `codec`: the beginning of an object.
    pub(super) undecoded: usize,
    /// Draft 18, for a fill: what is outside was not asked for.
    pub(super) takes: Option<SubscribeRange>,
    pub(super) end: Option<StreamEnd>,
    /// At draft 18: its payload has not begun.
    object: Option<(ObjectHeader, u64)>,
    /// An object was there.
    has_objects: bool,
    pub(super) receivers: Vec<Receiver>,
    /// Held, or not taken by the application yet.
    pub(super) bytes: usize,
    /// We stopped reading it.
    pub(super) paused: bool,
    /// Nobody takes the data now: it is in `unread_streams`.
    pub(super) unread_since: Option<Instant>,
}

/// A request that has seen the beginning of the stream.
#[derive(Debug)]
pub(super) struct Receiver {
    pub(super) request_id: RequestId,
    /// It gets the object that arrives now.
    pub(super) takes_object: bool,
}

#[derive(Debug, Clone, Copy)]
pub(super) enum StreamEnd {
    Fin,
    Reset(ResetStreamErrorCode),
}

pub(super) fn item_bytes(item: &ObjectStreamItem) -> usize {
    ITEM_BYTES
        + match item {
            ObjectStreamItem::Object { header, .. } => header.extensions.len(),
            ObjectStreamItem::Payload(payload) => payload.len(),
            _ => 0,
        }
}

impl DataStream {
    pub(super) fn new(
        codec: MoQObjectStreamCodec,
        header: DataHeader,
        data_stream_id: DataStreamId,
    ) -> Self {
        Self {
            codec,
            header,
            data_stream_id,
            is_started: false,
            is_held: false,
            held: VecDeque::new(),
            unread: 0,
            undecoded: 0,
            takes: None,
            end: None,
            object: None,
            has_objects: false,
            receivers: Vec::new(),
            bytes: 0,
            paused: false,
            unread_since: None,
        }
    }

    /// Bytes that are still here, and not on their way to the application.
    #[cfg(test)]
    pub(super) fn waiting(&self) -> usize {
        let held = self.held.iter().map(|(item, _)| item_bytes(item));
        self.unread + held.sum::<usize>()
    }

    pub(super) fn alias(&self) -> Option<u64> {
        match &self.header {
            DataHeader::Subgroup(header) => Some(header.track_alias),
            DataHeader::Fetch(_) => None,
        }
    }

    pub(super) fn fetch(&self) -> Option<ExpectedFetch> {
        match &self.header {
            DataHeader::Subgroup(_) => None,
            DataHeader::Fetch(expected) => Some(*expected),
        }
    }
}

impl ReceiveStreams {
    /// A stream whose header has come. `read` has to follow.
    pub(in crate::session) fn add_stream(
        &mut self,
        stream_id: StreamId,
        codec: MoQObjectStreamCodec,
        header: DataHeader,
    ) {
        let data_stream_id = self.next_data_stream_id();
        let mut stream = Box::new(DataStream::new(codec, header, data_stream_id));
        // It may have to wait for the end of the setup.
        stream.codec.compact();
        self.streams.insert(stream_id, stream);
    }

    pub(super) fn next_data_stream_id(&mut self) -> DataStreamId {
        let data_stream_id = DataStreamId::new(self.next_data_stream_id);
        self.next_data_stream_id += 1;
        data_stream_id
    }

    pub(in crate::session) fn contains(&self, stream_id: StreamId) -> bool {
        self.streams.contains_key(&stream_id)
    }

    /// What comes on other streams is thrown away. `read` has to follow.
    pub(in crate::session) fn push(&mut self, context: &Context, stream_id: StreamId, data: Bytes) {
        if let Some(stream) = self.streams.get_mut(&stream_id) {
            stream.codec.push(data);
            self.on_data(context);
        }
    }

    /// New bytes are in the codec.
    pub(in crate::session) fn read(
        &mut self,
        context: &Context,
        output: &mut Output,
        stream_id: StreamId,
        fin: bool,
    ) -> Result<Vec<Ended>, ParseError> {
        let Some(mut stream) = self.streams.remove(&stream_id) else {
            return Ok(Vec::new());
        };
        if !stream.is_started && !self.start_data_stream(context, output, stream_id, &mut stream) {
            if !fin {
                let code = ResetStreamErrorCode::CANCELLED;
                output.act(context, TransportAction::StopSending { stream_id, code });
            }
            return Ok(Vec::new());
        }
        self.decode_data_stream(
            context,
            output,
            stream_id,
            stream,
            fin.then_some(StreamEnd::Fin),
        )
    }

    /// Takes one away that nobody has read.
    pub(in crate::session) fn remove_unread(&mut self, stream_id: StreamId) {
        self.streams.remove(&stream_id);
    }

    /// The stream is in no map.
    fn decode_data_stream(
        &mut self,
        context: &Context,
        output: &mut Output,
        stream_id: StreamId,
        mut stream: Box<DataStream>,
        end: Option<StreamEnd>,
    ) -> Result<Vec<Ended>, ParseError> {
        stream.end = stream.end.or(end);
        if stream.is_held && stream.fetch().is_some() {
            return Ok(self.put_back(context, output, stream_id, stream));
        }
        loop {
            match stream.codec.poll_item() {
                Ok(Some(item)) => {
                    self.on_stream_item(context, output, &mut stream, stream_id, item)
                }
                Ok(None) => break,
                Err(error) => {
                    self.streams.insert(stream_id, stream);
                    return Err(error);
                }
            }
        }
        if let Some(StreamEnd::Fin) = stream.end
            && let Err(error) = stream.codec.finish()
        {
            self.streams.insert(stream_id, stream);
            return Err(error);
        }
        Ok(self.put_back(context, output, stream_id, stream))
    }

    #[must_use]
    pub(in crate::session) fn on_reset(
        &mut self,
        context: &Context,
        output: &mut Output,
        stream_id: StreamId,
        code: ResetStreamErrorCode,
    ) -> Vec<Ended> {
        if let Some(mut stream) = self.streams.remove(&stream_id)
            && (stream.is_started
                || self.start_data_stream(context, output, stream_id, &mut stream))
        {
            stream.end = stream.end.or(Some(StreamEnd::Reset(code)));
            if stream.alias().is_some() {
                // Nobody will decode the rest. A fill that is held can still have whole objects.
                stream.codec.clear();
            }
            return self.put_back(context, output, stream_id, stream);
        }
        Vec::new()
    }

    fn put_back(
        &mut self,
        context: &Context,
        output: &mut Output,
        stream_id: StreamId,
        mut stream: Box<DataStream>,
    ) -> Vec<Ended> {
        let end = stream.end;
        if stream.is_held && stream.fetch().is_some() {
            self.hold_unread(output, &mut stream);
        }
        let undecoded = stream.codec.buffered() - stream.unread;
        self.set_undecoded(context, output, &mut stream, undecoded);
        if stream.is_held || end.is_none() {
            self.limit_data_stream(context, output, stream_id, &mut stream);
            self.streams.insert(stream_id, stream);
            // Maybe what it held was for nobody.
            self.resume_data_stream(context, output, stream_id);
            if self.held_streams.len() > MAX_HELD_STREAMS {
                return self.give_up_streams(context, output, &[self.held_streams[0]]);
            }
        } else if let Some(end) = end {
            self.set_undecoded(context, output, &mut stream, 0);
            return self.end_data_stream(context, output, stream_id, &stream, end);
        }
        Vec::new()
    }

    /// `false`: nobody wants it.
    fn start_data_stream(
        &mut self,
        context: &Context,
        output: &mut Output,
        stream_id: StreamId,
        stream: &mut DataStream,
    ) -> bool {
        stream.is_started = true;
        let alias = match &stream.header {
            DataHeader::Subgroup(header) => header.track_alias,
            DataHeader::Fetch(expected) => {
                let expected = *expected;
                return self.start_fetch_stream(context, output, stream_id, stream, expected);
            }
        };
        let destination = self.destination(context, alias);
        match destination {
            Destination::Discard => return false,
            Destination::Deliver => {}
            Destination::WaitForAnswer | Destination::WaitForAlias => {
                stream.is_held = true;
                self.held_streams.push(stream_id);
            }
        }
        for request_id in self.requests_of(Some(alias)) {
            self.count_stream(stream_id, request_id);
        }
        if destination == Destination::WaitForAlias {
            let timeout = context.settings().unknown_alias_timeout;
            output.arm(context, TimerId::UnknownAlias(stream_id), timeout);
        }
        if !stream.is_held {
            self.begin_unfiltered(context, output, stream, stream_id);
        }
        true
    }

    /// Without a filter, even an empty subgroup is of interest.
    fn begin_unfiltered(
        &mut self,
        context: &Context,
        output: &mut Output,
        stream: &mut DataStream,
        stream_id: StreamId,
    ) {
        for request_id in self.requests_of(stream.alias()) {
            if let Some(track) = self.tracks.get(&request_id)
                && track.is_accepted()
                && !track.has_to_filter()
                && !track.is_final
            {
                self.begin_receiver(context, output, stream, stream_id, request_id, None);
            }
        }
    }

    /// `subgroup`: its ID, if an object has told us.
    fn begin_receiver(
        &mut self,
        context: &Context,
        output: &mut Output,
        stream: &mut DataStream,
        stream_id: StreamId,
        request_id: RequestId,
        subgroup: Option<u64>,
    ) {
        // It may have joined the alias when the stream was open already.
        self.count_stream(stream_id, request_id);
        let DataHeader::Subgroup(header) = &stream.header else {
            return;
        };
        let group = header.group;
        let mut options: BeginSubgroupOptions = header.options;
        let mut format = header.subgroup;
        if stream.has_objects {
            // This subscription does not get the first object.
            options.begins_with_first_object = false;
            if let (SubgroupIdFormat::FirstObject, Some(subgroup)) = (format, subgroup) {
                format = SubgroupIdFormat::Present(subgroup);
            }
        }
        if let Some(track) = self.tracks.get(&request_id)
            && track.has_to_filter()
            && !track.takes_last_of(group)
        {
            options.contains_last_in_group = false; // Maybe, but not for this one.
        }
        let item = TrackItem::BeginSubgroup {
            data_stream_id: stream.data_stream_id,
            group,
            subgroup: format,
            priority: header.priority,
            options,
        };
        stream.receivers.push(Receiver {
            request_id,
            takes_object: false,
        });
        self.deliver(context, output, Some((stream_id, stream)), request_id, item);
        self.stats(
            context,
            output,
            request_id,
            MoQStatsEvent::SubscriptionStreamOpened {
                data_stream_id: stream.data_stream_id,
            },
        );
    }

    /// From the codec: adds the time.
    fn on_stream_item(
        &mut self,
        context: &Context,
        output: &mut Output,
        stream: &mut DataStream,
        stream_id: StreamId,
        item: ObjectStreamItem,
    ) {
        let now = context.now();
        match item {
            ObjectStreamItem::Object { header, length }
                if length > 0 && object_starts_with_payload(context.version()) =>
            {
                stream.object = Some((header, length));
            }
            item => {
                if let Some((header, length)) = stream.object.take() {
                    let object = ObjectStreamItem::Object { header, length };
                    self.hold_or_deliver(context, output, stream, stream_id, object, now);
                }
                self.hold_or_deliver(context, output, stream, stream_id, item, now);
            }
        }
    }

    fn hold_or_deliver(
        &mut self,
        context: &Context,
        output: &mut Output,
        stream: &mut DataStream,
        stream_id: StreamId,
        item: ObjectStreamItem,
        at: Instant,
    ) {
        if stream.is_held {
            let bytes = item_bytes(&item);
            stream.bytes += bytes;
            self.add_bytes(output, bytes);
            stream.held.push_back((item, at));
        } else {
            self.deliver_stream_item(context, output, stream, stream_id, item, at);
        }
    }

    fn deliver_stream_item(
        &mut self,
        context: &Context,
        output: &mut Output,
        stream: &mut DataStream,
        stream_id: StreamId,
        item: ObjectStreamItem,
        at: Instant,
    ) {
        if stream.fetch().is_some() {
            return self.deliver_fetch_item(context, output, stream, stream_id, item, at);
        }
        let data_stream_id = stream.data_stream_id;
        match item {
            ObjectStreamItem::Object { header, length } => {
                for request_id in self.requests_of(stream.alias()) {
                    let is_receiver = |r: &Receiver| r.request_id == request_id;
                    let has_begun = stream.receivers.iter().any(is_receiver);
                    let takes_object = self.tracks.get(&request_id).is_some_and(|track| {
                        track.takes(&header) && (has_begun || !track.is_final)
                    });
                    if takes_object && !has_begun {
                        self.begin_receiver(
                            context,
                            output,
                            stream,
                            stream_id,
                            request_id,
                            header.subgroup,
                        );
                    }
                    if let Some(receiver) = stream
                        .receivers
                        .iter_mut()
                        .find(|receiver| receiver.request_id == request_id)
                    {
                        receiver.takes_object = takes_object;
                    }
                    if takes_object {
                        let item = TrackItem::BeginObject {
                            data_stream_id,
                            header: header.clone(),
                            length,
                            at,
                        };
                        self.deliver(context, output, Some((stream_id, stream)), request_id, item);
                    }
                }
                stream.has_objects = true;
            }
            ObjectStreamItem::Payload(payload) => {
                for index in 0..stream.receivers.len() {
                    let receiver = &stream.receivers[index];
                    if receiver.takes_object {
                        let item = TrackItem::ObjectPayload {
                            data_stream_id,
                            payload: payload.clone(),
                        };
                        let request_id = receiver.request_id;
                        self.deliver(context, output, Some((stream_id, stream)), request_id, item);
                    }
                }
            }
            // The header is through, and the others are only in a FETCH.
            ObjectStreamItem::Header(_) | ObjectStreamItem::EndOfRange { .. } => {}
        }
    }

    /// The stream is in no map any more.
    fn end_data_stream(
        &mut self,
        context: &Context,
        output: &mut Output,
        stream_id: StreamId,
        stream: &DataStream,
        end: StreamEnd,
    ) -> Vec<Ended> {
        self.paused_streams.remove(&stream_id);
        self.set_unread(context, output, stream_id, stream.unread_since, None);
        let data_stream_id = stream.data_stream_id;
        let fetch = stream.fetch();
        for receiver in &stream.receivers {
            let item = match end {
                StreamEnd::Fin if fetch.is_some() => TrackItem::EndOfFetch { data_stream_id },
                StreamEnd::Fin => TrackItem::EndOfSubgroup { data_stream_id },
                StreamEnd::Reset(code) => TrackItem::Reset {
                    data_stream_id,
                    code,
                },
            };
            self.deliver(context, output, None, receiver.request_id, item);
            self.stats(
                context,
                output,
                receiver.request_id,
                match fetch {
                    Some(_) => MoQStatsEvent::FetchEnd,
                    None => MoQStatsEvent::SubscriptionStreamClosed { data_stream_id },
                },
            );
        }
        self.limit_ended_streams(context, output);
        if let Some(fetch) = fetch {
            if let Some(track) = self.tracks.get_mut(&fetch.receiver) {
                track.open_streams.remove(&stream_id);
            }
            return vec![match fetch.kind {
                FetchKind::Fetch => Ended::Fetch(fetch.owner),
                FetchKind::Fill { .. } => Ended::Fill {
                    fetch_id: fetch.owner,
                    subscription: fetch.receiver,
                },
            }];
        }
        let requests = self.requests_of(stream.alias());
        for request_id in &requests {
            if let Some(track) = self.tracks.get_mut(request_id) {
                track.open_streams.remove(&stream_id);
            }
        }
        requests.into_iter().map(Ended::Subscription).collect()
    }

    /// It does not wait any more.
    #[must_use]
    pub(in crate::session) fn release_stream(
        &mut self,
        context: &Context,
        output: &mut Output,
        stream_id: StreamId,
    ) -> Vec<Ended> {
        self.held_streams.retain(|held| *held != stream_id);
        let Some(mut stream) = self.streams.remove(&stream_id) else {
            return Vec::new();
        };
        stream.is_held = false;
        self.begin_unfiltered(context, output, &mut stream, stream_id);
        for (item, at) in std::mem::take(&mut stream.held) {
            let bytes = item_bytes(&item);
            stream.bytes -= bytes;
            self.remove_bytes(output, bytes);
            self.deliver_stream_item(context, output, &mut stream, stream_id, item, at);
        }
        self.put_back(context, output, stream_id, stream)
    }

    /// Nobody wants it any more.
    pub(in crate::session) fn stop_data_stream(
        &mut self,
        context: &Context,
        output: &mut Output,
        stream_id: StreamId,
        code: ResetStreamErrorCode,
    ) {
        self.held_streams.retain(|held| *held != stream_id);
        self.paused_streams.remove(&stream_id);
        output.cancel(TimerId::UnknownAlias(stream_id));
        let Some(mut stream) = self.streams.remove(&stream_id) else {
            return;
        };
        self.set_undecoded(context, output, &mut stream, 0);
        self.set_unread(context, output, stream_id, stream.unread_since, None);
        let held = stream.held.iter().map(|(item, _)| item_bytes(item));
        self.remove_bytes(output, held.sum::<usize>() + stream.unread);
        if stream.end.is_none() {
            output.act(context, TransportAction::StopSending { stream_id, code });
        }
    }

    /// At the end of the session.
    pub(super) fn drop_held_streams(&mut self, context: &Context, output: &mut Output) {
        for stream_id in self.held_streams.clone() {
            self.stop_data_stream(
                context,
                output,
                stream_id,
                ResetStreamErrorCode::SESSION_CLOSED,
            );
        }
    }

    // --- FETCHes and fills

    /// `false`: nobody wants it.
    fn start_fetch_stream(
        &mut self,
        context: &Context,
        output: &mut Output,
        stream_id: StreamId,
        stream: &mut DataStream,
        expected: ExpectedFetch,
    ) -> bool {
        let is_known = match expected.kind {
            FetchKind::Fill { .. } if !expected.is_fill_fetch() => {
                self.count_stream(stream_id, expected.receiver)
            }
            _ => match self.fetches.get_mut(&expected.owner) {
                Some(data @ FetchData::NotBegun) => {
                    *data = FetchData::Open(stream_id);
                    true
                }
                _ => false,
            },
        };
        if !is_known {
            return false;
        }
        if expected.is_fill_fetch()
            && let Some(track) = self.tracks.get_mut(&expected.receiver)
        {
            // PUBLISH_DONE of draft 18 does not count it.
            track.open_streams.insert(stream_id);
        }
        // The answer may say the group order of the track, and where a fill ends. A FETCH needs
        // none of that, and its publisher may send the answer last.
        let track = self.tracks.get(&expected.receiver);
        stream.is_held =
            expected.kind != FetchKind::Fetch && !track.is_some_and(ReceivedTrack::is_accepted);
        if !stream.is_held {
            self.begin_fetch_receiver(context, output, stream_id, stream, expected);
        }
        true
    }

    fn begin_fetch_receiver(
        &mut self,
        context: &Context,
        output: &mut Output,
        stream_id: StreamId,
        stream: &mut DataStream,
        expected: ExpectedFetch,
    ) {
        let mut group_order = expected.group_order;
        if let Some(track) = self.tracks.get(&expected.receiver) {
            let settings = &track.selection.settings;
            group_order = group_order
                .or(settings.group_order)
                .or(track.default_group_order);
            if expected.is_fill_fetch() {
                let filter = expected.filter.unwrap_or(settings.filter);
                let range = to_fetch_range(filter, track.selection.largest);
                // A joining FETCH begins with a whole group, a fill with an object.
                stream.takes = Some(range.unwrap_or(NOTHING));
            }
        }
        stream
            .codec
            .set_group_order(group_order.unwrap_or_default());
        let data_stream_id = stream.data_stream_id;
        stream.receivers.push(Receiver {
            request_id: expected.receiver,
            takes_object: false,
        });
        let item = match expected.kind {
            FetchKind::Fetch => TrackItem::BeginFetch { data_stream_id },
            FetchKind::Fill { update } => TrackItem::BeginFill {
                data_stream_id,
                update,
            },
        };
        self.deliver(
            context,
            output,
            Some((stream_id, stream)),
            expected.receiver,
            item,
        );
        self.stats(
            context,
            output,
            expected.receiver,
            MoQStatsEvent::FetchBegin,
        );
    }

    /// The bytes of a fill stay as they are until we know the group order.
    fn hold_unread(&mut self, output: &mut Output, stream: &mut DataStream) {
        stream.codec.compact();
        let unread = stream.codec.buffered();
        let new = unread - stream.unread;
        stream.unread = unread;
        stream.bytes += new;
        self.add_bytes(output, new);
    }

    /// What no limit counts, because only more data helps.
    fn set_undecoded(
        &mut self,
        context: &Context,
        output: &mut Output,
        stream: &mut DataStream,
        bytes: usize,
    ) {
        self.undecoded_bytes -= std::mem::replace(&mut stream.undecoded, bytes);
        self.undecoded_bytes += bytes;
        output.set_undecoded(self.undecoded_bytes);
        // All that we can do is to say so.
        let limit = context.settings().buffering_thresholds.per_session_receive;
        let has_changed = if self.is_full_of_undecoded {
            self.undecoded_bytes <= limit / 2
        } else {
            self.undecoded_bytes >= limit
        };
        if has_changed {
            self.is_full_of_undecoded = !self.is_full_of_undecoded;
            output.emit_buffered(context);
        }
    }

    /// Fills that wait until this subscription is accepted.
    pub(in crate::session) fn held_fills(&self, request_id: RequestId) -> Vec<StreamId> {
        let mut streams = self.open_streams(request_id);
        streams.retain(|stream_id| {
            let stream = self.streams.get(stream_id);
            stream.is_some_and(|stream| stream.is_held && stream.fetch().is_some())
        });
        streams
    }

    /// The subscription is accepted.
    pub(in crate::session) fn release_fill(
        &mut self,
        context: &Context,
        output: &mut Output,
        stream_id: StreamId,
    ) -> Result<Vec<Ended>, ParseError> {
        let Some(mut stream) = self.streams.remove(&stream_id) else {
            return Ok(Vec::new());
        };
        stream.is_held = false;
        let unread = std::mem::take(&mut stream.unread);
        stream.bytes -= unread;
        self.remove_bytes(output, unread);
        if let Some(expected) = stream.fetch() {
            self.begin_fetch_receiver(context, output, stream_id, &mut stream, expected);
        }
        self.decode_data_stream(context, output, stream_id, stream, None)
    }

    fn deliver_fetch_item(
        &mut self,
        context: &Context,
        output: &mut Output,
        stream: &mut DataStream,
        stream_id: StreamId,
        item: ObjectStreamItem,
        at: Instant,
    ) {
        let data_stream_id = stream.data_stream_id;
        let takes = stream.takes;
        let Some(receiver) = stream.receivers.first_mut() else {
            return;
        };
        let request_id = receiver.request_id;
        let item = match item {
            ObjectStreamItem::Object { header, length } => {
                let location = AbsoluteLocation::new(header.group, header.id);
                receiver.takes_object = takes.is_none_or(|range| range.contains(location));
                if !receiver.takes_object {
                    return;
                }
                TrackItem::BeginObject {
                    data_stream_id,
                    header,
                    length,
                    at,
                }
            }
            ObjectStreamItem::Payload(payload) => {
                if !receiver.takes_object {
                    return;
                }
                TrackItem::ObjectPayload {
                    data_stream_id,
                    payload,
                }
            }
            ObjectStreamItem::EndOfRange { kind, mut end } => {
                if let Some(range) = takes {
                    if end < range.start {
                        return;
                    }
                    end = end.min(range.end);
                }
                match kind {
                    EndOfRange::NonExistent => TrackItem::EndOfNonExistentRange {
                        data_stream_id,
                        end,
                    },
                    EndOfRange::Unknown => TrackItem::EndOfUnknownRange {
                        data_stream_id,
                        end,
                    },
                    EndOfRange::TimedOut => TrackItem::EndOfTimedOutRange {
                        data_stream_id,
                        end,
                    },
                }
            }
            ObjectStreamItem::Header(_) => return,
        };
        self.deliver(context, output, Some((stream_id, stream)), request_id, item);
    }

    /// A stream that never came. It begins and ends at once.
    pub(in crate::session) fn deliver_failed(
        &mut self,
        context: &Context,
        output: &mut Output,
        request_id: RequestId,
        begin: impl FnOnce(DataStreamId) -> TrackItem,
        code: ResetStreamErrorCode,
    ) {
        let data_stream_id = self.next_data_stream_id();
        let reset = TrackItem::Reset {
            data_stream_id,
            code,
        };
        self.deliver(context, output, None, request_id, begin(data_stream_id));
        self.deliver(context, output, None, request_id, reset);
    }

    /// `false`: for the application, it has not begun, or it has ended.
    pub(in crate::session) fn reset_receiver(
        &mut self,
        context: &Context,
        output: &mut Output,
        stream_id: StreamId,
        request_id: RequestId,
        code: ResetStreamErrorCode,
    ) -> bool {
        let Some(stream) = self.streams.get_mut(&stream_id) else {
            return false;
        };
        let is_receiver = |receiver: &Receiver| receiver.request_id == request_id;
        let Some(index) = stream.receivers.iter().position(is_receiver) else {
            return false;
        };
        stream.receivers.remove(index);
        let item = TrackItem::Reset {
            data_stream_id: stream.data_stream_id,
            code,
        };
        self.deliver(context, output, None, request_id, item);
        true
    }

    /// For this request, the streams that it has seen end here.
    pub(in crate::session) fn reset_receivers(
        &mut self,
        context: &Context,
        output: &mut Output,
        request_id: RequestId,
        code: ResetStreamErrorCode,
    ) {
        for stream_id in self.open_streams(request_id) {
            self.reset_receiver(context, output, stream_id, request_id, code);
        }
    }
}

/// Contains no location.
const NOTHING: SubscribeRange = SubscribeRange {
    start: AbsoluteLocation::new(u64::MAX, u64::MAX),
    end: AbsoluteLocation::MIN,
};
