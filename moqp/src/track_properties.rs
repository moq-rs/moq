//! The properties of tracks and objects (sections 8.4 and 10).
//!
//! They are Key-Value-Pairs (section 8.3), as are the options of SETUP.

use std::time::Duration;

use bytes::{BufMut, Bytes, BytesMut};

use crate::error::ParseError;
use crate::varint::{Cursor, write_length_prefixed, write_varint};
use crate::{Error, GroupOrder, MoQPublishError, RequestError, RequestErrorCode};

/// The properties of a track or an object, in their encoded form.
///
/// They stay encoded because a relay has to forward them as they came, even those that it does not
/// know. [`Properties`] reads them, and [`encode_properties`] writes them. Empty bytes are no
/// properties.
pub type Extensions = Bytes;

/// The types of the properties that the drafts define (section 10).
///
/// The types from `0x78` to `0x7F` and from `0x3800` to `0x3FFF` are for applications. An even type
/// has a number as its value, and an odd one has bytes: see [`PropertyValue`].
pub mod property {
    /// How long an object is worth sending, in milliseconds. For tracks, and for the first object
    /// of a subgroup. See [`DeliveryTimeouts`](crate::DeliveryTimeouts).
    pub const OBJECT_DELIVERY_TIMEOUT: u64 = 0x02;
    /// How long an object may be served from a cache, in milliseconds. For tracks.
    pub const MAX_CACHE_DURATION: u64 = 0x04;
    /// How long a complete subgroup is worth sending, in milliseconds. For tracks, and for the
    /// first object of a subgroup. See [`DeliveryTimeouts`](crate::DeliveryTimeouts).
    pub const SUBGROUP_DELIVERY_TIMEOUT: u64 = 0x06;
    /// A list of properties inside this one, which relays must not change. For tracks and objects.
    pub const IMMUTABLE_PROPERTIES: u64 = 0x0B;
    /// The priority of all objects that have none of their own, from 0 to 255. For tracks. The
    /// default is 128.
    pub const DEFAULT_PUBLISHER_PRIORITY: u64 = 0x0E;
    /// Which groups the publisher wants to go first: 1 for ascending, 2 for descending. For tracks.
    /// The default is ascending.
    pub const DEFAULT_PUBLISHER_GROUP_ORDER: u64 = 0x22;
    /// 1 if subscribers may ask for a new group with NEW_GROUP_REQUEST. For tracks. The default is
    /// 0.
    pub const DYNAMIC_GROUPS: u64 = 0x30;
    /// How many groups right before the one of this object do not exist. For objects.
    pub const PRIOR_GROUP_ID_GAP: u64 = 0x3C;
    /// How many objects right before this one do not exist. For objects.
    pub const PRIOR_OBJECT_ID_GAP: u64 = 0x3E;

    /// Returns `true` if whoever does not know this property must not use the track (section 3.7).
    pub const fn is_mandatory(property_type: u64) -> bool {
        matches!(property_type, 0x4000..=0x7FFF)
    }
}

/// The value of a property. Its type says which kind it has.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum PropertyValue {
    /// A number, for an even type.
    Integer(u64),
    /// Bytes, for an odd type. At most 65,535 of them.
    Bytes(Bytes),
}

/// The longest value of a Key-Value-Pair.
const MAX_VALUE_LENGTH: usize = u16::MAX as usize;

/// One Key-Value-Pair. `previous` is the type before it, 0 at the start.
pub(crate) fn parse_key_value<'a>(
    cursor: &mut Cursor<'a>,
    previous: &mut u64,
    bytes: impl FnOnce(&mut Cursor<'a>, u64) -> Result<Bytes, ParseError>,
) -> Result<(u64, PropertyValue), ParseError> {
    let key = previous
        .checked_add(cursor.varint()?)
        .ok_or(ParseError::violation("a type is over 2^64 - 1"))?;
    let value = if key % 2 == 0 {
        PropertyValue::Integer(cursor.varint()?)
    } else {
        let len = cursor.varint()?;
        if len > MAX_VALUE_LENGTH as u64 {
            return Err(ParseError::violation("a value is over 65,535 bytes"));
        }
        PropertyValue::Bytes(bytes(cursor, len)?)
    };
    *previous = key;
    Ok((key, value))
}

/// Encodes properties, sorted by their type. Those with the same type stay in their order.
///
/// # Errors
///
/// Fails if a value does not fit its type: see [`PropertyValue`].
///
/// # Examples
///
/// ```
/// use moqp::{Error, Properties, PropertyValue, encode_properties, property};
///
/// fn main() -> Result<(), Error> {
///     let extensions = encode_properties([
///         (0x79, PropertyValue::Bytes("de".into())),
///         (property::MAX_CACHE_DURATION, PropertyValue::Integer(60_000)),
///     ])?;
///     let decoded: Vec<_> = Properties::new(extensions).collect::<Result<_, _>>()?;
///     assert_eq!(decoded[0], (property::MAX_CACHE_DURATION, PropertyValue::Integer(60_000)));
///     assert_eq!(decoded.len(), 2);
///     Ok(())
/// }
/// ```
pub fn encode_properties(
    properties: impl IntoIterator<Item = (u64, PropertyValue)>,
) -> Result<Extensions, Error> {
    let mut properties: Vec<_> = properties.into_iter().collect();
    properties.sort_by_key(|(key, _)| *key);
    let mut buf = BytesMut::new();
    let mut previous = 0;
    for (key, value) in properties {
        write_varint(&mut buf, key - previous);
        match value {
            PropertyValue::Integer(value) if key % 2 == 0 => write_varint(&mut buf, value),
            PropertyValue::Bytes(value) if key % 2 == 1 && value.len() <= MAX_VALUE_LENGTH => {
                write_length_prefixed(&mut buf, &value);
            }
            _ => return Err(api_error("the property's value does not fit its type")),
        }
        previous = key;
    }
    Ok(buf.freeze())
}

fn api_error(reason: &'static str) -> Error {
    MoQPublishError::ApiError(reason).into()
}

/// An iterator over encoded properties, with the type and the value of each.
///
/// Those inside [`IMMUTABLE_PROPERTIES`](property::IMMUTABLE_PROPERTIES) are not unpacked: give its
/// value to another `Properties`. If something cannot be decoded, the iterator returns an error and
/// then ends.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct Properties {
    rest: Bytes,
    previous: u64,
}

impl Properties {
    /// Creates an iterator over these properties.
    pub fn new(extensions: Extensions) -> Self {
        Self {
            rest: extensions,
            previous: 0,
        }
    }

    fn parse_next(&mut self) -> Result<Option<(u64, PropertyValue)>, ParseError> {
        if self.rest.is_empty() {
            return Ok(None);
        }
        let mut cursor = Cursor::new(&self.rest);
        let result = parse_key_value(&mut cursor, &mut self.previous, Cursor::shared);
        let read = cursor.position();
        // After an error nothing else can be read.
        self.rest = match result {
            Ok(_) => self.rest.slice(read..),
            Err(_) => Bytes::new(),
        };
        result.map(Some).map_err(ParseError::or_too_short)
    }
}

impl Iterator for Properties {
    type Item = Result<(u64, PropertyValue), Error>;

    fn next(&mut self) -> Option<Self::Item> {
        self.parse_next()
            .map_err(|_| MoQPublishError::MalformedTrack("bad properties").into())
            .transpose()
    }
}

/// Whether all of them can be decoded. Says nothing about their values.
pub(crate) fn check_properties(extensions: &Extensions) -> Result<(), ParseError> {
    let mut cursor = Cursor::new(extensions);
    let mut previous = 0;
    while !cursor.is_empty() {
        parse_key_value(&mut cursor, &mut previous, Cursor::shared)
            .map_err(ParseError::or_too_short)?;
    }
    Ok(())
}

/// Puts a length before them, for an object.
pub(crate) fn write_object_properties(
    buf: &mut BytesMut,
    extensions: &Extensions,
) -> Result<(), Error> {
    write_varint(buf, extensions.len() as u64);
    write_track_properties(buf, extensions)
}

/// They go up to the end of the message.
pub(crate) fn write_track_properties(
    buf: &mut BytesMut,
    extensions: &Extensions,
) -> Result<(), Error> {
    check_properties(extensions).map_err(|_| api_error("bad properties"))?;
    buf.put_slice(extensions);
    Ok(())
}

/// What the properties of a track say, as far as the drafts define them.
///
/// `None` means that a property is absent, so the default of the draft applies. Those inside
/// [`IMMUTABLE_PROPERTIES`](property::IMMUTABLE_PROPERTIES) count, too.
///
/// # Examples
///
/// ```
/// use std::time::Duration;
///
/// use moqp::{Error, PropertyValue, TrackProperties, encode_properties, property};
///
/// fn main() -> Result<(), Error> {
///     let cache = (property::MAX_CACHE_DURATION, PropertyValue::Integer(5_000));
///     let properties = TrackProperties::try_from(&encode_properties([cache])?)?;
///     assert_eq!(properties.max_cache_duration, Some(Duration::from_secs(5)));
///     assert_eq!(properties.dynamic_groups, None);
///     Ok(())
/// }
/// ```
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct TrackProperties {
    /// From [`OBJECT_DELIVERY_TIMEOUT`](property::OBJECT_DELIVERY_TIMEOUT).
    pub object_delivery_timeout: Option<Duration>,
    /// From [`SUBGROUP_DELIVERY_TIMEOUT`](property::SUBGROUP_DELIVERY_TIMEOUT).
    pub subgroup_delivery_timeout: Option<Duration>,
    /// From [`MAX_CACHE_DURATION`](property::MAX_CACHE_DURATION).
    pub max_cache_duration: Option<Duration>,
    /// From [`DEFAULT_PUBLISHER_PRIORITY`](property::DEFAULT_PUBLISHER_PRIORITY).
    pub default_publisher_priority: Option<u8>,
    /// From [`DEFAULT_PUBLISHER_GROUP_ORDER`](property::DEFAULT_PUBLISHER_GROUP_ORDER).
    pub default_publisher_group_order: Option<GroupOrder>,
    /// From [`DYNAMIC_GROUPS`](property::DYNAMIC_GROUPS): whether subscribers may ask for a new
    /// group.
    pub dynamic_groups: Option<bool>,
    /// The type of a mandatory property that this crate does not know, if there is one. A session
    /// refuses such a track with
    /// [`UNSUPPORTED_EXTENSION`](RequestErrorCode::UNSUPPORTED_EXTENSION).
    pub unknown_mandatory: Option<u64>,
}

impl TrackProperties {
    /// The outer result is about the session, the inner one about the track: a
    /// bad IMMUTABLE_PROPERTIES only makes the track malformed (10.7).
    pub(crate) fn parse(
        extensions: &Extensions,
    ) -> Result<Result<Self, MoQPublishError>, ParseError> {
        let mut found = Self::default();
        let mut immutable = None;
        let mut has_two = false;
        let mut properties = Properties::new(extensions.clone());
        while let Some((key, value)) = properties.parse_next()? {
            match value {
                PropertyValue::Bytes(value) if key == property::IMMUTABLE_PROPERTIES => {
                    // What follows may still be an error of the session.
                    has_two |= immutable.replace(value).is_some();
                }
                value => found.add(key, &value)?,
            }
        }
        if has_two {
            return Ok(Err(MoQPublishError::MalformedTrack(
                "two IMMUTABLE_PROPERTIES",
            )));
        }
        let mut properties = Properties::new(immutable.unwrap_or_default());
        loop {
            match properties.parse_next() {
                Ok(None) => return Ok(Ok(found)),
                Ok(Some((key, _))) if key == property::IMMUTABLE_PROPERTIES => {
                    return Ok(Err(MoQPublishError::MalformedTrack(
                        "IMMUTABLE_PROPERTIES inside themselves",
                    )));
                }
                Ok(Some((key, value))) => found.add(key, &value)?,
                Err(_) => {
                    return Ok(Err(MoQPublishError::MalformedTrack(
                        "bad IMMUTABLE_PROPERTIES",
                    )));
                }
            }
        }
    }

    fn add(&mut self, key: u64, value: &PropertyValue) -> Result<(), ParseError> {
        if property::is_mandatory(key) {
            self.unknown_mandatory.get_or_insert(key);
        }
        let PropertyValue::Integer(value) = *value else {
            return Ok(());
        };
        // If a property is there twice, the first one counts.
        match key {
            property::OBJECT_DELIVERY_TIMEOUT => {
                self.object_delivery_timeout
                    .get_or_insert(Duration::from_millis(value));
            }
            property::SUBGROUP_DELIVERY_TIMEOUT => {
                self.subgroup_delivery_timeout
                    .get_or_insert(Duration::from_millis(value));
            }
            property::MAX_CACHE_DURATION => {
                self.max_cache_duration
                    .get_or_insert(Duration::from_millis(value));
            }
            property::DEFAULT_PUBLISHER_PRIORITY => {
                let value = u8::try_from(value)
                    .map_err(|_| ParseError::violation("DEFAULT_PUBLISHER_PRIORITY is over 255"))?;
                self.default_publisher_priority.get_or_insert(value);
            }
            property::DEFAULT_PUBLISHER_GROUP_ORDER => {
                let value = match value {
                    1 => GroupOrder::OldestFirst,
                    2 => GroupOrder::NewestFirst,
                    _ => {
                        return Err(ParseError::violation(
                            "DEFAULT_PUBLISHER_GROUP_ORDER is not 1 or 2",
                        ));
                    }
                };
                self.default_publisher_group_order.get_or_insert(value);
            }
            property::DYNAMIC_GROUPS => {
                if value > 1 {
                    return Err(ParseError::violation("DYNAMIC_GROUPS is not 0 or 1"));
                }
                self.dynamic_groups.get_or_insert(value == 1);
            }
            _ => {}
        }
        Ok(())
    }
}

impl TryFrom<&Extensions> for TrackProperties {
    type Error = Error;

    fn try_from(extensions: &Extensions) -> Result<Self, Error> {
        match Self::parse(extensions) {
            Ok(result) => result.map_err(Error::from),
            Err(_) => Err(MoQPublishError::MalformedTrack("bad properties").into()),
        }
    }
}

/// Whether we may use a track with these properties (3.7).
pub(crate) fn check_track(
    properties: Result<TrackProperties, MoQPublishError>,
) -> Result<TrackProperties, RequestError> {
    let properties = properties
        .map_err(|error| RequestError::new(RequestErrorCode::MALFORMED_TRACK, error.to_string()))?;
    if properties.unknown_mandatory.is_some() {
        let code = RequestErrorCode::UNSUPPORTED_EXTENSION;
        return Err(RequestError::new(code, "an unknown mandatory property"));
    }
    Ok(properties)
}
