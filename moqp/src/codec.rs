//! Streams, decoded as they arrive, and object streams, encoded.
//!
//! A decoder changes its state only when it has a complete element, so it does
//! not matter how the transport cuts the bytes.

use bytes::{Buf, BufMut, Bytes, BytesMut};

use crate::code::SessionCloseErrorCode;
use crate::error::ParseError;
#[cfg(test)]
use crate::framer::{Frame, StreamContext, parse_frame};
use crate::framer::{
    RawFrame, StreamHeader, SubgroupHeader, check_object, parse_object_status, parse_raw_frame,
    parse_stream_header, write_fetch_header, write_object_status, write_subgroup_header,
};
use crate::object::{ObjectHeader, ObjectStatus, SubgroupIdFormat};
use crate::parameter::GroupOrder;
use crate::property::Extensions;
use crate::property::{check_properties, write_object_properties};
use crate::track::AbsoluteLocation;
use crate::varint::{Cursor, write_varint};
use crate::{Error, MoQPublishError, Version};

/// Received bytes that are not decoded yet.
///
/// A stream can wait for long with a few of them, and there can be many such streams. So the size
/// of the buffer matters, and not only the length of what is in it. After `compact`, it is at most
/// twice that length.
#[derive(Debug, Default)]
struct ReadBuffer {
    data: Bytes,
    /// The whole size of the buffer that we have made for `data`. `None`: it is one of the
    /// transport, which may be much larger.
    size: Option<usize>,
}

impl ReadBuffer {
    /// Copies only if the last element was not complete.
    fn push(&mut self, data: Bytes) {
        if self.data.is_empty() {
            (self.data, self.size) = (data, None);
            return;
        }
        if data.is_empty() {
            return;
        }
        let len = self.data.len() + data.len();
        let old = std::mem::take(&mut self.data);
        let mut joined = match old.try_into_mut() {
            Ok(own) if self.size.is_some() && own.capacity() >= len => own,
            old => {
                let mut joined = BytesMut::with_capacity(2 * len);
                self.size = Some(joined.capacity());
                match old {
                    Ok(old) => joined.put(old),
                    Err(old) => joined.put(old),
                }
                joined
            }
        };
        joined.put(data);
        self.data = joined.freeze();
    }

    /// The rest may wait for long.
    fn compact(&mut self) {
        let len = self.data.len();
        if len == 0 {
            (self.data, self.size) = (Bytes::new(), Some(0));
        } else if self.size.is_none_or(|size| size > 2 * len) {
            (self.data, self.size) = (Bytes::copy_from_slice(&self.data), Some(len));
        }
    }

    /// `None`: more bytes are needed, and none were consumed.
    fn read<T>(
        &mut self,
        parse: impl FnOnce(&mut Cursor<'_>) -> Result<T, ParseError>,
    ) -> Result<Option<T>, ParseError> {
        let mut cursor = Cursor::new(&self.data);
        match parse(&mut cursor) {
            Ok(value) => {
                let read = cursor.position();
                drop(self.data.split_to(read));
                Ok(Some(value))
            }
            Err(ParseError::Underflow) => {
                self.compact();
                Ok(None)
            }
            Err(error) => Err(error),
        }
    }

    /// `is_waiting`: nobody has looked at the bytes, so they can still be in a buffer of the
    /// transport.
    #[cfg(test)]
    fn check(&self, is_waiting: bool) {
        let len = self.data.len();
        match self.size {
            Some(size) => assert!(size <= 2 * len, "{size} for {len} bytes"),
            None => assert!(is_waiting || len == 0, "{len} bytes of the transport"),
        }
    }
}

/// Decodes the control stream or a request stream.
#[derive(Debug)]
pub(crate) struct MoQControlCodec {
    buffer: ReadBuffer,
}

impl MoQControlCodec {
    pub(crate) fn new() -> Self {
        Self {
            buffer: ReadBuffer::default(),
        }
    }

    pub(crate) fn push(&mut self, data: Bytes) {
        self.buffer.push(data);
    }

    /// The next complete message, and all its bytes with type and length, to report it. Call it
    /// until it returns `None`: then less than one message is buffered.
    pub(crate) fn poll_raw_frame(&mut self) -> Result<Option<(RawFrame, Bytes)>, ParseError> {
        self.buffer.read(parse_raw_frame)
    }

    /// Nobody reads the messages for now, although there may be some.
    pub(crate) fn compact(&mut self) {
        self.buffer.compact();
    }

    /// The same, decoded. `context` must be up to date for this very message.
    #[cfg(test)]
    pub(crate) fn poll_frame(
        &mut self,
        version: Version,
        context: StreamContext,
    ) -> Result<Option<Frame>, ParseError> {
        self.poll_raw_frame()?
            .map(|(frame, _)| parse_frame(version, context, &frame))
            .transpose()
    }

    /// Bytes of an incomplete message.
    pub(crate) fn buffered(&self) -> usize {
        self.buffer.data.len()
    }

    #[cfg(test)]
    pub(crate) fn check(&self, is_waiting: bool) {
        self.buffer.check(is_waiting);
    }
}

/// Why a FETCH response has no objects in a range (11.4.1.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum EndOfRange {
    NonExistent,
    Unknown,
    /// Draft 22 only.
    TimedOut,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ObjectStreamItem {
    /// Always the first item. After `Setup` it is no stream for this decoder,
    /// see `MoQObjectStreamCodec::into_buffered`.
    Header(StreamHeader),
    /// `length` bytes follow in `Payload` items.
    Object { header: ObjectHeader, length: u64 },
    /// Never empty.
    Payload(Bytes),
    EndOfRange {
        kind: EndOfRange,
        end: AbsoluteLocation,
    },
}

/// Flags in front of an object in a FETCH response (11.4.1.1).
mod fetch_bit {
    pub(super) const SUBGROUP_MODE: u64 = 0x03;
    pub(super) const SUBGROUP_IS_PRIOR: u64 = 0x01;
    pub(super) const SUBGROUP_IS_PRIOR_PLUS_ONE: u64 = 0x02;
    pub(super) const SUBGROUP_PRESENT: u64 = 0x03;
    pub(super) const OBJECT_ID_DELTA: u64 = 0x04;
    pub(super) const GROUP_ID_DELTA: u64 = 0x08;
    pub(super) const PRIORITY: u64 = 0x10;
    pub(super) const PROPERTIES: u64 = 0x20;
    pub(super) const DATAGRAM: u64 = 0x40;
    /// From here on, the value is an End of Range.
    pub(super) const END_OF_RANGE: u64 = 0x80;

    pub(super) const END_OF_NON_EXISTENT_RANGE: u64 = 0x8C;
    pub(super) const END_OF_UNKNOWN_RANGE: u64 = 0x10C;
    pub(super) const END_OF_TIMED_OUT_RANGE: u64 = 0x20C;
}

/// What the next object on a stream can refer to. The same for both directions.
#[derive(Debug, Clone, Copy)]
enum StreamState {
    Subgroup {
        header: SubgroupHeader,
        /// `None`: it is the ID of the first object, which is still to come.
        subgroup: Option<u64>,
        prior_id: Option<u64>,
    },
    Fetch {
        group_order: GroupOrder,
        /// Of the last object or End of Range.
        prior: Option<AbsoluteLocation>,
        /// Of the last object that is not a datagram.
        prior_subgroup: Option<u64>,
        /// Of the last object.
        prior_priority: Option<u8>,
    },
}

impl StreamState {
    fn subgroup(header: SubgroupHeader) -> Self {
        Self::Subgroup {
            header,
            subgroup: match header.subgroup {
                SubgroupIdFormat::Zero => Some(0),
                SubgroupIdFormat::Present(subgroup) => Some(subgroup),
                SubgroupIdFormat::FirstObject => None,
            },
            prior_id: None,
        }
    }

    fn fetch(group_order: GroupOrder) -> Self {
        Self::Fetch {
            group_order,
            prior: None,
            prior_subgroup: None,
            prior_priority: None,
        }
    }
}

/// Decodes a unidirectional stream with objects, or with padding.
#[derive(Debug)]
pub(crate) struct MoQObjectStreamCodec {
    version: Version,
    buffer: ReadBuffer,
    state: DecoderState,
    group_order: GroupOrder,
    /// Bytes of the current object that are still to come.
    payload: u64,
    /// See `MoQSettings::max_object_properties`.
    max_properties: usize,
}

#[derive(Debug)]
enum DecoderState {
    Start,
    Objects(StreamState),
    /// Everything is thrown away.
    Padding,
    /// The control stream. Nothing is consumed.
    Setup,
}

impl MoQObjectStreamCodec {
    pub(crate) fn new(version: Version, max_properties: usize) -> Self {
        Self {
            version,
            max_properties,
            buffer: ReadBuffer::default(),
            state: DecoderState::Start,
            group_order: GroupOrder::OldestFirst,
            payload: 0,
        }
    }

    pub(crate) fn push(&mut self, data: Bytes) {
        self.buffer.push(data);
    }

    /// Call it before the first object of a FETCH stream, so at the latest when
    /// its header has arrived. The order is that of the request; the stream does
    /// not say it.
    pub(crate) fn set_group_order(&mut self, order: GroupOrder) {
        self.group_order = order;
        if let DecoderState::Objects(StreamState::Fetch { group_order, .. }) = &mut self.state {
            *group_order = order;
        }
    }

    /// Call it until it returns `None`: then more bytes are needed.
    pub(crate) fn poll_item(&mut self) -> Result<Option<ObjectStreamItem>, ParseError> {
        if self.payload > 0 {
            return Ok(self.take_payload());
        }
        match &mut self.state {
            DecoderState::Start => self.parse_header(),
            DecoderState::Padding => {
                self.clear();
                Ok(None)
            }
            DecoderState::Setup => Ok(None),
            DecoderState::Objects(state) => {
                let (version, max_properties) = (self.version, self.max_properties);
                // Read with a copy of the state, so an underflow changes nothing.
                let mut next = *state;
                let item = self
                    .buffer
                    .read(|cursor| parse_object(cursor, version, max_properties, &mut next))?;
                if let Some(item) = &item {
                    *state = next;
                    if let ObjectStreamItem::Object { length, .. } = item {
                        self.payload = *length;
                    }
                }
                Ok(item)
            }
        }
    }

    fn parse_header(&mut self) -> Result<Option<ObjectStreamItem>, ParseError> {
        let mut cursor = Cursor::new(&self.buffer.data);
        let header = match parse_stream_header(&mut cursor) {
            Ok(header) => header,
            Err(ParseError::Underflow) => {
                self.buffer.compact();
                return Ok(None);
            }
            Err(error) => return Err(error),
        };
        let read = cursor.position();
        self.state = match header {
            StreamHeader::Setup => DecoderState::Setup,
            StreamHeader::Padding => DecoderState::Padding,
            StreamHeader::Subgroup(header) => DecoderState::Objects(StreamState::subgroup(header)),
            StreamHeader::Fetch { .. } => {
                DecoderState::Objects(StreamState::fetch(self.group_order))
            }
        };
        if header != StreamHeader::Setup {
            drop(self.buffer.data.split_to(read));
        }
        Ok(Some(ObjectStreamItem::Header(header)))
    }

    fn take_payload(&mut self) -> Option<ObjectStreamItem> {
        let data = &mut self.buffer.data;
        if data.is_empty() {
            self.buffer.compact();
            return None;
        }
        let len = usize::try_from(self.payload).map_or(data.len(), |left| left.min(data.len()));
        self.payload -= len as u64;
        // A copy: see `Cursor`.
        let payload = Bytes::copy_from_slice(&data[..len]);
        data.advance(len);
        Some(ObjectStreamItem::Payload(payload))
    }

    /// The peer ended the stream, and `poll_item` returned `None`.
    pub(crate) fn finish(&self) -> Result<(), ParseError> {
        match self.state {
            DecoderState::Padding | DecoderState::Setup => Ok(()),
            DecoderState::Objects(_) if self.payload == 0 && self.buffer.data.is_empty() => Ok(()),
            _ => Err(ParseError::violation(
                "a stream ends inside a header or an object",
            )),
        }
    }

    /// Nobody reads the objects for now, although there may be some.
    pub(crate) fn compact(&mut self) {
        self.buffer.compact();
    }

    /// Nobody will ever read the rest.
    pub(crate) fn clear(&mut self) {
        self.buffer = ReadBuffer::default();
    }

    /// Bytes that are not decoded yet.
    pub(crate) fn buffered(&self) -> usize {
        self.buffer.data.len()
    }

    #[cfg(test)]
    pub(crate) fn check(&self, is_waiting: bool) {
        self.buffer.check(is_waiting);
    }

    /// The bytes that were not decoded, to give them to a `MoQControlCodec`.
    pub(crate) fn into_buffered(self) -> Bytes {
        self.buffer.data
    }
}

fn parse_object(
    cursor: &mut Cursor<'_>,
    version: Version,
    max_properties: usize,
    state: &mut StreamState,
) -> Result<ObjectStreamItem, ParseError> {
    match state {
        StreamState::Subgroup {
            header,
            subgroup,
            prior_id,
        } => {
            let delta = cursor.varint()?;
            let id = match *prior_id {
                None => delta,
                Some(prior) => add_id(prior, delta)?,
            };
            let extensions = if header.has_extensions {
                parse_object_properties(cursor, max_properties)?
            } else {
                Extensions::new()
            };
            let length = cursor.varint()?;
            let status = if length == 0 {
                parse_object_status(cursor)?
            } else {
                ObjectStatus::Normal
            };
            if status != ObjectStatus::Normal && !extensions.is_empty() {
                return Err(ParseError::violation(
                    "only a normal object can have properties",
                ));
            }
            *prior_id = Some(id);
            Ok(ObjectStreamItem::Object {
                header: ObjectHeader {
                    group: header.group,
                    subgroup: Some(*subgroup.get_or_insert(id)),
                    id,
                    priority: header.priority,
                    status,
                    extensions,
                },
                length,
            })
        }
        StreamState::Fetch {
            group_order,
            prior,
            prior_subgroup,
            prior_priority,
        } => {
            let flags = cursor.varint()?;
            if flags >= fetch_bit::END_OF_RANGE {
                let kind = parse_end_of_range(version, flags)?;
                let end = parse_range_location(cursor)?;
                *prior = Some(end);
                return Ok(ObjectStreamItem::EndOfRange { kind, end });
            }
            let has = |bit| flags & bit != 0;
            let no_prior = ParseError::violation("a field refers to an object that is not there");

            let group = match (has(fetch_bit::GROUP_ID_DELTA), *prior) {
                (true, None) => cursor.varint()?,
                (true, Some(prior)) => next_group(*group_order, prior.group, cursor.varint()?)?,
                (false, Some(prior)) => prior.group,
                (false, None) => return Err(no_prior),
            };
            let subgroup = if has(fetch_bit::DATAGRAM) {
                None
            } else {
                let subgroup = match flags & fetch_bit::SUBGROUP_MODE {
                    fetch_bit::SUBGROUP_PRESENT => cursor.varint()?,
                    fetch_bit::SUBGROUP_IS_PRIOR => prior_subgroup.ok_or(no_prior)?,
                    fetch_bit::SUBGROUP_IS_PRIOR_PLUS_ONE => prior_subgroup
                        .ok_or(no_prior)?
                        .checked_add(1)
                        .ok_or(ParseError::violation("a Subgroup ID is over 2^64 - 1"))?,
                    _ => 0,
                };
                Some(subgroup)
            };
            let id = match (has(fetch_bit::OBJECT_ID_DELTA), *prior) {
                (true, None) => cursor.varint()?,
                // In a new group, the field is the ID itself.
                (true, Some(_)) if has(fetch_bit::GROUP_ID_DELTA) => cursor.varint()?,
                (true, Some(prior)) => prior
                    .object
                    .checked_add(cursor.varint()?)
                    .ok_or(OBJECT_ID_TOO_LARGE)?,
                (false, Some(prior)) => add_id(prior.object, 0)?,
                (false, None) => return Err(no_prior),
            };
            let priority = if has(fetch_bit::PRIORITY) {
                cursor.u8()?
            } else {
                prior_priority.ok_or(no_prior)?
            };
            let extensions = if has(fetch_bit::PROPERTIES) {
                parse_object_properties(cursor, max_properties)?
            } else {
                Extensions::new()
            };
            let length = cursor.varint()?;

            *prior = Some(AbsoluteLocation::new(group, id));
            *prior_subgroup = subgroup.or(*prior_subgroup);
            *prior_priority = Some(priority);
            Ok(ObjectStreamItem::Object {
                header: ObjectHeader {
                    group,
                    subgroup,
                    id,
                    priority: Some(priority),
                    status: ObjectStatus::Normal,
                    extensions,
                },
                length,
            })
        }
    }
}

const OBJECT_ID_TOO_LARGE: ParseError = ParseError::violation("an Object ID is over 2^64 - 1");

/// A delta of 0 is the next ID. Both steps can overflow.
fn add_id(prior: u64, delta: u64) -> Result<u64, ParseError> {
    prior
        .checked_add(delta)
        .and_then(|id| id.checked_add(1))
        .ok_or(OBJECT_ID_TOO_LARGE)
}

fn next_group(order: GroupOrder, prior: u64, delta: u64) -> Result<u64, ParseError> {
    let step = delta.checked_add(1);
    step.and_then(|step| match order {
        GroupOrder::OldestFirst => prior.checked_add(step),
        GroupOrder::NewestFirst => prior.checked_sub(step),
    })
    .ok_or(ParseError::violation("a Group ID is out of range"))
}

/// The drafts set no limit for them. They have to be in memory before the object can be used, so
/// we need one.
fn parse_object_properties(cursor: &mut Cursor<'_>, max: usize) -> Result<Extensions, ParseError> {
    let len = cursor.varint()?;
    if len > max as u64 {
        return Err(ParseError::Invalid {
            code: SessionCloseErrorCode::INTERNAL_ERROR,
            reason: "the properties of an object are over our limit",
        });
    }
    let extensions = cursor.bytes(len)?;
    check_properties(&extensions)?;
    Ok(extensions)
}

fn parse_end_of_range(version: Version, flags: u64) -> Result<EndOfRange, ParseError> {
    match flags {
        fetch_bit::END_OF_NON_EXISTENT_RANGE => Ok(EndOfRange::NonExistent),
        fetch_bit::END_OF_UNKNOWN_RANGE => Ok(EndOfRange::Unknown),
        fetch_bit::END_OF_TIMED_OUT_RANGE if version != Version::Draft18 => {
            Ok(EndOfRange::TimedOut)
        }
        _ => Err(ParseError::violation("unknown Serialization Flags")),
    }
}

// The drafts do not say clearly whether the IDs of an End of Range are absolute
// or deltas. They call the fields "Group ID" and "Object ID", without "Delta",
// and moxygen takes them as absolute, so we do too. QUICHE uses deltas. The two
// differ only after the first item of a stream.

fn parse_range_location(cursor: &mut Cursor<'_>) -> Result<AbsoluteLocation, ParseError> {
    Ok(AbsoluteLocation::new(cursor.varint()?, cursor.varint()?))
}

fn write_range_location(buf: &mut BytesMut, end: AbsoluteLocation) {
    write_varint(buf, end.group);
    write_varint(buf, end.object);
}

/// Encodes a unidirectional stream with objects. The caller sends the payload,
/// right behind the header of its object.
#[derive(Debug, Clone, Copy)]
pub(crate) struct MoQObjectStreamWriter {
    version: Version,
    state: StreamState,
}

fn malformed(reason: &'static str) -> Error {
    MoQPublishError::MalformedTrack(reason).into()
}

fn api_error(reason: &'static str) -> Error {
    MoQPublishError::ApiError(reason).into()
}

impl MoQObjectStreamWriter {
    pub(crate) fn subgroup(buf: &mut BytesMut, version: Version, header: SubgroupHeader) -> Self {
        write_subgroup_header(buf, &header);
        Self {
            version,
            state: StreamState::subgroup(header),
        }
    }

    /// Every object needs a priority: a FETCH response has no way to leave it to
    /// the track.
    pub(crate) fn fetch(
        buf: &mut BytesMut,
        version: Version,
        request_id: u64,
        group_order: GroupOrder,
    ) -> Self {
        write_fetch_header(buf, request_id);
        Self {
            version,
            state: StreamState::fetch(group_order),
        }
    }

    /// If it fails, `buf` and the writer are as before.
    pub(crate) fn write_object(
        &mut self,
        buf: &mut BytesMut,
        object: &ObjectHeader,
        length: u64,
    ) -> Result<(), Error> {
        check_object(object, length)?;
        let start = buf.len();
        let mut next = self.state;
        match write_object(buf, &mut next, object, length) {
            Ok(()) => {
                self.state = next;
                Ok(())
            }
            Err(error) => {
                buf.truncate(start);
                Err(error)
            }
        }
    }

    /// Only for a FETCH response.
    pub(crate) fn write_end_of_range(
        &mut self,
        buf: &mut BytesMut,
        kind: EndOfRange,
        end: AbsoluteLocation,
    ) -> Result<(), Error> {
        let StreamState::Fetch {
            group_order, prior, ..
        } = &mut self.state
        else {
            return Err(api_error("an End of Range is only for a FETCH response"));
        };
        let flags = match kind {
            EndOfRange::NonExistent => fetch_bit::END_OF_NON_EXISTENT_RANGE,
            EndOfRange::Unknown => fetch_bit::END_OF_UNKNOWN_RANGE,
            EndOfRange::TimedOut if self.version == Version::Draft18 => {
                return Err(Error::NotSupported("End of Timed-Out Range"));
            }
            EndOfRange::TimedOut => fetch_bit::END_OF_TIMED_OUT_RANGE,
        };
        check_order(*group_order, *prior, end)?;
        *prior = Some(end);
        write_varint(buf, flags);
        write_range_location(buf, end);
        Ok(())
    }
}

/// Objects and ranges of a FETCH response stand in the order that was asked for.
fn check_order(
    order: GroupOrder,
    prior: Option<AbsoluteLocation>,
    next: AbsoluteLocation,
) -> Result<(), Error> {
    let Some(prior) = prior else { return Ok(()) };
    let in_order = if next.group == prior.group {
        next.object > prior.object
    } else {
        (next.group > prior.group) == (order == GroupOrder::OldestFirst)
    };
    if in_order {
        Ok(())
    } else {
        Err(malformed("a FETCH response is not in order"))
    }
}

fn write_object(
    buf: &mut BytesMut,
    state: &mut StreamState,
    object: &ObjectHeader,
    length: u64,
) -> Result<(), Error> {
    match state {
        StreamState::Subgroup {
            header,
            subgroup,
            prior_id,
        } => {
            let subgroup = *subgroup.get_or_insert(object.id);
            if object.group != header.group || object.subgroup != Some(subgroup) {
                return Err(api_error("the object belongs to another subgroup"));
            }
            if object.priority != header.priority {
                return Err(api_error("the objects of a subgroup have one priority"));
            }
            let delta = match *prior_id {
                None => object.id,
                Some(prior) => object
                    .id
                    .checked_sub(prior)
                    .and_then(|step| step.checked_sub(1))
                    .ok_or(malformed("the Object IDs of a subgroup must grow"))?,
            };
            write_varint(buf, delta);
            if header.has_extensions {
                write_object_properties(buf, &object.extensions)?;
            } else if !object.extensions.is_empty() {
                return Err(api_error("the subgroup was started without properties"));
            }
            write_varint(buf, length);
            if length == 0 {
                write_object_status(buf, object.status);
            }
            *prior_id = Some(object.id);
        }
        StreamState::Fetch {
            group_order,
            prior,
            prior_subgroup,
            prior_priority,
        } => {
            if object.status != ObjectStatus::Normal {
                return Err(api_error("a FETCH response has no object status"));
            }
            let priority = object
                .priority
                .ok_or(api_error("an object in a FETCH response needs a priority"))?;
            let location = AbsoluteLocation::new(object.group, object.id);
            check_order(*group_order, *prior, location)?;

            let mut flags = 0;
            let group_delta = match *prior {
                None => Some(object.group),
                Some(prior) if prior.group == object.group => None,
                Some(prior) => Some(prior.group.abs_diff(object.group) - 1),
            };
            if group_delta.is_some() {
                flags |= fetch_bit::GROUP_ID_DELTA;
            }
            let object_delta = match *prior {
                Some(prior) if prior.object.checked_add(1) == Some(object.id) => None,
                Some(prior) if group_delta.is_none() => Some(object.id - prior.object),
                _ => Some(object.id),
            };
            if object_delta.is_some() {
                flags |= fetch_bit::OBJECT_ID_DELTA;
            }
            flags |= match (object.subgroup, *prior_subgroup) {
                (None, _) => fetch_bit::DATAGRAM,
                (Some(0), _) => 0,
                (Some(id), Some(prior)) if id == prior => fetch_bit::SUBGROUP_IS_PRIOR,
                (Some(id), Some(prior)) if prior.checked_add(1) == Some(id) => {
                    fetch_bit::SUBGROUP_IS_PRIOR_PLUS_ONE
                }
                _ => fetch_bit::SUBGROUP_PRESENT,
            };
            if *prior_priority != Some(priority) {
                flags |= fetch_bit::PRIORITY;
            }
            if !object.extensions.is_empty() {
                flags |= fetch_bit::PROPERTIES;
            }

            write_varint(buf, flags);
            if let Some(delta) = group_delta {
                write_varint(buf, delta);
            }
            if let Some(subgroup) = object.subgroup
                && flags & fetch_bit::SUBGROUP_MODE == fetch_bit::SUBGROUP_PRESENT
            {
                write_varint(buf, subgroup);
            }
            if let Some(delta) = object_delta {
                write_varint(buf, delta);
            }
            if flags & fetch_bit::PRIORITY != 0 {
                buf.put_u8(priority);
            }
            if !object.extensions.is_empty() {
                write_object_properties(buf, &object.extensions)?;
            }
            write_varint(buf, length);

            *prior = Some(location);
            *prior_subgroup = object.subgroup.or(*prior_subgroup);
            *prior_priority = Some(priority);
        }
    }
    Ok(())
}
