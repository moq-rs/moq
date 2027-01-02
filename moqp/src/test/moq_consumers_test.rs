//! The helpers of the traits: each builds the item or the answer that its name says.

use std::task::Poll;
use std::time::Instant;

use bytes::Bytes;

use super::moq_session_test_common::track;
use crate::code::{PublishDoneStatusCode, RequestErrorCode, ResetStreamErrorCode};
use crate::message::{
    ControlMessage, PublishDone, PublishNamespace, PublishRequest, RequestError,
    SubscribeNamespace, SubscribeOk, SubscribeRequest, SubscribeTracks, TrackStatus,
};
use crate::object::{
    BeginSubgroupOptions, DataStreamId, ObjectHeader, SubgroupIdFormat, TrackConsumer, TrackItem,
};
use crate::property::{PropertyValue, encode_properties};
use crate::request::{Publisher, ReplyContext, SubscribeResult, Subscriber, dispatch};
use crate::track::{AbsoluteLocation, TrackNamespace};
use crate::{Command, Error, RequestId};

#[derive(Default)]
struct Recorder(Vec<TrackItem>);

impl TrackConsumer for Recorder {
    fn consume(&mut self, request_id: RequestId, item: TrackItem) -> Result<(), Error> {
        assert_eq!(request_id, REQUEST);
        self.0.push(item);
        Ok(())
    }
}

/// Takes nothing.
struct Closed;

impl TrackConsumer for Closed {
    fn consume(&mut self, _: RequestId, _: TrackItem) -> Result<(), Error> {
        Err(Error::Closed)
    }
}

const REQUEST: RequestId = RequestId::Peer(4);

#[test]
fn every_method_of_a_consumer_builds_its_item() {
    let data_stream_id = DataStreamId::new(7);
    let at = Instant::now();
    let header = ObjectHeader::new(3, 5);
    let payload = Bytes::from_static(b"object");
    let code = ResetStreamErrorCode::CANCELLED;
    let done = PublishDone::new(PublishDoneStatusCode::TRACK_ENDED, "");
    let options = BeginSubgroupOptions {
        contains_last_in_group: true,
        begins_with_first_object: false,
    };
    let subgroup = SubgroupIdFormat::Present(2);
    let update = Some(RequestId::Peer(6));

    let mut consumer = Recorder::default();
    let c = &mut consumer;
    c.begin_subgroup(REQUEST, data_stream_id, 3, subgroup, Some(9), options)
        .unwrap();
    c.object(REQUEST, data_stream_id, header.clone(), payload.clone(), at)
        .unwrap();
    // Nothing follows an object without a payload.
    c.object(REQUEST, data_stream_id, header.clone(), Bytes::new(), at)
        .unwrap();
    c.end_of_subgroup(REQUEST, data_stream_id).unwrap();
    c.begin_fill(REQUEST, data_stream_id, update).unwrap();
    c.begin_fetch(REQUEST, data_stream_id).unwrap();
    c.end_of_fetch(REQUEST, data_stream_id).unwrap();
    c.reset(REQUEST, data_stream_id, code).unwrap();
    c.datagram(REQUEST, header.clone(), payload.clone(), true, at)
        .unwrap();
    c.publish_done(REQUEST, done.clone()).unwrap();

    let expected = [
        TrackItem::BeginSubgroup {
            data_stream_id,
            group: 3,
            subgroup,
            priority: Some(9),
            options,
        },
        TrackItem::BeginObject {
            data_stream_id,
            header: header.clone(),
            length: 6,
            at,
        },
        TrackItem::ObjectPayload {
            data_stream_id,
            payload: payload.clone(),
        },
        TrackItem::BeginObject {
            data_stream_id,
            header: header.clone(),
            length: 0,
            at,
        },
        TrackItem::EndOfSubgroup { data_stream_id },
        TrackItem::BeginFill {
            data_stream_id,
            update,
        },
        TrackItem::BeginFetch { data_stream_id },
        TrackItem::EndOfFetch { data_stream_id },
        TrackItem::Reset {
            data_stream_id,
            code,
        },
        TrackItem::Datagram {
            header,
            payload,
            last_in_group: true,
            at,
        },
        TrackItem::PublishDone(done),
    ];
    assert_eq!(consumer.0, expected);
    // The last two belong to no stream.
    let (streams, others) = consumer.0.split_at(9);
    let ids = streams.iter().map(TrackItem::data_stream_id);
    assert!({ ids }.all(|id| id == Some(data_stream_id)));
    assert!(others.iter().all(|item| item.data_stream_id().is_none()));
}

#[test]
fn an_item_counts_its_extensions_and_its_payload() {
    let data_stream_id = DataStreamId::new(7);
    let at = Instant::now();
    let end = AbsoluteLocation::new(3, 5);
    let payload = Bytes::from_static(b"object");
    let header = ObjectHeader::new(3, 5)
        .with_extensions(encode_properties([(0x3c, PropertyValue::Integer(1))]).unwrap());
    let extensions = header.extensions.len();
    assert!(extensions > 0);
    let begin = |header: &ObjectHeader| TrackItem::BeginObject {
        data_stream_id,
        header: header.clone(),
        // Of the payload, which is not here yet.
        length: 1000,
        at,
    };
    let datagram = |header: &ObjectHeader, payload: &Bytes| TrackItem::Datagram {
        header: header.clone(),
        payload: payload.clone(),
        last_in_group: false,
        at,
    };
    let part = |payload: &Bytes| TrackItem::ObjectPayload {
        data_stream_id,
        payload: payload.clone(),
    };
    let plain = ObjectHeader::new(3, 5);

    let sizes = [
        (begin(&plain), 0),
        (begin(&header), extensions),
        (part(&payload), 6),
        (part(&Bytes::new()), 0),
        (datagram(&plain, &Bytes::new()), 0),
        (datagram(&plain, &payload), 6),
        (datagram(&header, &payload), extensions + 6),
        (
            TrackItem::BeginSubgroup {
                data_stream_id,
                group: 3,
                subgroup: SubgroupIdFormat::Zero,
                priority: None,
                options: BeginSubgroupOptions::default(),
            },
            0,
        ),
        (
            TrackItem::BeginFill {
                data_stream_id,
                update: None,
            },
            0,
        ),
        (TrackItem::BeginFetch { data_stream_id }, 0),
        (
            TrackItem::EndOfNonExistentRange {
                data_stream_id,
                end,
            },
            0,
        ),
        (
            TrackItem::EndOfUnknownRange {
                data_stream_id,
                end,
            },
            0,
        ),
        (
            TrackItem::EndOfTimedOutRange {
                data_stream_id,
                end,
            },
            0,
        ),
        (TrackItem::EndOfSubgroup { data_stream_id }, 0),
        (TrackItem::EndOfFetch { data_stream_id }, 0),
        (
            TrackItem::Reset {
                data_stream_id,
                code: ResetStreamErrorCode::CANCELLED,
            },
            0,
        ),
        (
            TrackItem::PublishDone(PublishDone::new(PublishDoneStatusCode::TRACK_ENDED, "")),
            0,
        ),
    ];
    for (item, more) in sizes {
        assert_eq!(item.buffered_size(), 64 + more, "{item:?}");
    }
}

#[test]
fn a_consumer_that_fails_gets_no_payload() {
    let result = Closed.object(
        REQUEST,
        DataStreamId::new(1),
        ObjectHeader::new(0, 0),
        Bytes::from_static(b"object"),
        Instant::now(),
    );
    assert!(matches!(result, Err(Error::Closed)));
}

/// Knows one track, and thinks about the others.
struct Tracks;

impl Publisher for Tracks {
    fn subscribe(&mut self, _: RequestId, subscribe: SubscribeRequest) -> SubscribeResult {
        if subscribe.full_track_name == track("known") {
            Ok(Poll::Ready(SubscribeOk::default()))
        } else {
            Ok(Poll::Pending)
        }
    }
}

impl Subscriber for Tracks {}

#[allow(clippy::result_large_err)] // As `dispatch` itself.
fn dispatched(message: ControlMessage) -> Result<Option<Command>, ControlMessage> {
    dispatch(REQUEST, message, &mut Tracks, &mut Tracks)
}

#[test]
fn a_request_goes_to_whoever_serves_it() {
    let known = SubscribeRequest::new(track("known"));
    let ok = SubscribeOk::default();
    let answer = Command::Control {
        request_id: REQUEST,
        message: ControlMessage::SubscribeOk(ok.clone()),
    };
    let result = dispatched(ControlMessage::Subscribe(known));
    assert_eq!(result, Ok(Some(answer)));
    let unknown = SubscribeRequest::new(track("unknown"));
    assert_eq!(dispatched(ControlMessage::Subscribe(unknown)), Ok(None));
    // Not a request, so it comes back.
    let message = ControlMessage::SubscribeOk(ok);
    assert_eq!(dispatched(message.clone()), Err(message));
}

/// What nobody has built is refused, as the draft wants it (9.4).
#[test]
fn a_request_that_nobody_serves_is_refused() {
    let namespace = TrackNamespace::new(["a"]);
    let requests = [
        ControlMessage::TrackStatus(TrackStatus::new(track("a"))),
        ControlMessage::Publish(PublishRequest::new(track("a"))),
        ControlMessage::PublishNamespace(PublishNamespace::new(namespace.clone())),
        ControlMessage::SubscribeNamespace(SubscribeNamespace::new(namespace.clone())),
        ControlMessage::SubscribeTracks(SubscribeTracks::new(namespace)),
    ];
    for request in requests {
        let answer = dispatched(request.clone()).unwrap();
        let Some(Command::Control {
            request_id: REQUEST,
            message: ControlMessage::RequestError(error),
        }) = answer
        else {
            panic!("{request:?}: {answer:?}");
        };
        assert_eq!(error.error_code, RequestErrorCode::NOT_SUPPORTED);
    }
}

#[test]
fn a_reply_names_its_request() {
    let subscribe = SubscribeRequest::new(track("a"));
    let reply = ReplyContext::new(REQUEST, &subscribe);
    assert_eq!(reply.request_id(), REQUEST);
    let ok = SubscribeOk::default();
    let expected = Command::Control {
        request_id: REQUEST,
        message: ControlMessage::SubscribeOk(ok.clone()),
    };
    assert_eq!(reply.ok(ok), expected);

    let error = RequestError::new(RequestErrorCode::DOES_NOT_EXIST, "no");
    let expected = Command::Control {
        request_id: REQUEST,
        message: ControlMessage::RequestError(error.clone()),
    };
    assert_eq!(
        ReplyContext::new(REQUEST, &subscribe).error(error),
        expected
    );
}
