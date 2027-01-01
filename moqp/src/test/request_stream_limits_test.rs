//! What a request stream may hold: updates that nobody has answered, and messages that the peer
//! does not read (9.1.7, 9.5).

use bytes::{BufMut, Bytes, BytesMut};

use super::moq_session_test_common::*;
use crate::framer::{Frame, FrameType, StreamContext};
use crate::*;

use ControlMessage as Message;
use RequestId::Peer;
use Role::Server;
use Version::Draft22;

/// The stream of the request that the peer has made.
const THEIRS: StreamId = StreamId::Peer(1);
/// So many that a call for each of them, inside the one before, would not fit on the stack.
const COUNT: u64 = 20_000;

fn with_setup(version: Version, role: Role, ours: Setup, theirs: Setup) -> Solo {
    let settings = MoQSettings::default();
    let mut solo = Solo::with(version, role, TransportType::Quic, ours, settings).unwrap();
    solo.uni(CONTROL, &setup(version, theirs), false);
    solo.give_credit();
    solo.take_actions();
    solo
}

/// A track that the peer has published, with the Request ID 0. We have accepted it.
fn subscribed(version: Version, ours: Setup) -> Solo {
    let mut solo = with_setup(version, Server, ours, Setup::default());
    solo.bidi(THEIRS, &raw_publish(version, 0, 7), false);
    let ok = Message::PublishOk(PublishOk::default());
    solo.control(Peer(0), ok).unwrap();
    solo.end.events.clear();
    solo.take_actions();
    solo
}

/// Updates of the peer in one piece, with the next Request IDs.
fn updates(
    version: Version,
    request: FrameType,
    first: u64,
    count: u64,
    params: &RequestUpdateParameters,
) -> Bytes {
    let mut data = BytesMut::new();
    for index in 0..count {
        let params = params.clone();
        let request_id = first + 2 * index;
        let frame = Frame::RequestUpdate { request_id, params };
        data.put_slice(&encoded_on(version, request, true, frame));
    }
    data.freeze()
}

/// The session refuses them by itself, one after the other.
#[test]
fn many_updates_that_the_session_refuses() {
    let mut ours = Setup::default();
    ours.max_filter_ranges = Some(0);
    let mut solo = subscribed(Draft22, ours);
    let mut params = RequestUpdateParameters::default();
    params.range_filters = vec![RangeFilter::object_id(0, [1..=2]).unwrap()];
    let data = updates(Draft22, FrameType::Publish, 2, COUNT, &params);
    solo.data(THEIRS, &data, false);
    solo.assert_open();
    assert_eq!(solo.end.events, []);
    let context = StreamContext::Request {
        request: FrameType::Publish,
        update: true,
    };
    let answers = solo.sent_frames(THEIRS, context);
    assert_eq!(answers.len() as u64, COUNT);
    let is_refusal = |answer: &Frame| matches!(answer, Frame::RequestError(_));
    assert!(answers.iter().all(is_refusal));
}
