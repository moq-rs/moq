//! Control messages, datagrams and stream headers as bytes, at both versions.
//!
//! What may differ between the versions stays in this file, in `moq_codec` and
//! in `compat18`. The session only passes the `Version` on.

use std::ops::RangeInclusive;
use std::time::Duration;

use bytes::{BufMut, Bytes, BytesMut};

use crate::code::{PublishDoneStatusCode, RequestErrorCode, SessionCloseErrorCode};
use crate::compat18::{self, FetchType, JoiningStart, SubscriptionFilter};
use crate::error::ParseError;
use crate::filter::{LocationFilter, RangeFilter, RangeFilterType};
use crate::message::{
    Fetch, FetchOk, Goaway, Namespace, NamespaceDone, PublishBlocked, PublishDone,
    PublishNamespace, PublishNamespaceOk, PublishOk, PublishRequest, PublishStateNotify, Redirect,
    RequestError, RequestUpdateOk, Setup, SubscribeNamespace, SubscribeNamespaceOk, SubscribeOk,
    SubscribeRequest, SubscribeTracks, SubscribeTracksOk, TrackStatus, TrackStatusOk,
};
use crate::object::{BeginSubgroupOptions, ObjectHeader, ObjectStatus, SubgroupIdFormat};
use crate::parameter::{
    AuthToken, FetchParameters, FillParameters, GroupOrder, PublishOkParameters, PublishParameters,
    RequestUpdateParameters, SubscribeParameters, SubscribeTracksParameters, TrackStatusParameters,
};
use crate::property::{Extensions, PropertyValue, TrackProperties, encode_properties};
use crate::property::{
    check_properties, parse_key_value, write_object_properties, write_track_properties,
};
use crate::track::{AbsoluteLocation, FullTrackName, TrackNamespace};
use crate::varint::{Cursor, write_length_prefixed, write_varint};
use crate::{Error, MoQPublishError, Version};

type ParseResult<T> = Result<T, ParseError>;
type WriteResult = Result<(), Error>;

const MAX_NAMESPACE_FIELDS: usize = 32;
const MAX_FULL_TRACK_NAME_LENGTH: usize = 4096;
const MAX_REASON_LENGTH: usize = 1024;
const MAX_URI_LENGTH: usize = 8192;
/// In PUBLISH_DONE: the publisher does not know the number of streams.
const UNKNOWN_STREAM_COUNT: u64 = u64::MAX;

fn api_error(reason: &'static str) -> Error {
    MoQPublishError::ApiError(reason).into()
}

/// Message types (9). On the control stream, SETUP is also the stream type.
mod wire {
    pub(super) const REQUEST_UPDATE: u64 = 0x02;
    pub(super) const SUBSCRIBE: u64 = 0x03;
    pub(super) const SUBSCRIBE_OK: u64 = 0x04;
    pub(super) const REQUEST_ERROR: u64 = 0x05;
    pub(super) const PUBLISH_NAMESPACE: u64 = 0x06;
    pub(super) const REQUEST_OK: u64 = 0x07;
    pub(super) const NAMESPACE: u64 = 0x08;
    pub(super) const PUBLISH_DONE: u64 = 0x0B;
    pub(super) const TRACK_STATUS: u64 = 0x0D;
    pub(super) const NAMESPACE_DONE: u64 = 0x0E;
    /// PUBLISH_SKIPPED at 22.
    pub(super) const PUBLISH_BLOCKED: u64 = 0x0F;
    pub(super) const GOAWAY: u64 = 0x10;
    pub(super) const FETCH: u64 = 0x16;
    pub(super) const FETCH_OK: u64 = 0x18;
    pub(super) const PUBLISH: u64 = 0x1D;
    /// Not at 18.
    pub(super) const PUBLISH_STATE_NOTIFY: u64 = 0x22;
    pub(super) const SUBSCRIBE_NAMESPACE: u64 = 0x50;
    pub(super) const SUBSCRIBE_TRACKS: u64 = 0x51;
    pub(super) const SETUP: u64 = 0x2F00;
}

/// Options of SETUP (9.1).
mod setup_key {
    pub(super) const PATH: u64 = 1;
    pub(super) const AUTHORIZATION_TOKEN: u64 = 3;
    pub(super) const MAX_AUTH_TOKEN_CACHE_SIZE: u64 = 4;
    pub(super) const AUTHORITY: u64 = 5;
    /// Not at 18, as the last one.
    pub(super) const MAX_FILTER_RANGES: u64 = 6;
    pub(super) const MOQT_IMPLEMENTATION: u64 = 7;
    pub(super) const MAX_REQUEST_UPDATES: u64 = 8;
}

// ---------------------------------------------------------------------------
// Which parameter may stand where

/// Only the messages that start a request are listed here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FrameType {
    Subscribe,
    Publish,
    Fetch,
    TrackStatus,
    PublishNamespace,
    SubscribeNamespace,
    SubscribeTracks,
}

/// Where a parameter stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Place {
    /// The message that makes the request.
    Request(FrameType),
    RequestUpdate(FrameType),
    /// SUBSCRIBE_OK, FETCH_OK, or REQUEST_OK to the others.
    RequestOk(FrameType),
    RequestUpdateOk(FrameType),
    PublishStateNotify,
    /// Inside FILL_PARAMETERS.
    InFillParameters,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TrackRequestParamKey {
    ObjectDeliveryTimeout,
    AuthorizationToken,
    RendezvousTimeout,
    SubgroupDeliveryTimeout,
    Expires,
    LargestObject,
    FillTimeout,
    Forward,
    SubscriberPriority,
    /// SUBSCRIPTION_FILTER at 18.
    LocationFilter,
    GroupOrder,
    FillParameters,
    SubgroupFilter,
    ObjectIdFilter,
    PriorityFilter,
    ObjectPropertyFilter,
    TrackPropertyFilter,
    NewGroupRequest,
    TrackNamespacePrefix,
    IncludeProperties,
}

impl TrackRequestParamKey {
    /// In the order in which they are sent.
    pub(crate) const ALL: [(u64, Self); 20] = {
        use TrackRequestParamKey::*;
        [
            (0x02, ObjectDeliveryTimeout),
            (0x03, AuthorizationToken),
            (0x04, RendezvousTimeout),
            (0x06, SubgroupDeliveryTimeout),
            (0x08, Expires),
            (0x09, LargestObject),
            (0x0A, FillTimeout),
            (0x10, Forward),
            (0x20, SubscriberPriority),
            (0x21, LocationFilter),
            (0x22, GroupOrder),
            (0x23, FillParameters),
            (0x25, SubgroupFilter),
            (0x26, ObjectIdFilter),
            (0x27, PriorityFilter),
            (0x28, ObjectPropertyFilter),
            (0x29, TrackPropertyFilter),
            (0x32, NewGroupRequest),
            (0x34, TrackNamespacePrefix),
            (0x35, IncludeProperties),
        ]
    };

    fn from_wire(value: u64) -> Option<Self> {
        let index = Self::ALL.iter().position(|(wire, _)| *wire == value)?;
        Some(Self::ALL[index].1)
    }

    fn may_repeat(self) -> bool {
        self == Self::AuthorizationToken || self.range_filter().is_some()
    }

    fn range_filter(self) -> Option<RangeFilterType> {
        Some(match self {
            Self::SubgroupFilter => RangeFilterType::Subgroup,
            Self::ObjectIdFilter => RangeFilterType::ObjectId,
            Self::PriorityFilter => RangeFilterType::Priority,
            Self::ObjectPropertyFilter => RangeFilterType::ObjectProperty,
            Self::TrackPropertyFilter => RangeFilterType::TrackProperty,
            _ => return None,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Allowed {
    Yes,
    /// The draft is not clear: accept it, never send it.
    Unclear,
    No,
}

/// The only place that knows which parameter may stand where.
pub(crate) fn is_param_allowed(
    version: Version,
    param: TrackRequestParamKey,
    place: Place,
) -> Allowed {
    use {FrameType::*, Place::*, TrackRequestParamKey as Key};
    let v22 = version == Version::Draft22;
    let subscription = matches!(place, RequestUpdate(Subscribe | Publish));
    // The subscriber's settings for a PUBLISHed track.
    let settings = place
        == if v22 {
            Request(Publish)
        } else {
            RequestOk(Publish)
        };
    let subscribe = place == Request(Subscribe);
    let fill = v22 && place == InFillParameters;
    let yes = match param {
        Key::ObjectDeliveryTimeout | Key::SubgroupDeliveryTimeout => {
            subscribe || settings || subscription || (!v22 && matches!(place, RequestUpdate(_)))
        }
        Key::AuthorizationToken => matches!(place, Request(_) | RequestUpdate(_)),
        Key::RendezvousTimeout => subscribe,
        Key::FillTimeout => fill || place == Request(Fetch),
        Key::Expires => match place {
            Request(Publish) | RequestOk(Subscribe | Publish) | RequestUpdateOk(_) => true,
            RequestOk(PublishNamespace | SubscribeNamespace | SubscribeTracks) => v22,
            _ => false,
        },
        Key::LargestObject => match place {
            Request(Publish) | RequestOk(Subscribe | TrackStatus) | RequestUpdateOk(_) => true,
            PublishStateNotify => v22,
            _ => false,
        },
        Key::Forward => match place {
            Request(Subscribe | Publish | SubscribeTracks) => true,
            RequestUpdate(SubscribeTracks) | PublishStateNotify => v22,
            _ => subscription || settings,
        },
        Key::SubscriberPriority => {
            subscribe
                || settings
                || subscription
                || fill
                || matches!(place, Request(Fetch) | RequestUpdate(Fetch))
        }
        Key::LocationFilter => {
            subscribe
                || settings
                || subscription
                || fill
                || (v22 && matches!(place, Request(Fetch) | PublishStateNotify))
        }
        Key::GroupOrder => {
            subscribe
                || settings
                || fill
                || place == Request(Fetch)
                || (v22 && place == Request(SubscribeTracks))
        }
        Key::FillParameters => v22 && (subscribe || subscription),
        Key::SubgroupFilter
        | Key::ObjectIdFilter
        | Key::PriorityFilter
        | Key::ObjectPropertyFilter => {
            fill || (v22
                && (subscription || matches!(place, Request(Subscribe | Fetch | SubscribeTracks))))
        }
        Key::TrackPropertyFilter => {
            v22 && matches!(
                place,
                Request(SubscribeTracks) | RequestUpdate(SubscribeTracks)
            )
        }
        Key::NewGroupRequest => subscribe || subscription || (!v22 && settings),
        Key::TrackNamespacePrefix => {
            matches!(place, RequestUpdate(SubscribeNamespace | SubscribeTracks))
        }
        Key::IncludeProperties => {
            v22 && matches!(
                place,
                Request(Subscribe | TrackStatus | Fetch | SubscribeTracks)
            )
        }
    };
    if yes {
        Allowed::Yes
    } else if place == Request(SubscribeTracks) {
        // Draft 22 says that SUBSCRIBE's parameters are valid here "unless
        // stated", but lists only a few. moxygen sends some at 18 too.
        match is_param_allowed(version, param, Request(Subscribe)) {
            Allowed::No => Allowed::No,
            _ => Allowed::Unclear,
        }
    } else {
        Allowed::No
    }
}

/// Parameters that only help the peer. They are left out where the version does
/// not have them.
fn is_hint(param: TrackRequestParamKey, place: Place) -> bool {
    use FrameType::*;
    match param {
        TrackRequestParamKey::IncludeProperties => true,
        TrackRequestParamKey::Expires => matches!(
            place,
            Place::RequestOk(PublishNamespace | SubscribeNamespace | SubscribeTracks)
        ),
        _ => false,
    }
}

// ---------------------------------------------------------------------------
// Parameters

/// Every parameter that a message can have. The messages take theirs from here.
#[derive(Debug, Clone, Default)]
struct Params {
    object_delivery_timeout: Option<Duration>,
    auth_tokens: Vec<AuthToken>,
    rendezvous_timeout: Option<Duration>,
    subgroup_delivery_timeout: Option<Duration>,
    expires: Option<Duration>,
    largest: Option<AbsoluteLocation>,
    fill_timeout: Option<Duration>,
    forward: Option<bool>,
    priority: Option<u8>,
    filter: Option<LocationFilter>,
    group_order: Option<GroupOrder>,
    fill: Option<FillParameters>,
    range_filters: Vec<RangeFilter>,
    new_group_request: Option<u64>,
    track_namespace_prefix: Option<TrackNamespace>,
    include_properties: Option<bool>,
}

macro_rules! message_params {
    ($($type:ident { $($field:ident),* $(,)? })*) => {
        $(
            impl From<$type> for Params {
                fn from(p: $type) -> Self {
                    Self { $($field: p.$field,)* ..Self::default() }
                }
            }
            impl From<Params> for $type {
                fn from(p: Params) -> Self {
                    Self { $($field: p.$field,)* }
                }
            }
        )*
    };
}
message_params! {
    SubscribeParameters {
        filter, forward, priority, group_order, object_delivery_timeout,
        subgroup_delivery_timeout, rendezvous_timeout, fill, new_group_request,
        include_properties, range_filters, auth_tokens,
    }
    PublishParameters {
        filter, forward, priority, group_order, object_delivery_timeout,
        subgroup_delivery_timeout, auth_tokens,
    }
    PublishOkParameters {
        filter, forward, priority, group_order, object_delivery_timeout,
        subgroup_delivery_timeout, new_group_request,
    }
    FetchParameters {
        filter, priority, group_order, fill_timeout, include_properties, range_filters,
        auth_tokens,
    }
    TrackStatusParameters { include_properties, auth_tokens }
    SubscribeTracksParameters {
        forward, group_order, include_properties, range_filters, auth_tokens, filter, priority,
        object_delivery_timeout, subgroup_delivery_timeout, rendezvous_timeout, fill,
        new_group_request,
    }
    RequestUpdateParameters {
        filter, forward, priority, object_delivery_timeout, subgroup_delivery_timeout, fill,
        new_group_request, track_namespace_prefix, range_filters, auth_tokens,
    }
    FillParameters { filter, priority, group_order, fill_timeout, range_filters }
    PublishStateNotify { largest, forward, filter }
    RequestUpdateOk { largest, expires }
    PublishNamespaceOk { expires }
    SubscribeNamespaceOk { expires }
    SubscribeTracksOk { expires }
}

/// Reads a number of parameters and the parameters (9.20).
fn parse_params(cursor: &mut Cursor<'_>, version: Version, place: Place) -> ParseResult<Params> {
    let mut params = Params::default();
    let mut previous: Option<u64> = None;
    // Each one takes a byte or more, so a false number ends in an underflow.
    for _ in 0..cursor.varint()? {
        let wire = previous
            .unwrap_or(0)
            .checked_add(cursor.varint()?)
            .ok_or(ParseError::violation("a parameter type is over 2^64 - 1"))?;
        let key = TrackRequestParamKey::from_wire(wire)
            .ok_or(ParseError::violation("unknown parameter"))?;
        if is_param_allowed(version, key, place) == Allowed::No {
            return Err(ParseError::violation(
                "a parameter is not allowed in this message",
            ));
        }
        if previous == Some(wire) && !key.may_repeat() {
            return Err(ParseError::violation("a parameter is there twice"));
        }
        previous = Some(wire);
        params.parse_value(cursor, version, key)?;
    }
    Ok(params)
}

impl Params {
    fn parse_value(
        &mut self,
        cursor: &mut Cursor<'_>,
        version: Version,
        key: TrackRequestParamKey,
    ) -> ParseResult<()> {
        use TrackRequestParamKey as Key;
        match key {
            Key::ObjectDeliveryTimeout => {
                self.object_delivery_timeout = Some(parse_millis(cursor)?);
            }
            Key::SubgroupDeliveryTimeout => {
                self.subgroup_delivery_timeout = Some(parse_millis(cursor)?);
            }
            Key::RendezvousTimeout => self.rendezvous_timeout = Some(parse_millis(cursor)?),
            Key::FillTimeout => self.fill_timeout = Some(parse_millis(cursor)?),
            // 0 says the same as no parameter.
            Key::Expires => {
                self.expires = Some(parse_millis(cursor)?).filter(|expires| !expires.is_zero());
            }
            Key::AuthorizationToken => {
                self.auth_tokens
                    .push(parse_auth_token(&cursor.length_prefixed()?)?);
            }
            Key::LargestObject => self.largest = Some(parse_location(cursor)?),
            Key::Forward => self.forward = Some(parse_flag(cursor, "FORWARD is not 0 or 1")?),
            Key::IncludeProperties => {
                self.include_properties =
                    Some(parse_flag(cursor, "INCLUDE_PROPERTIES is not 0 or 1")?);
            }
            Key::SubscriberPriority => self.priority = Some(cursor.u8()?),
            Key::GroupOrder => {
                self.group_order = Some(match cursor.u8()? {
                    1 => GroupOrder::OldestFirst,
                    2 => GroupOrder::NewestFirst,
                    _ => return Err(ParseError::violation("GROUP_ORDER is not 1 or 2")),
                });
            }
            Key::LocationFilter => {
                self.filter = Some(match version {
                    Version::Draft18 => {
                        let value = cursor.length_prefixed()?;
                        parse_all(&value, parse_subscription_filter)?.into()
                    }
                    Version::Draft22 => parse_location_filter(cursor)?,
                });
            }
            Key::FillParameters => {
                let value = cursor.length_prefixed()?;
                let params = parse_all(&value, |cursor| {
                    parse_params(cursor, version, Place::InFillParameters)
                })?;
                self.fill = Some(params.into());
            }
            Key::SubgroupFilter
            | Key::ObjectIdFilter
            | Key::PriorityFilter
            | Key::ObjectPropertyFilter
            | Key::TrackPropertyFilter => {
                let value = cursor.length_prefixed()?;
                self.range_filters.extend(
                    key.range_filter()
                        .map(|filter_type| RangeFilter { filter_type, value }),
                );
            }
            Key::NewGroupRequest => self.new_group_request = Some(cursor.varint()?),
            // Both drafts put no length before the namespace. moxygen writes one
            // at 18, so it does not understand ours, nor we its.
            Key::TrackNamespacePrefix => {
                self.track_namespace_prefix = Some(parse_track_namespace(cursor)?);
            }
        }
        Ok(())
    }

    /// The values that are there, each encoded, in the order of `Key::ALL`.
    fn encode_values(self, version: Version) -> Result<Vec<(usize, BytesMut)>, Error> {
        use TrackRequestParamKey as Key;
        let mut values = Vec::new();
        for (index, (_, key)) in Key::ALL.iter().enumerate() {
            let mut add = |write: &dyn Fn(&mut BytesMut) -> WriteResult| {
                let mut value = BytesMut::new();
                write(&mut value)?;
                values.push((index, value));
                Ok::<_, Error>(())
            };
            let millis = match key {
                Key::ObjectDeliveryTimeout => self.object_delivery_timeout,
                Key::SubgroupDeliveryTimeout => self.subgroup_delivery_timeout,
                Key::RendezvousTimeout => self.rendezvous_timeout,
                Key::FillTimeout => self.fill_timeout,
                Key::Expires => self.expires,
                _ => None,
            };
            if let Some(millis) = millis {
                add(&|buf| {
                    write_varint(buf, to_millis(millis));
                    Ok(())
                })?;
            }
            let byte = match key {
                Key::Forward => self.forward.map(u8::from),
                Key::IncludeProperties => self.include_properties.map(u8::from),
                Key::SubscriberPriority => self.priority,
                Key::GroupOrder => self.group_order.map(|order| match order {
                    GroupOrder::OldestFirst => 1,
                    GroupOrder::NewestFirst => 2,
                }),
                _ => None,
            };
            if let Some(byte) = byte {
                add(&|buf| {
                    buf.put_u8(byte);
                    Ok(())
                })?;
            }
            match key {
                Key::AuthorizationToken => {
                    for token in &self.auth_tokens {
                        add(&|buf| {
                            write_length_prefixed(buf, &encode_auth_token(token));
                            Ok(())
                        })?;
                    }
                }
                Key::LargestObject => {
                    if let Some(largest) = self.largest {
                        add(&|buf| {
                            write_location(buf, largest);
                            Ok(())
                        })?;
                    }
                }
                Key::LocationFilter => {
                    if let Some(filter) = self.filter {
                        add(&|buf| match version {
                            Version::Draft18 => write_subscription_filter(buf, filter),
                            Version::Draft22 => write_location_filter(buf, filter),
                        })?;
                    }
                }
                Key::FillParameters => {
                    if let Some(fill) = &self.fill {
                        add(&|buf| {
                            let mut value = BytesMut::new();
                            let place = Place::InFillParameters;
                            write_params(&mut value, version, place, fill.clone().into())?;
                            write_length_prefixed(buf, &value);
                            Ok(())
                        })?;
                    }
                }
                Key::NewGroupRequest => {
                    if let Some(group) = self.new_group_request {
                        add(&|buf| {
                            write_varint(buf, group);
                            Ok(())
                        })?;
                    }
                }
                Key::TrackNamespacePrefix => {
                    if let Some(prefix) = &self.track_namespace_prefix {
                        add(&|buf| write_track_namespace(buf, prefix))?;
                    }
                }
                _ => {
                    for filter in &self.range_filters {
                        if key.range_filter() == Some(filter.filter_type) {
                            add(&|buf| {
                                write_length_prefixed(buf, &filter.value);
                                Ok(())
                            })?;
                        }
                    }
                }
            }
        }
        Ok(values)
    }
}

fn write_params(buf: &mut BytesMut, version: Version, place: Place, params: Params) -> WriteResult {
    let mut values = params.encode_values(version)?;
    let mut result = Ok(());
    values.retain(|(index, _)| {
        let (_, key) = TrackRequestParamKey::ALL[*index];
        let allowed = |version| is_param_allowed(version, key, place) == Allowed::Yes;
        if allowed(version) {
            return true;
        }
        let elsewhere = Version::ALL.iter().any(|version| allowed(*version));
        if !(elsewhere && is_hint(key, place)) {
            result = Err(if elsewhere {
                Error::NotSupported("a parameter of this message")
            } else {
                api_error("a parameter is not allowed in this message")
            });
        }
        false
    });
    result?;
    write_varint(buf, values.len() as u64);
    let mut previous = 0;
    for (index, value) in values {
        let (wire, _) = TrackRequestParamKey::ALL[index];
        write_varint(buf, wire - previous);
        buf.put_slice(&value);
        previous = wire;
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Fields

/// Reads a value that must fill `data`.
fn parse_all<T>(
    data: &Bytes,
    parse: impl FnOnce(&mut Cursor<'_>) -> ParseResult<T>,
) -> ParseResult<T> {
    let mut cursor = Cursor::new(data);
    let value = parse(&mut cursor).map_err(ParseError::or_too_short)?;
    if cursor.is_empty() {
        Ok(value)
    } else {
        Err(ParseError::violation("a length is larger than its content"))
    }
}

fn parse_millis(cursor: &mut Cursor<'_>) -> ParseResult<Duration> {
    Ok(Duration::from_millis(cursor.varint()?))
}

/// Rounds up, since 0 has a meaning of its own.
fn to_millis(duration: Duration) -> u64 {
    let millis = duration.as_nanos().div_ceil(1_000_000);
    u64::try_from(millis).unwrap_or(u64::MAX)
}

fn parse_flag(cursor: &mut Cursor<'_>, reason: &'static str) -> ParseResult<bool> {
    match cursor.u8()? {
        0 => Ok(false),
        1 => Ok(true),
        _ => Err(ParseError::violation(reason)),
    }
}

fn parse_location(cursor: &mut Cursor<'_>) -> ParseResult<AbsoluteLocation> {
    Ok(AbsoluteLocation::new(cursor.varint()?, cursor.varint()?))
}

fn write_location(buf: &mut BytesMut, location: AbsoluteLocation) {
    write_varint(buf, location.group);
    write_varint(buf, location.object);
}

fn parse_end_group(cursor: &mut Cursor<'_>, start: AbsoluteLocation) -> ParseResult<u64> {
    start
        .group
        .checked_add(cursor.varint()?)
        .ok_or(ParseError::violation("a filter ends after group 2^64 - 1"))
}

fn end_group_delta(start: AbsoluteLocation, end_group: u64) -> Result<u64, Error> {
    end_group
        .checked_sub(start.group)
        .ok_or(api_error("a filter ends before it starts"))
}

/// LOCATION_FILTER (9.20.9).
fn parse_location_filter(cursor: &mut Cursor<'_>) -> ParseResult<LocationFilter> {
    let filter_type = cursor.varint()?;
    Ok(match filter_type {
        0 => LocationFilter::None,
        1 => LocationFilter::RelativeStart(cursor.varint()?),
        2 => LocationFilter::AbsoluteStart(parse_location(cursor)?),
        3 => {
            let start = parse_location(cursor)?;
            let end_group = parse_end_group(cursor, start)?;
            LocationFilter::AbsoluteStartGroupEnd { start, end_group }
        }
        4 => {
            let start = parse_location(cursor)?;
            let end_group = parse_end_group(cursor, start)?;
            let end = AbsoluteLocation::new(end_group, cursor.varint()?);
            LocationFilter::AbsoluteRange { start, end }
        }
        5 => LocationFilter::NextObject,
        _ => return Err(ParseError::violation("unknown type of location filter")),
    })
}

fn write_location_filter(buf: &mut BytesMut, filter: LocationFilter) -> WriteResult {
    match filter {
        LocationFilter::None => write_varint(buf, 0),
        LocationFilter::RelativeStart(groups) => {
            write_varint(buf, 1);
            write_varint(buf, groups);
        }
        LocationFilter::AbsoluteStart(start) => {
            write_varint(buf, 2);
            write_location(buf, start);
        }
        LocationFilter::AbsoluteStartGroupEnd { start, end_group } => {
            write_varint(buf, 3);
            write_location(buf, start);
            write_varint(buf, end_group_delta(start, end_group)?);
        }
        LocationFilter::AbsoluteRange { start, end } => {
            write_varint(buf, 4);
            write_location(buf, start);
            write_varint(buf, end_group_delta(start, end.group)?);
            write_varint(buf, end.object);
        }
        LocationFilter::NextObject => write_varint(buf, 5),
    }
    Ok(())
}

/// SUBSCRIPTION_FILTER, the one of draft 18 (5.1.2).
fn parse_subscription_filter(cursor: &mut Cursor<'_>) -> ParseResult<SubscriptionFilter> {
    let filter_type = cursor.varint()?;
    Ok(match filter_type {
        1 => SubscriptionFilter::NextGroupStart,
        2 => SubscriptionFilter::LargestObject,
        3 => SubscriptionFilter::AbsoluteStart(parse_location(cursor)?),
        4 => {
            let start = parse_location(cursor)?;
            let end_group = parse_end_group(cursor, start)?;
            SubscriptionFilter::AbsoluteRange { start, end_group }
        }
        _ => return Err(ParseError::violation("unknown type of subscription filter")),
    })
}

fn write_subscription_filter(buf: &mut BytesMut, filter: LocationFilter) -> WriteResult {
    let mut value = BytesMut::new();
    match compat18::to_subscription_filter(filter)
        .ok_or(Error::NotSupported("this location filter"))?
    {
        SubscriptionFilter::NextGroupStart => write_varint(&mut value, 1),
        SubscriptionFilter::LargestObject => write_varint(&mut value, 2),
        SubscriptionFilter::AbsoluteStart(start) => {
            write_varint(&mut value, 3);
            write_location(&mut value, start);
        }
        SubscriptionFilter::AbsoluteRange { start, end_group } => {
            write_varint(&mut value, 4);
            write_location(&mut value, start);
            write_varint(&mut value, end_group_delta(start, end_group)?);
        }
    }
    write_length_prefixed(buf, &value);
    Ok(())
}

fn parse_track_namespace(cursor: &mut Cursor<'_>) -> ParseResult<TrackNamespace> {
    let count = cursor.varint()?;
    if count > MAX_NAMESPACE_FIELDS as u64 {
        return Err(ParseError::violation("a namespace has over 32 fields"));
    }
    let mut fields = Vec::with_capacity(count as usize);
    let mut total = 0;
    for _ in 0..count {
        let len = cursor.varint()?;
        if len == 0 {
            return Err(ParseError::violation("a namespace has an empty field"));
        }
        total = len.saturating_add(total);
        if total > MAX_FULL_TRACK_NAME_LENGTH as u64 {
            return Err(ParseError::violation("a namespace is over 4,096 bytes"));
        }
        fields.push(cursor.bytes(len)?);
    }
    Ok(TrackNamespace(fields))
}

fn namespace_length(namespace: &TrackNamespace) -> usize {
    namespace.0.iter().map(Bytes::len).sum()
}

/// 8.7, 2.4.1. `track_name`: its length.
pub(crate) fn is_name_too_long(namespace: &TrackNamespace, track_name: usize) -> bool {
    namespace.0.len() > MAX_NAMESPACE_FIELDS
        || namespace_length(namespace) + track_name > MAX_FULL_TRACK_NAME_LENGTH
}

fn write_track_namespace(buf: &mut BytesMut, namespace: &TrackNamespace) -> WriteResult {
    let fields = &namespace.0;
    if fields.len() > MAX_NAMESPACE_FIELDS
        || fields.iter().any(Bytes::is_empty)
        || namespace_length(namespace) > MAX_FULL_TRACK_NAME_LENGTH
    {
        return Err(api_error(
            "a namespace has an empty field, over 32 fields or over 4,096 bytes",
        ));
    }
    write_varint(buf, fields.len() as u64);
    for field in fields {
        write_length_prefixed(buf, field);
    }
    Ok(())
}

fn parse_full_track_name(cursor: &mut Cursor<'_>) -> ParseResult<FullTrackName> {
    let track_namespace = parse_track_namespace(cursor)?;
    let track_name = cursor.length_prefixed()?;
    if namespace_length(&track_namespace) + track_name.len() > MAX_FULL_TRACK_NAME_LENGTH {
        return Err(ParseError::violation("a track name is over 4,096 bytes"));
    }
    Ok(FullTrackName {
        track_namespace,
        track_name,
    })
}

fn write_full_track_name(
    buf: &mut BytesMut,
    track_namespace: &TrackNamespace,
    track_name: &Bytes,
) -> WriteResult {
    if namespace_length(track_namespace) + track_name.len() > MAX_FULL_TRACK_NAME_LENGTH {
        return Err(api_error("a track name is over 4,096 bytes"));
    }
    write_track_namespace(buf, track_namespace)?;
    write_length_prefixed(buf, track_name);
    Ok(())
}

/// Bytes that are not UTF-8 are replaced: the text is only for people.
fn parse_reason(cursor: &mut Cursor<'_>) -> ParseResult<String> {
    let len = cursor.varint()?;
    if len > MAX_REASON_LENGTH as u64 {
        return Err(ParseError::violation("a reason is over 1,024 bytes"));
    }
    Ok(String::from_utf8_lossy(cursor.slice(len)?).into_owned())
}

fn write_reason(buf: &mut BytesMut, reason: &str) {
    let mut len = reason.len().min(MAX_REASON_LENGTH);
    while !reason.is_char_boundary(len) {
        len -= 1;
    }
    write_length_prefixed(buf, &reason.as_bytes()[..len]);
}

fn parse_string(bytes: &[u8], error: ParseError) -> ParseResult<String> {
    match std::str::from_utf8(bytes) {
        Ok(string) => Ok(string.to_owned()),
        Err(_) => Err(error),
    }
}

fn parse_uri(cursor: &mut Cursor<'_>) -> ParseResult<String> {
    let len = cursor.varint()?;
    if len > MAX_URI_LENGTH as u64 {
        return Err(ParseError::violation("a URI is over 8,192 bytes"));
    }
    parse_string(
        cursor.slice(len)?,
        ParseError::violation("a URI is not UTF-8"),
    )
}

fn write_uri(buf: &mut BytesMut, uri: &str) -> WriteResult {
    if uri.len() > MAX_URI_LENGTH {
        return Err(api_error("a URI is over 8,192 bytes"));
    }
    write_length_prefixed(buf, uri.as_bytes());
    Ok(())
}

/// The Token structure (8.9). `data` holds nothing else.
fn parse_auth_token(data: &Bytes) -> ParseResult<AuthToken> {
    let parse = |cursor: &mut Cursor<'_>| {
        let token = match cursor.varint()? {
            0 => AuthToken::Delete {
                alias: cursor.varint()?,
            },
            1 => AuthToken::Register {
                alias: cursor.varint()?,
                token_type: cursor.varint()?,
                token_value: cursor.rest(),
            },
            2 => AuthToken::UseAlias {
                alias: cursor.varint()?,
            },
            3 => AuthToken::UseValue {
                token_type: cursor.varint()?,
                token_value: cursor.rest(),
            },
            _ => return Err(ParseError::Underflow),
        };
        Ok(token)
    };
    let mut cursor = Cursor::new(data);
    match parse(&mut cursor) {
        Ok(token) if cursor.is_empty() => Ok(token),
        _ => Err(ParseError::formatting("bad authorization token")),
    }
}

fn encode_auth_token(token: &AuthToken) -> Bytes {
    let mut buf = BytesMut::new();
    let (integers, value): (&[u64], &[u8]) = match token {
        AuthToken::Delete { alias } => (&[0, *alias], &[]),
        AuthToken::Register {
            alias,
            token_type,
            token_value,
        } => (&[1, *alias, *token_type], token_value),
        AuthToken::UseAlias { alias } => (&[2, *alias], &[]),
        AuthToken::UseValue {
            token_type,
            token_value,
        } => (&[3, *token_type], token_value),
    };
    for integer in integers {
        write_varint(&mut buf, *integer);
    }
    buf.put_slice(value);
    buf.freeze()
}

/// The properties of a track, up to the end of the message. Only errors that
/// concern the session are found here: see `TrackProperties::parse`.
fn parse_extensions(cursor: &mut Cursor<'_>) -> ParseResult<Extensions> {
    let extensions = cursor.rest();
    let _ = TrackProperties::parse(&extensions)?;
    Ok(extensions)
}

// ---------------------------------------------------------------------------
// Control messages

/// One control message, with what only the wire has: Request IDs, Track Aliases
/// and the number of streams.
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(clippy::large_enum_variant)] // Never stored.
pub(crate) enum Frame {
    Setup(Setup),
    /// `request_id` is there at 18, on the control stream only.
    Goaway {
        goaway: Goaway,
        request_id: Option<u64>,
    },

    Subscribe {
        request_id: u64,
        subscribe: SubscribeRequest,
    },
    Publish {
        request_id: u64,
        track_alias: u64,
        publish: PublishRequest,
    },
    Fetch {
        request_id: u64,
        fetch: Fetch,
    },
    /// Draft 18 only. The track is that of the other request.
    JoiningFetch {
        request_id: u64,
        joining_request_id: u64,
        start: JoiningStart,
        params: FetchParameters,
    },
    TrackStatus {
        request_id: u64,
        track_status: TrackStatus,
    },
    PublishNamespace {
        request_id: u64,
        publish_namespace: PublishNamespace,
    },
    SubscribeNamespace {
        request_id: u64,
        subscribe_namespace: SubscribeNamespace,
    },
    SubscribeTracks {
        request_id: u64,
        subscribe_tracks: SubscribeTracks,
    },
    /// Changes the request of its stream.
    RequestUpdate {
        request_id: u64,
        params: RequestUpdateParameters,
    },

    SubscribeOk {
        track_alias: u64,
        subscribe_ok: SubscribeOk,
    },
    FetchOk(FetchOk),
    // REQUEST_OK, by what it answers.
    PublishOk(PublishOk),
    TrackStatusOk(TrackStatusOk),
    PublishNamespaceOk(PublishNamespaceOk),
    SubscribeNamespaceOk(SubscribeNamespaceOk),
    SubscribeTracksOk(SubscribeTracksOk),
    RequestUpdateOk(RequestUpdateOk),
    RequestError(RequestError),

    /// `None`: the publisher does not know how many streams it opened.
    PublishDone {
        stream_count: Option<u64>,
        publish_done: PublishDone,
    },
    PublishStateNotify(PublishStateNotify),
    Namespace(Namespace),
    NamespaceDone(NamespaceDone),
    PublishBlocked(PublishBlocked),
}

impl Frame {
    /// What a message that starts a request asks for, and its Request ID.
    pub(crate) fn request(&self) -> Option<(FrameType, u64)> {
        Some(match *self {
            Frame::Subscribe { request_id, .. } => (FrameType::Subscribe, request_id),
            Frame::Publish { request_id, .. } => (FrameType::Publish, request_id),
            Frame::Fetch { request_id, .. } | Frame::JoiningFetch { request_id, .. } => {
                (FrameType::Fetch, request_id)
            }
            Frame::TrackStatus { request_id, .. } => (FrameType::TrackStatus, request_id),
            Frame::PublishNamespace { request_id, .. } => (FrameType::PublishNamespace, request_id),
            Frame::SubscribeNamespace { request_id, .. } => {
                (FrameType::SubscribeNamespace, request_id)
            }
            Frame::SubscribeTracks { request_id, .. } => (FrameType::SubscribeTracks, request_id),
            _ => return None,
        })
    }

    /// What a request is about. `None`: it is no request, or it names another one.
    pub(crate) fn track_namespace(&self) -> Option<&TrackNamespace> {
        Some(match self {
            Frame::Subscribe { subscribe, .. } => &subscribe.full_track_name.track_namespace,
            Frame::Publish { publish, .. } => &publish.full_track_name.track_namespace,
            Frame::Fetch { fetch, .. } => &fetch.full_track_name.track_namespace,
            Frame::TrackStatus { track_status, .. } => {
                &track_status.full_track_name.track_namespace
            }
            Frame::PublishNamespace {
                publish_namespace, ..
            } => &publish_namespace.track_namespace,
            Frame::SubscribeNamespace {
                subscribe_namespace,
                ..
            } => &subscribe_namespace.track_namespace_prefix,
            Frame::SubscribeTracks {
                subscribe_tracks, ..
            } => &subscribe_tracks.track_namespace_prefix,
            _ => return None,
        })
    }
}

/// What the stream of a message is for. Some messages cannot be read without it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StreamContext {
    /// The control stream, or a request stream that has had no message yet.
    None,
    /// The stream of such a request.
    Request {
        request: FrameType,
        /// The next REQUEST_OK answers a REQUEST_UPDATE, not the request.
        update: bool,
    },
}

/// A message whose body has not been read yet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RawFrame {
    pub(crate) frame_type: u64,
    pub(crate) body: Bytes,
}

/// With all bytes of the message. `Underflow`: wait for more.
pub(crate) fn parse_raw_frame(cursor: &mut Cursor<'_>) -> ParseResult<(RawFrame, Bytes)> {
    let start = cursor.position();
    let frame_type = cursor.varint()?;
    let len = cursor.u16()?;
    cursor.slice(len.into())?;
    let message = cursor.bytes_since(start);
    let body = message.slice(message.len() - usize::from(len)..);
    Ok((RawFrame { frame_type, body }, message))
}

/// The error is never `Underflow`.
pub(crate) fn parse_frame(
    version: Version,
    context: StreamContext,
    frame: &RawFrame,
) -> ParseResult<Frame> {
    let mut cursor = Cursor::new(&frame.body);
    let parsed = parse_body(&mut cursor, version, context, frame.frame_type)
        .map_err(ParseError::or_too_short)?;
    if cursor.is_empty() {
        Ok(parsed)
    } else {
        Err(ParseError::violation(
            "a message is longer than its content",
        ))
    }
}

fn parse_body(
    cursor: &mut Cursor<'_>,
    version: Version,
    context: StreamContext,
    frame_type: u64,
) -> ParseResult<Frame> {
    use FrameType as T;
    Ok(match frame_type {
        wire::SETUP => Frame::Setup(parse_setup(cursor, version)?),
        wire::GOAWAY => {
            let new_session_uri = parse_uri(cursor)?;
            let timeout = Some(parse_millis(cursor)?).filter(|timeout| !timeout.is_zero());
            let has_id = version == Version::Draft18 && context == StreamContext::None;
            Frame::Goaway {
                goaway: Goaway {
                    new_session_uri,
                    timeout,
                },
                request_id: has_id.then(|| cursor.varint()).transpose()?,
            }
        }
        wire::SUBSCRIBE => Frame::Subscribe {
            request_id: cursor.varint()?,
            subscribe: SubscribeRequest {
                full_track_name: parse_full_track_name(cursor)?,
                params: parse_params(cursor, version, Place::Request(T::Subscribe))?.into(),
            },
        },
        wire::PUBLISH => {
            let request_id = cursor.varint()?;
            let full_track_name = parse_full_track_name(cursor)?;
            let track_alias = cursor.varint()?;
            let params = parse_params(cursor, version, Place::Request(T::Publish))?;
            Frame::Publish {
                request_id,
                track_alias,
                publish: PublishRequest {
                    full_track_name,
                    largest: params.largest,
                    expires: params.expires,
                    params: params.into(),
                    extensions: parse_extensions(cursor)?,
                },
            }
        }
        wire::FETCH => parse_fetch(cursor, version)?,
        wire::TRACK_STATUS => Frame::TrackStatus {
            request_id: cursor.varint()?,
            track_status: TrackStatus {
                full_track_name: parse_full_track_name(cursor)?,
                params: parse_params(cursor, version, Place::Request(T::TrackStatus))?.into(),
            },
        },
        wire::PUBLISH_NAMESPACE => Frame::PublishNamespace {
            request_id: cursor.varint()?,
            publish_namespace: PublishNamespace {
                track_namespace: parse_track_namespace(cursor)?,
                auth_tokens: parse_params(cursor, version, Place::Request(T::PublishNamespace))?
                    .auth_tokens,
            },
        },
        wire::SUBSCRIBE_NAMESPACE => Frame::SubscribeNamespace {
            request_id: cursor.varint()?,
            subscribe_namespace: SubscribeNamespace {
                track_namespace_prefix: parse_track_namespace(cursor)?,
                auth_tokens: parse_params(cursor, version, Place::Request(T::SubscribeNamespace))?
                    .auth_tokens,
            },
        },
        wire::SUBSCRIBE_TRACKS => Frame::SubscribeTracks {
            request_id: cursor.varint()?,
            subscribe_tracks: SubscribeTracks {
                track_namespace_prefix: parse_track_namespace(cursor)?,
                params: parse_params(cursor, version, Place::Request(T::SubscribeTracks))?.into(),
            },
        },
        wire::REQUEST_UPDATE => {
            let StreamContext::Request { request, .. } = context else {
                return Err(ParseError::violation("REQUEST_UPDATE without a request"));
            };
            Frame::RequestUpdate {
                request_id: cursor.varint()?,
                params: parse_params(cursor, version, Place::RequestUpdate(request))?.into(),
            }
        }
        wire::SUBSCRIBE_OK => {
            let track_alias = cursor.varint()?;
            let params = parse_params(cursor, version, Place::RequestOk(T::Subscribe))?;
            Frame::SubscribeOk {
                track_alias,
                subscribe_ok: SubscribeOk {
                    largest: params.largest,
                    expires: params.expires,
                    extensions: parse_extensions(cursor)?,
                },
            }
        }
        wire::FETCH_OK => {
            let end_of_track = parse_flag(cursor, "End Of Track is not 0 or 1")?;
            let end = parse_location(cursor)?;
            parse_params(cursor, version, Place::RequestOk(T::Fetch))?;
            Frame::FetchOk(FetchOk {
                end_location: match version {
                    Version::Draft18 => compat18::to_inclusive(end),
                    Version::Draft22 => end,
                },
                end_of_track,
                extensions: parse_extensions(cursor)?,
            })
        }
        wire::REQUEST_OK => {
            let StreamContext::Request { request, update } = context else {
                return Err(ParseError::violation("REQUEST_OK without a request"));
            };
            let place = if update {
                Place::RequestUpdateOk(request)
            } else {
                Place::RequestOk(request)
            };
            let params = parse_params(cursor, version, place)?;
            match request {
                _ if update => Frame::RequestUpdateOk(params.into()),
                T::Publish => Frame::PublishOk(PublishOk {
                    expires: params.expires,
                    params: params.into(),
                }),
                T::TrackStatus => Frame::TrackStatusOk(TrackStatusOk {
                    largest: params.largest,
                    track_properties: parse_extensions(cursor)?,
                }),
                T::PublishNamespace => Frame::PublishNamespaceOk(params.into()),
                T::SubscribeNamespace => Frame::SubscribeNamespaceOk(params.into()),
                T::SubscribeTracks => Frame::SubscribeTracksOk(params.into()),
                T::Subscribe | T::Fetch => {
                    return Err(ParseError::violation(
                        "REQUEST_OK to a SUBSCRIBE or a FETCH",
                    ));
                }
            }
        }
        wire::REQUEST_ERROR => {
            let error_code = RequestErrorCode(cursor.varint()?);
            let retry_interval = cursor.varint()?.checked_sub(1).map(Duration::from_millis);
            let reason_phrase = parse_reason(cursor)?;
            let redirect = if error_code == RequestErrorCode::REDIRECT {
                Some(Box::new(Redirect {
                    connect_uri: parse_uri(cursor)?,
                    full_track_name: parse_full_track_name(cursor)?,
                }))
            } else {
                None
            };
            Frame::RequestError(RequestError {
                error_code,
                reason_phrase,
                retry_interval,
                redirect,
            })
        }
        wire::PUBLISH_DONE => {
            let status_code = PublishDoneStatusCode(cursor.varint()?);
            let stream_count = cursor.varint()?;
            Frame::PublishDone {
                stream_count: (stream_count != UNKNOWN_STREAM_COUNT).then_some(stream_count),
                publish_done: PublishDone {
                    status_code,
                    reason_phrase: parse_reason(cursor)?,
                },
            }
        }
        wire::PUBLISH_STATE_NOTIFY if version != Version::Draft18 => Frame::PublishStateNotify(
            parse_params(cursor, version, Place::PublishStateNotify)?.into(),
        ),
        wire::NAMESPACE => Frame::Namespace(Namespace {
            track_namespace_suffix: parse_track_namespace(cursor)?,
        }),
        wire::NAMESPACE_DONE => Frame::NamespaceDone(NamespaceDone {
            track_namespace_suffix: parse_track_namespace(cursor)?,
        }),
        wire::PUBLISH_BLOCKED => {
            let name = parse_full_track_name(cursor)?;
            Frame::PublishBlocked(PublishBlocked {
                track_namespace_suffix: name.track_namespace,
                track_name: name.track_name,
            })
        }
        _ => return Err(ParseError::violation("unknown message type")),
    })
}

fn parse_fetch(cursor: &mut Cursor<'_>, version: Version) -> ParseResult<Frame> {
    let request_id = cursor.varint()?;
    let place = Place::Request(FrameType::Fetch);
    if version != Version::Draft18 {
        let full_track_name = parse_full_track_name(cursor)?;
        let params = parse_params(cursor, version, place)?.into();
        return Ok(Frame::Fetch {
            request_id,
            fetch: Fetch {
                full_track_name,
                params,
            },
        });
    }
    let fetch_type = cursor.varint()?;
    match fetch_type {
        1 => {
            let full_track_name = parse_full_track_name(cursor)?;
            let start = parse_location(cursor)?;
            let end = parse_location(cursor)?;
            let mut params: FetchParameters = parse_params(cursor, version, place)?.into();
            params.filter = Some(compat18::from_standalone_fetch(start, end));
            Ok(Frame::Fetch {
                request_id,
                fetch: Fetch {
                    full_track_name,
                    params,
                },
            })
        }
        2 | 3 => {
            let joining_request_id = cursor.varint()?;
            let start = cursor.varint()?;
            Ok(Frame::JoiningFetch {
                request_id,
                joining_request_id,
                start: if fetch_type == 2 {
                    JoiningStart::Relative(start)
                } else {
                    JoiningStart::Absolute(start)
                },
                params: parse_params(cursor, version, place)?.into(),
            })
        }
        _ => Err(ParseError::violation("unknown type of FETCH")),
    }
}

fn parse_setup(cursor: &mut Cursor<'_>, version: Version) -> ParseResult<Setup> {
    fn set<T>(option: &mut Option<T>, value: T) -> ParseResult<()> {
        match option.replace(value) {
            None => Ok(()),
            Some(_) => Err(ParseError::violation("a setup option is there twice")),
        }
    }
    const MALFORMED_PATH: ParseError = ParseError::Invalid {
        code: SessionCloseErrorCode::MALFORMED_PATH,
        reason: "PATH is not UTF-8",
    };
    const MALFORMED_AUTHORITY: ParseError = ParseError::Invalid {
        code: SessionCloseErrorCode::MALFORMED_AUTHORITY,
        reason: "AUTHORITY is not UTF-8",
    };
    let v22 = version == Version::Draft22;
    let mut setup = Setup::default();
    let mut previous = 0;
    while !cursor.is_empty() {
        match parse_key_value(cursor, &mut previous, Cursor::bytes)? {
            (setup_key::PATH, PropertyValue::Bytes(value)) => {
                set(&mut setup.path, parse_string(&value, MALFORMED_PATH)?)?;
            }
            (setup_key::AUTHORITY, PropertyValue::Bytes(value)) => {
                let value = parse_string(&value, MALFORMED_AUTHORITY)?;
                set(&mut setup.authority, value)?;
            }
            (setup_key::MOQT_IMPLEMENTATION, PropertyValue::Bytes(value)) => {
                let value = String::from_utf8_lossy(&value).into_owned();
                set(&mut setup.moqt_implementation, value)?;
            }
            (setup_key::AUTHORIZATION_TOKEN, PropertyValue::Bytes(value)) => {
                setup.auth_tokens.push(parse_auth_token(&value)?);
            }
            (setup_key::MAX_AUTH_TOKEN_CACHE_SIZE, PropertyValue::Integer(value)) => {
                set(&mut setup.max_auth_token_cache_size, value)?;
            }
            (setup_key::MAX_FILTER_RANGES, PropertyValue::Integer(value)) if v22 => {
                set(&mut setup.max_filter_ranges, value)?;
            }
            (setup_key::MAX_REQUEST_UPDATES, PropertyValue::Integer(value)) if v22 => {
                set(&mut setup.max_request_updates, value)?;
            }
            // Unknown to us, maybe a reserved value that tests just this.
            _ => {}
        }
    }
    Ok(setup)
}

/// If it fails, `buf` is as before.
pub(crate) fn write_frame(
    buf: &mut BytesMut,
    version: Version,
    context: StreamContext,
    frame: Frame,
) -> WriteResult {
    let mut body = BytesMut::new();
    let frame_type = write_body(&mut body, version, context, frame)?;
    let len = u16::try_from(body.len()).map_err(|_| api_error("a message is over 65,535 bytes"))?;
    write_varint(buf, frame_type);
    buf.put_u16(len);
    buf.put_slice(&body);
    Ok(())
}

/// Returns the message type.
fn write_body(
    buf: &mut BytesMut,
    version: Version,
    context: StreamContext,
    frame: Frame,
) -> Result<u64, Error> {
    use FrameType as T;
    let write_request_ok = |buf: &mut BytesMut, request: FrameType, params: Params| {
        write_params(buf, version, Place::RequestOk(request), params)?;
        Ok::<_, Error>(wire::REQUEST_OK)
    };
    let frame_type = match frame {
        Frame::Setup(setup) => {
            write_setup(buf, version, setup)?;
            wire::SETUP
        }
        Frame::Goaway { goaway, request_id } => {
            write_uri(buf, &goaway.new_session_uri)?;
            write_varint(buf, goaway.timeout.map_or(0, to_millis));
            let has_id = version == Version::Draft18 && context == StreamContext::None;
            match request_id {
                Some(request_id) if has_id => write_varint(buf, request_id),
                None if !has_id => {}
                _ => return Err(api_error("GOAWAY needs a Request ID, or has none here")),
            }
            wire::GOAWAY
        }
        Frame::Subscribe {
            request_id,
            subscribe,
        } => {
            write_varint(buf, request_id);
            write_name(buf, &subscribe.full_track_name)?;
            let place = Place::Request(T::Subscribe);
            write_params(buf, version, place, subscribe.params.into())?;
            wire::SUBSCRIBE
        }
        Frame::Publish {
            request_id,
            track_alias,
            publish,
        } => {
            write_varint(buf, request_id);
            write_name(buf, &publish.full_track_name)?;
            write_varint(buf, track_alias);
            let params = Params {
                largest: publish.largest,
                expires: publish.expires,
                ..publish.params.into()
            };
            write_params(buf, version, Place::Request(T::Publish), params)?;
            write_track_properties(buf, &publish.extensions)?;
            wire::PUBLISH
        }
        Frame::Fetch { request_id, fetch } => {
            write_varint(buf, request_id);
            let mut params = fetch.params;
            if version == Version::Draft18 {
                let filter = params.filter.take().unwrap_or(LocationFilter::None);
                let Some(FetchType::Standalone { start, end }) =
                    compat18::to_standalone_fetch(filter)
                else {
                    return Err(Error::NotSupported("a FETCH with a relative start"));
                };
                write_varint(buf, 1);
                write_name(buf, &fetch.full_track_name)?;
                write_location(buf, start);
                write_location(buf, end);
            } else {
                write_name(buf, &fetch.full_track_name)?;
            }
            write_params(buf, version, Place::Request(T::Fetch), params.into())?;
            wire::FETCH
        }
        Frame::JoiningFetch {
            request_id,
            joining_request_id,
            start,
            params,
        } => {
            if version != Version::Draft18 {
                return Err(Error::NotSupported("a joining FETCH"));
            }
            let (fetch_type, start) = match start {
                JoiningStart::Relative(start) => (2, start),
                JoiningStart::Absolute(start) => (3, start),
            };
            for integer in [request_id, fetch_type, joining_request_id, start] {
                write_varint(buf, integer);
            }
            write_params(buf, version, Place::Request(T::Fetch), params.into())?;
            wire::FETCH
        }
        Frame::TrackStatus {
            request_id,
            track_status,
        } => {
            write_varint(buf, request_id);
            write_name(buf, &track_status.full_track_name)?;
            let place = Place::Request(T::TrackStatus);
            write_params(buf, version, place, track_status.params.into())?;
            wire::TRACK_STATUS
        }
        Frame::PublishNamespace {
            request_id,
            publish_namespace: request,
        } => {
            write_varint(buf, request_id);
            write_track_namespace(buf, &request.track_namespace)?;
            let place = Place::Request(T::PublishNamespace);
            write_params(buf, version, place, only_tokens(request.auth_tokens))?;
            wire::PUBLISH_NAMESPACE
        }
        Frame::SubscribeNamespace {
            request_id,
            subscribe_namespace: request,
        } => {
            write_varint(buf, request_id);
            write_track_namespace(buf, &request.track_namespace_prefix)?;
            let place = Place::Request(T::SubscribeNamespace);
            write_params(buf, version, place, only_tokens(request.auth_tokens))?;
            wire::SUBSCRIBE_NAMESPACE
        }
        Frame::SubscribeTracks {
            request_id,
            subscribe_tracks: request,
        } => {
            write_varint(buf, request_id);
            write_track_namespace(buf, &request.track_namespace_prefix)?;
            let place = Place::Request(T::SubscribeTracks);
            write_params(buf, version, place, request.params.into())?;
            wire::SUBSCRIBE_TRACKS
        }
        Frame::RequestUpdate { request_id, params } => {
            let StreamContext::Request { request, .. } = context else {
                return Err(api_error("REQUEST_UPDATE without a request"));
            };
            write_varint(buf, request_id);
            write_params(buf, version, Place::RequestUpdate(request), params.into())?;
            wire::REQUEST_UPDATE
        }
        Frame::SubscribeOk {
            track_alias,
            subscribe_ok: ok,
        } => {
            write_varint(buf, track_alias);
            let params = Params {
                largest: ok.largest,
                expires: ok.expires,
                ..Params::default()
            };
            write_params(buf, version, Place::RequestOk(T::Subscribe), params)?;
            write_track_properties(buf, &ok.extensions)?;
            wire::SUBSCRIBE_OK
        }
        Frame::FetchOk(ok) => {
            buf.put_u8(ok.end_of_track.into());
            let end = match version {
                Version::Draft18 => compat18::to_exclusive(ok.end_location),
                Version::Draft22 => ok.end_location,
            };
            write_location(buf, end);
            let place = Place::RequestOk(T::Fetch);
            write_params(buf, version, place, Params::default())?;
            write_track_properties(buf, &ok.extensions)?;
            wire::FETCH_OK
        }
        Frame::PublishOk(ok) => {
            let params = Params {
                expires: ok.expires,
                ..ok.params.into()
            };
            write_request_ok(buf, T::Publish, params)?
        }
        Frame::TrackStatusOk(ok) => {
            let params = Params {
                largest: ok.largest,
                ..Params::default()
            };
            write_request_ok(buf, T::TrackStatus, params)?;
            write_track_properties(buf, &ok.track_properties)?;
            wire::REQUEST_OK
        }
        Frame::PublishNamespaceOk(ok) => write_request_ok(buf, T::PublishNamespace, ok.into())?,
        Frame::SubscribeNamespaceOk(ok) => write_request_ok(buf, T::SubscribeNamespace, ok.into())?,
        Frame::SubscribeTracksOk(ok) => write_request_ok(buf, T::SubscribeTracks, ok.into())?,
        Frame::RequestUpdateOk(ok) => {
            let StreamContext::Request { request, .. } = context else {
                return Err(api_error("REQUEST_OK without a request"));
            };
            write_params(buf, version, Place::RequestUpdateOk(request), ok.into())?;
            wire::REQUEST_OK
        }
        Frame::RequestError(error) => {
            write_varint(buf, error.error_code.0);
            let retry = error
                .retry_interval
                .map_or(0, |retry| to_millis(retry).saturating_add(1));
            write_varint(buf, retry);
            write_reason(buf, &error.reason_phrase);
            match error.redirect {
                Some(redirect) if error.error_code == RequestErrorCode::REDIRECT => {
                    write_uri(buf, &redirect.connect_uri)?;
                    write_name(buf, &redirect.full_track_name)?;
                }
                None if error.error_code != RequestErrorCode::REDIRECT => {}
                _ => return Err(api_error("`redirect` goes with the code REDIRECT")),
            }
            wire::REQUEST_ERROR
        }
        Frame::PublishDone {
            stream_count,
            publish_done,
        } => {
            write_varint(buf, publish_done.status_code.0);
            write_varint(buf, stream_count.unwrap_or(UNKNOWN_STREAM_COUNT));
            write_reason(buf, &publish_done.reason_phrase);
            wire::PUBLISH_DONE
        }
        Frame::PublishStateNotify(notify) => {
            if version == Version::Draft18 {
                return Err(Error::NotSupported("PUBLISH_STATE_NOTIFY"));
            }
            write_params(buf, version, Place::PublishStateNotify, notify.into())?;
            wire::PUBLISH_STATE_NOTIFY
        }
        Frame::Namespace(namespace) => {
            write_track_namespace(buf, &namespace.track_namespace_suffix)?;
            wire::NAMESPACE
        }
        Frame::NamespaceDone(done) => {
            write_track_namespace(buf, &done.track_namespace_suffix)?;
            wire::NAMESPACE_DONE
        }
        Frame::PublishBlocked(blocked) => {
            let PublishBlocked {
                track_namespace_suffix,
                track_name,
            } = blocked;
            write_full_track_name(buf, &track_namespace_suffix, &track_name)?;
            wire::PUBLISH_BLOCKED
        }
    };
    Ok(frame_type)
}

fn write_name(buf: &mut BytesMut, name: &FullTrackName) -> WriteResult {
    write_full_track_name(buf, &name.track_namespace, &name.track_name)
}

fn only_tokens(auth_tokens: Vec<AuthToken>) -> Params {
    Params {
        auth_tokens,
        ..Params::default()
    }
}

fn write_setup(buf: &mut BytesMut, version: Version, setup: Setup) -> WriteResult {
    let v22 = version == Version::Draft22;
    let bytes = |key, value: Option<String>| Some((key, PropertyValue::Bytes(value?.into())));
    let integer = |key, value: Option<u64>| Some((key, PropertyValue::Integer(value?)));
    let options = [
        bytes(setup_key::PATH, setup.path),
        bytes(setup_key::AUTHORITY, setup.authority),
        bytes(setup_key::MOQT_IMPLEMENTATION, setup.moqt_implementation),
        integer(
            setup_key::MAX_AUTH_TOKEN_CACHE_SIZE,
            setup.max_auth_token_cache_size,
        ),
        integer(
            setup_key::MAX_FILTER_RANGES,
            setup.max_filter_ranges.filter(|_| v22),
        ),
        integer(
            setup_key::MAX_REQUEST_UPDATES,
            setup.max_request_updates.filter(|_| v22),
        ),
    ];
    let tokens = setup.auth_tokens.iter().map(|token| {
        let value = PropertyValue::Bytes(encode_auth_token(token));
        (setup_key::AUTHORIZATION_TOKEN, value)
    });
    buf.put_slice(&encode_properties(
        options.into_iter().flatten().chain(tokens),
    )?);
    Ok(())
}

// ---------------------------------------------------------------------------
// Data streams and datagrams (11)

const FETCH_HEADER: u64 = 0x05;
const PADDING_STREAM: u64 = 0x132B_3E28;
const PADDING_DATAGRAM: u64 = 0x132B_3E29;

/// Flags of SUBGROUP_HEADER (11.3.1).
mod subgroup_bit {
    use std::ops::RangeInclusive;

    pub(super) const RANGE: RangeInclusive<u64> = 0..=0x7F;
    pub(super) const PROPERTIES: u64 = 0x01;
    pub(super) const ID_MODE: u64 = 0x06;
    pub(super) const ID_IS_FIRST_OBJECT: u64 = 0x02;
    pub(super) const ID_PRESENT: u64 = 0x04;
    pub(super) const END_OF_GROUP: u64 = 0x08;
    /// Always set.
    pub(super) const FORM: u64 = 0x10;
    pub(super) const DEFAULT_PRIORITY: u64 = 0x20;
    pub(super) const FIRST_OBJECT: u64 = 0x40;
}

/// Flags of OBJECT_DATAGRAM (11.2.1).
mod datagram_bit {
    pub(super) const PROPERTIES: u64 = 0x01;
    pub(super) const END_OF_GROUP: u64 = 0x02;
    pub(super) const ZERO_OBJECT_ID: u64 = 0x04;
    pub(super) const DEFAULT_PRIORITY: u64 = 0x08;
    pub(super) const STATUS: u64 = 0x20;
    pub(super) const KNOWN: u64 =
        PROPERTIES | END_OF_GROUP | ZERO_OBJECT_ID | DEFAULT_PRIORITY | STATUS;
}

/// The types that a subgroup stream can start with. Not all in it are valid.
pub(crate) const SUBGROUP_TYPES: RangeInclusive<u64> = subgroup_bit::RANGE;

/// The first message of a unidirectional stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StreamHeader {
    /// A control stream. Nothing has been consumed: SETUP starts with the type.
    Setup,
    Subgroup(SubgroupHeader),
    /// The response to a FETCH, or a fill.
    Fetch {
        request_id: u64,
    },
    Padding,
}

/// SUBGROUP_HEADER (11.3.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SubgroupHeader {
    pub(crate) track_alias: u64,
    pub(crate) group: u64,
    pub(crate) subgroup: SubgroupIdFormat,
    pub(crate) priority: Option<u8>,
    pub(crate) options: BeginSubgroupOptions,
    /// Whether the objects have a field for properties.
    pub(crate) has_extensions: bool,
}

/// `Underflow`: wait for more.
pub(crate) fn parse_stream_header(cursor: &mut Cursor<'_>) -> ParseResult<StreamHeader> {
    let stream_type = cursor.varint()?;
    match stream_type {
        wire::SETUP => Ok(StreamHeader::Setup),
        FETCH_HEADER => Ok(StreamHeader::Fetch {
            request_id: cursor.varint()?,
        }),
        PADDING_STREAM => Ok(StreamHeader::Padding),
        bits if SUBGROUP_TYPES.contains(&bits) && bits & subgroup_bit::FORM != 0 => {
            // Before the other fields, so that a bad type is found at once.
            if bits & subgroup_bit::ID_MODE == subgroup_bit::ID_MODE {
                return Err(ParseError::violation("SUBGROUP_ID_MODE is 3"));
            }
            let track_alias = cursor.varint()?;
            let group = cursor.varint()?;
            let subgroup = match bits & subgroup_bit::ID_MODE {
                subgroup_bit::ID_PRESENT => SubgroupIdFormat::Present(cursor.varint()?),
                subgroup_bit::ID_IS_FIRST_OBJECT => SubgroupIdFormat::FirstObject,
                _ => SubgroupIdFormat::Zero,
            };
            let has_priority = bits & subgroup_bit::DEFAULT_PRIORITY == 0;
            Ok(StreamHeader::Subgroup(SubgroupHeader {
                track_alias,
                group,
                subgroup,
                priority: has_priority.then(|| cursor.u8()).transpose()?,
                options: BeginSubgroupOptions {
                    contains_last_in_group: bits & subgroup_bit::END_OF_GROUP != 0,
                    begins_with_first_object: bits & subgroup_bit::FIRST_OBJECT != 0,
                },
                has_extensions: bits & subgroup_bit::PROPERTIES != 0,
            }))
        }
        _ => Err(ParseError::violation("unknown stream type")),
    }
}

pub(crate) fn write_subgroup_header(buf: &mut BytesMut, header: &SubgroupHeader) {
    let mut bits = subgroup_bit::FORM;
    let mut set = |condition, bit| {
        if condition {
            bits |= bit;
        }
    };
    set(header.has_extensions, subgroup_bit::PROPERTIES);
    set(
        header.options.contains_last_in_group,
        subgroup_bit::END_OF_GROUP,
    );
    set(
        header.options.begins_with_first_object,
        subgroup_bit::FIRST_OBJECT,
    );
    set(header.priority.is_none(), subgroup_bit::DEFAULT_PRIORITY);
    set(
        header.subgroup == SubgroupIdFormat::FirstObject,
        subgroup_bit::ID_IS_FIRST_OBJECT,
    );
    set(
        matches!(header.subgroup, SubgroupIdFormat::Present(_)),
        subgroup_bit::ID_PRESENT,
    );
    write_varint(buf, bits);
    write_varint(buf, header.track_alias);
    write_varint(buf, header.group);
    if let SubgroupIdFormat::Present(subgroup) = header.subgroup {
        write_varint(buf, subgroup);
    }
    if let Some(priority) = header.priority {
        buf.put_u8(priority);
    }
}

pub(crate) fn write_fetch_header(buf: &mut BytesMut, request_id: u64) {
    write_varint(buf, FETCH_HEADER);
    write_varint(buf, request_id);
}

/// A padding stream, or a part of one that follows it: `len` more zeros.
#[cfg(test)]
pub(crate) fn write_padding_stream(buf: &mut BytesMut, len: usize) {
    write_varint(buf, PADDING_STREAM);
    buf.put_bytes(0, len);
}

#[cfg(test)]
pub(crate) fn write_padding_datagram(buf: &mut BytesMut, len: usize) {
    write_varint(buf, PADDING_DATAGRAM);
    buf.put_bytes(0, len);
}

pub(crate) fn parse_object_status(cursor: &mut Cursor<'_>) -> ParseResult<ObjectStatus> {
    match cursor.varint()? {
        0 => Ok(ObjectStatus::Normal),
        3 => Ok(ObjectStatus::EndOfGroup),
        4 => Ok(ObjectStatus::EndOfTrack),
        _ => Err(ParseError::violation("unknown object status")),
    }
}

pub(crate) fn write_object_status(buf: &mut BytesMut, status: ObjectStatus) {
    let value = match status {
        ObjectStatus::Normal => 0,
        ObjectStatus::EndOfGroup => 3,
        ObjectStatus::EndOfTrack => 4,
    };
    write_varint(buf, value);
}

/// Only normal objects can have properties and a payload.
pub(crate) fn check_object(header: &ObjectHeader, length: u64) -> WriteResult {
    if header.status != ObjectStatus::Normal && (length > 0 || !header.extensions.is_empty()) {
        return Err(api_error(
            "only a normal object can have properties and a payload",
        ));
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Datagram {
    Object {
        track_alias: u64,
        header: ObjectHeader,
        last_in_group: bool,
        payload: Bytes,
    },
    Padding,
}

/// The error is never `Underflow`.
pub(crate) fn parse_datagram(data: &Bytes) -> ParseResult<Datagram> {
    parse_datagram_fields(&mut Cursor::new(data)).map_err(ParseError::or_too_short)
}

fn parse_datagram_fields(cursor: &mut Cursor<'_>) -> ParseResult<Datagram> {
    use datagram_bit as bit;
    let bits = cursor.varint()?;
    if bits == PADDING_DATAGRAM {
        return Ok(Datagram::Padding);
    }
    let last_in_group = bits & bit::END_OF_GROUP != 0;
    let has_status = bits & bit::STATUS != 0;
    if bits & !bit::KNOWN != 0 || (has_status && last_in_group) {
        return Err(ParseError::violation("unknown datagram type"));
    }
    let track_alias = cursor.varint()?;
    let group = cursor.varint()?;
    let id = match bits & bit::ZERO_OBJECT_ID {
        0 => cursor.varint()?,
        _ => 0,
    };
    let priority = match bits & bit::DEFAULT_PRIORITY {
        0 => Some(cursor.u8()?),
        _ => None,
    };
    let mut extensions = Extensions::new();
    if bits & bit::PROPERTIES != 0 {
        extensions = cursor.length_prefixed()?;
        if extensions.is_empty() {
            return Err(ParseError::violation(
                "a datagram says that it has properties, but has none",
            ));
        }
        check_properties(&extensions)?;
    }
    let mut status = ObjectStatus::Normal;
    if has_status {
        status = parse_object_status(cursor)?;
        if status != ObjectStatus::Normal && !extensions.is_empty() {
            return Err(ParseError::violation(
                "only a normal object can have properties",
            ));
        }
        if !cursor.is_empty() {
            return Err(ParseError::violation(
                "a datagram has a status and a payload",
            ));
        }
    }
    Ok(Datagram::Object {
        track_alias,
        header: ObjectHeader {
            group,
            subgroup: None,
            id,
            priority,
            status,
            extensions,
        },
        last_in_group,
        payload: cursor.rest(),
    })
}

/// If it fails, `buf` is as before.
pub(crate) fn write_datagram(
    buf: &mut BytesMut,
    track_alias: u64,
    header: &ObjectHeader,
    last_in_group: bool,
    payload: &[u8],
) -> WriteResult {
    use datagram_bit as bit;
    check_object(header, payload.len() as u64)?;
    if header.subgroup.is_some() {
        return Err(api_error("a datagram has no subgroup"));
    }
    let has_status = header.status != ObjectStatus::Normal;
    let mut bits = 0;
    let mut set = |condition, bit| {
        if condition {
            bits |= bit;
        }
    };
    set(!header.extensions.is_empty(), bit::PROPERTIES);
    // The two exclude each other, and the status says it already.
    set(last_in_group && !has_status, bit::END_OF_GROUP);
    set(header.id == 0, bit::ZERO_OBJECT_ID);
    set(header.priority.is_none(), bit::DEFAULT_PRIORITY);
    set(has_status, bit::STATUS);

    let start = buf.len();
    write_varint(buf, bits);
    write_varint(buf, track_alias);
    write_varint(buf, header.group);
    if header.id != 0 {
        write_varint(buf, header.id);
    }
    if let Some(priority) = header.priority {
        buf.put_u8(priority);
    }
    if !header.extensions.is_empty()
        && let Err(error) = write_object_properties(buf, &header.extensions)
    {
        buf.truncate(start);
        return Err(error);
    }
    if has_status {
        write_object_status(buf, header.status);
    }
    buf.put_slice(payload);
    Ok(())
}
