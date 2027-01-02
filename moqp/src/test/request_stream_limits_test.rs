//! What a request stream may hold: updates that nobody has answered, and messages that the peer
//! does not read (9.1.7, 9.5).

use bytes::{BufMut, Bytes, BytesMut};
use rstest::rstest;

use super::is_api_error;
use super::moq_session_test_common::*;
use crate::code::{PublishDoneStatusCode, RequestErrorCode, ResetStreamErrorCode};
use crate::filter::{LocationFilter, RangeFilter};
use crate::framer::{Frame, FrameType, StreamContext, parse_frame, parse_raw_frame};
use crate::message::{
    ControlMessage, PublishDone, PublishOk, PublishRequest, PublishStateNotify, Redirect,
    RequestError, RequestUpdate, RequestUpdateOk, Setup, SubscribeOk,
};
use crate::parameter::{AuthToken, RequestUpdateParameters};
use crate::session::request_stream::{MAX_UNREAD_REQUEST_BYTES, MAX_UNWRITTEN_REQUEST_BYTES};
use crate::settings::MoQSettings;
use crate::track::{AbsoluteLocation, FullTrackName, TrackNamespace};
use crate::transport::{StreamId, TransportAction, TransportInput, TransportType};
use crate::varint::Cursor;
use crate::{Error, Event, MoQPublishError, RequestId, Role, Version};

use ControlMessage as Message;
use RequestId::{Local, Peer};
use Role::{Client, Server};
use Version::{Draft18, Draft22};

/// The stream of the request that the peer has made.
pub(super) const THEIRS: StreamId = StreamId::Peer(1);
/// So many that a call for each of them, inside the one before, would not fit on the stack.
const COUNT: u64 = 20_000;
/// A reason, a URI and a name of the largest size, and a little more.
const LONGEST_ANSWER: u64 = 1_024 + 8_192 + 4_096 + 100;
/// What we allow by default.
const MAX_UPDATES: u64 = 16;

pub(super) fn with_setup(version: Version, role: Role, ours: Setup, theirs: Setup) -> Solo {
    let settings = MoQSettings::default();
    let mut solo = Solo::with(version, role, TransportType::Quic, ours, settings).unwrap();
    solo.uni(CONTROL, &setup(version, theirs), false);
    solo.give_credit();
    solo
}

/// A track of ours that the peer has subscribed to, with the Request ID 0.
pub(super) fn serving(version: Version, ours: Setup) -> Solo {
    let mut solo = with_setup(version, Server, ours, Setup::default());
    solo.bidi(THEIRS, &raw_subscribe(version, 0), false);
    solo.control(Peer(0), subscribe_ok()).unwrap();
    solo.end.events.clear();
    solo
}

/// A track that the peer has published, with the Request ID 0. We have accepted it.
pub(super) fn subscribed(version: Version, ours: Setup) -> Solo {
    let mut solo = with_setup(version, Server, ours, Setup::default());
    solo.bidi(THEIRS, &raw_publish(version, 0, 7), false);
    let ok = Message::PublishOk(PublishOk::default());
    solo.control(Peer(0), ok).unwrap();
    solo.end.events.clear();
    solo
}

/// A request of ours, and how the peer accepts it. Returns its stream.
pub(super) fn accepted_by_peer(
    solo: &mut Solo,
    message: Message,
    request: FrameType,
    ok: Frame,
) -> StreamId {
    solo.take_actions();
    solo.control(Local(0), message).unwrap();
    let stream_id = created(&solo.actions);
    let ok = encoded_on(solo.version, request, false, ok);
    solo.data(stream_id, &ok, false);
    solo.end.events.clear();
    stream_id
}

fn subscribe_as_client(solo: &mut Solo) -> StreamId {
    let ok = Frame::SubscribeOk {
        track_alias: 7,
        subscribe_ok: SubscribeOk::default(),
    };
    accepted_by_peer(solo, subscribe_to("a"), FrameType::Subscribe, ok)
}

pub(super) fn publish_as_client(solo: &mut Solo) -> StreamId {
    let publish = Message::Publish(PublishRequest::new(track("a")));
    let ok = Frame::PublishOk(PublishOk::default());
    accepted_by_peer(solo, publish, FrameType::Publish, ok)
}

/// Updates of the peer in one piece, with the next Request IDs.
pub(super) fn updates(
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

pub(super) fn small_update(version: Version, request: FrameType, request_id: u64) -> Bytes {
    updates(
        version,
        request,
        request_id,
        1,
        &RequestUpdateParameters::default(),
    )
}

/// One of 10,000 bytes.
pub(super) fn large_params() -> RequestUpdateParameters {
    RequestUpdateParameters::default().with_auth_tokens(vec![AuthToken::UseValue {
        token_type: 0,
        token_value: vec![b'x'; 10_000].into(),
    }])
}

pub(super) fn update_ok(object: u64) -> Message {
    let ok = RequestUpdateOk::default().with_largest(AbsoluteLocation::new(0, object));
    Message::RequestUpdateOk(ok)
}

pub(super) fn update_to(request_id: RequestId, params: RequestUpdateParameters) -> Message {
    Message::RequestUpdate(RequestUpdate::new(request_id, params))
}

pub(super) fn unwritten(solo: &Solo, stream_id: StreamId) -> u64 {
    solo.end.session.unwritten_request_bytes(stream_id).unwrap()
}

/// The transport accepts all but the last bytes.
fn write_all_but(solo: &mut Solo, stream_id: StreamId, rest: u64) {
    let total = solo.written(stream_id).0.len() as u64 - rest;
    solo.input(TransportInput::Written { stream_id, total });
}

/// What we have sent behind the request, or behind its answer.
fn later_frames(solo: &Solo, stream_id: StreamId, request: FrameType) -> Vec<Frame> {
    let (data, _) = solo.written(stream_id);
    let mut cursor = Cursor::new(&data);
    parse_raw_frame(&mut cursor).unwrap();
    let context = StreamContext::Request {
        request,
        update: true,
    };
    let mut frames = Vec::new();
    while cursor.position() < data.len() {
        let (raw, _) = parse_raw_frame(&mut cursor).unwrap();
        frames.push(parse_frame(solo.version, context, &raw).unwrap());
    }
    frames
}

fn update_ids(solo: &Solo, stream_id: StreamId) -> Vec<u64> {
    let frames = later_frames(solo, stream_id, FrameType::Subscribe).into_iter();
    let ids = frames.map(|frame| match frame {
        Frame::RequestUpdate { request_id, .. } => request_id,
        _ => panic!("{frame:?}"),
    });
    ids.collect()
}

/// Sends updates, which we answer at once, until we do not read one. Returns how many we have
/// read. The next Request ID of the peer is twice as high.
fn fill_with_answers(solo: &mut Solo, request: FrameType) -> u64 {
    for count in 1..100_000 {
        let update = small_update(solo.version, request, 2 * count);
        solo.data(THEIRS, &update, false);
        if solo.end.events.is_empty() {
            return count;
        }
        solo.end.events.clear();
        solo.control(Peer(count), update_ok(0)).unwrap();
    }
    panic!("we read on")
}

// --- Answers

/// We stop reading its updates, and nothing else. When half of the answers are out, we go on.
#[rstest]
fn answers_that_the_peer_does_not_read(#[values(Draft18, Draft22)] version: Version) {
    let mut solo = serving(version, Setup::default());
    let request = FrameType::Subscribe;
    let count = fill_with_answers(&mut solo, request);
    let waits = unwritten(&solo, THEIRS);
    let one = 20;
    let limit = MAX_UNWRITTEN_REQUEST_BYTES;
    assert!((limit + 1..=limit + one).contains(&waits), "{waits}");

    // What comes now waits too, and is not too much either.
    let stops = [readable(1, false)];
    assert!(!solo.actions.contains(&stops[0]));
    let more = MAX_UNREAD_REQUEST_BYTES as u64 / 10_000 + 1;
    assert!(more < MAX_UPDATES);
    let data = updates(version, request, 2 * (count + 1), more, &large_params());
    solo.data(THEIRS, &data, false);
    assert!(solo.actions.ends_with(&stops), "the transport reads on");
    assert_eq!(solo.end.events, []);
    // Others do not notice.
    let other = StreamId::Peer(5);
    let other_id = 2 * (count + more + 1);
    solo.bidi(other, &refused_request(version, other_id), false);
    solo.refused_with(other, FrameType::SubscribeNamespace);

    write_all_but(&mut solo, THEIRS, limit / 2 + 1);
    assert_eq!(solo.end.events, []);
    write_all_but(&mut solo, THEIRS, limit / 2);
    assert!(solo.actions.ends_with(&[readable(1, true)]));
    assert_eq!(solo.end.events.len() as u64, 1 + more);
    for (id, _) in solo.end.open() {
        if id != Peer(0) {
            solo.control(id, update_ok(0)).unwrap();
        }
    }
    solo.assert_open();
}

/// The bound for the answers: the limit, and the longest answer to each update that we had read
/// before.
#[rstest]
fn the_longest_answers(#[values(Draft18, Draft22)] version: Version) {
    let request = FrameType::Publish;
    let mut solo = subscribed(version, Setup::default());
    let uri = format!("https://{}", "u".repeat(8_192 - 8));
    let mut refusal = RequestError::new(RequestErrorCode::REDIRECT, "r".repeat(1_024));
    let redirect = Redirect {
        connect_uri: uri,
        full_track_name: FullTrackName::new(TrackNamespace::new(["a"]), "n".repeat(4_095)),
        ..Redirect::default()
    };
    refusal.redirect = Some(Box::new(redirect));
    let before = unwritten(&solo, THEIRS);
    let mut waits = Vec::new();
    for round in 0..3 {
        let first = 1 + round * MAX_UPDATES;
        let data = updates(
            version,
            request,
            2 * first,
            MAX_UPDATES,
            &Default::default(),
        );
        solo.data(THEIRS, &data, false);
        let count = solo.end.events.len() as u64;
        assert_eq!(count, if round < 2 { MAX_UPDATES } else { 0 });
        solo.end.events.clear();
        for id in first..first + count {
            let refusal = Message::RequestError(refusal.clone());
            solo.control(Peer(id), refusal).unwrap();
        }
        waits.push(unwritten(&solo, THEIRS) - before);
    }
    solo.assert_open();
    let most = MAX_UPDATES * LONGEST_ANSWER;
    assert!((most - MAX_UPDATES * 100..=most).contains(&waits[0]));
    assert!(waits[0] < MAX_UNWRITTEN_REQUEST_BYTES, "one round has room");
    assert!(waits[1] <= MAX_UNWRITTEN_REQUEST_BYTES + most);
    assert_eq!(waits[2], waits[1]);
}

/// For our own request, there is no pause: the other side may have one, and then nobody would
/// read. So the request ends.
#[rstest]
fn a_subscriber_that_does_not_read(#[values(Draft18, Draft22)] version: Version) {
    let mut solo = with_setup(version, Client, Setup::default(), Setup::default());
    let max = 1_000;
    solo.end.session.set_max_unwritten_request_bytes(max);
    let stream_id = publish_as_client(&mut solo);
    let code = ResetStreamErrorCode::TOO_FAR_BEHIND;
    let mut count = 0;
    while solo.end.events.is_empty() {
        let update = small_update(version, FrameType::Publish, 2 * count + 1);
        solo.data(stream_id, &update, false);
        solo.end.events.clear();
        let waits = unwritten(&solo, stream_id);
        assert!(waits <= max, "{waits}");
        solo.control(Peer(count), update_ok(0)).unwrap();
        count += 1;
        assert!(count < 1_000, "the request goes on");
    }
    let cancel = Event::Cancel {
        request_id: Local(0),
        code: Some(code),
    };
    assert_eq!(solo.end.events, [cancel]);
    let ends = [
        TransportAction::ResetStream { stream_id, code },
        TransportAction::StopSending { stream_id, code },
    ];
    assert!(solo.actions.ends_with(&ends));
    solo.assert_open();
    assert_eq!(solo.end.session.leftovers(), []);
}

/// Nobody waits for the answers any more. But a publisher that stops its subscriber in this way
/// still has something to say.
#[rstest]
fn an_end_gets_through(
    #[values(Draft18, Draft22)] version: Version,
    #[values(true, false)] is_reset: bool,
) {
    let mut solo = subscribed(version, Setup::default());
    solo.end.session.set_max_unwritten_request_bytes(100);
    let request = FrameType::Publish;
    fill_with_answers(&mut solo, request);
    let code = ResetStreamErrorCode::CANCELLED;
    let stream_id = THEIRS;
    if is_reset {
        solo.input(TransportInput::ResetStream { stream_id, code });
    } else {
        let done = Frame::PublishDone {
            stream_count: Some(0),
            publish_done: PublishDone::new(PublishDoneStatusCode::TRACK_ENDED, ""),
        };
        let done = encoded_on(version, request, true, done);
        solo.data(stream_id, &done, true);
        assert_eq!(solo.end.data, []);
        solo.input(TransportInput::StopSending { stream_id, code });
    }
    let expected = if is_reset {
        PublishDoneStatusCode::INTERNAL_ERROR
    } else {
        PublishDoneStatusCode::TRACK_ENDED
    };
    let received = Received::of(&solo.end.data, Peer(0));
    assert_eq!(received.done, Some(expected));
    solo.assert_open();
    assert_eq!(solo.end.session.leftovers(), []);
}

/// The FIN comes behind the updates that we have not read.
#[rstest]
fn a_fin_behind_unread_updates(#[values(Draft18, Draft22)] version: Version) {
    let mut solo = serving(version, Setup::default());
    solo.end.session.set_max_unwritten_request_bytes(100);
    let request = FrameType::Subscribe;
    let count = fill_with_answers(&mut solo, request);
    let last = small_update(version, request, 2 * (count + 1));
    solo.data(THEIRS, &last, true);
    assert_eq!(solo.end.events, []);
    write_all_but(&mut solo, THEIRS, 0);
    assert_eq!(solo.end.events.len(), 2, "{:?}", solo.end.events);
    for id in [count, count + 1] {
        solo.control(Peer(id), update_ok(0)).unwrap();
    }
    // The subscription goes on.
    solo.write(Peer(0), track_ended()).unwrap();
    solo.assert_open();
}

/// Draft 18 has no limit that we could tell the peer. So the next one waits until all before it
/// have gone out with their answers.
#[rstest]
fn updates_that_wait_at_draft_18(#[values(1, 4, 16, 64)] max: u64) {
    let ours = Setup::default().with_max_request_updates(max);
    let mut solo = serving(Draft18, ours);
    let request = FrameType::Subscribe;
    let data = updates(Draft18, request, 2, max + 1, &Default::default());
    solo.data(THEIRS, &data, false);
    assert_eq!(solo.end.events.len() as u64, max);
    let before = unwritten(&solo, THEIRS);
    for id in (2..=max).rev() {
        solo.control(Peer(id), update_ok(id)).unwrap();
    }
    assert_eq!(unwritten(&solo, THEIRS), before);
    assert_eq!(solo.end.events.len() as u64, max);
    solo.control(Peer(1), update_ok(1)).unwrap();
    assert_eq!(solo.end.events.len() as u64, max + 1);
    let answers = later_frames(&solo, THEIRS, request);
    let largest = answers.iter().map(|answer| match answer {
        Frame::RequestUpdateOk(ok) => ok.largest.unwrap().object,
        _ => panic!("{answer:?}"),
    });
    assert!(largest.eq(1..=max));
}

/// The session refuses them by itself, one after the other.
#[test]
fn many_updates_that_the_session_refuses() {
    let ours = Setup::default().with_max_filter_ranges(0);
    let mut solo = subscribed(Draft22, ours);
    let params = RequestUpdateParameters::default()
        .with_range_filters(vec![RangeFilter::object_id(0, [1..=2]).unwrap()]);
    let data = updates(Draft22, FrameType::Publish, 2, COUNT, &params);
    solo.data(THEIRS, &data, false);
    assert_eq!(solo.end.events, []);
    // As far as there is room. The rest follows, piece by piece.
    while unwritten(&solo, THEIRS) > 0 {
        assert!(unwritten(&solo, THEIRS) <= MAX_UNWRITTEN_REQUEST_BYTES + LONGEST_ANSWER);
        write_all_but(&mut solo, THEIRS, 0);
    }
    solo.assert_open();
    let answers = later_frames(&solo, THEIRS, FrameType::Publish);
    assert_eq!(answers.len() as u64, COUNT);
    let is_refusal = |answer: &Frame| matches!(answer, Frame::RequestError(_));
    assert!(answers.iter().all(is_refusal));
}

// --- Messages that we choose to send

/// As many as the peer takes, but no more than we would take ourselves.
#[rstest]
#[case::no_option(None, None, 16)]
#[case::no_limit(None, Some(0), 16)]
#[case::low(None, Some(4), 4)]
#[case::high(None, Some(1_000), 16)]
#[case::both_high(Some(40), Some(1_000), 40)]
fn updates_of_our_own(
    #[values(Draft18, Draft22)] version: Version,
    #[case] ours: Option<u64>,
    #[case] theirs: Option<u64>,
    #[case] expected: u64,
) {
    // The option does not exist at draft 18.
    let expected = if version == Draft18 {
        ours.unwrap_or(16)
    } else {
        expected
    };
    let with_limit = |max_request_updates| Setup {
        max_request_updates,
        ..Setup::default()
    };
    let mut solo = with_setup(version, Client, with_limit(ours), with_limit(theirs));
    let stream_id = subscribe_as_client(&mut solo);
    let update = || update_to(Local(0), RequestUpdateParameters::default());
    for id in 1..=expected {
        solo.control(Local(id), update()).unwrap();
    }
    let next = Local(expected + 1);
    for _ in 0..2 {
        let error = solo.control(next, update()).unwrap_err();
        assert!(is_api_error(&error), "{error:?}");
    }
    let ok = Frame::RequestUpdateOk(RequestUpdateOk::default());
    let ok = encoded_on(version, FrameType::Subscribe, true, ok);
    solo.data(stream_id, &ok, false);
    solo.control(next, update()).unwrap();
    // The refused ones have used no ID.
    let ids = (1..=expected + 1).map(|id| 2 * id);
    assert!(ids.eq(update_ids(&solo, stream_id)));
}

/// An answer is no proof that the peer has read the update.
#[rstest]
fn a_peer_that_answers_without_reading(#[values(Draft18, Draft22)] version: Version) {
    let mut solo = with_setup(version, Client, Setup::default(), Setup::default());
    let stream_id = subscribe_as_client(&mut solo);
    let ok = Frame::RequestUpdateOk(RequestUpdateOk::default());
    let ok = encoded_on(version, FrameType::Subscribe, true, ok);
    let too_far_behind = Error::MoQPublishError(MoQPublishError::TooFarBehind);
    let mut params = large_params();
    params.filter = Some(LocationFilter::AbsoluteStart(AbsoluteLocation::new(9, 9)));
    let mut next = 1;
    let mut result = Ok(());
    while result.is_ok() && next < 100 {
        result = solo.control(Local(next), update_to(Local(0), params.clone()));
        if result.is_ok() {
            solo.data(stream_id, &ok, false);
            next += 1;
        }
    }
    assert_eq!(result.as_ref(), Err(&too_far_behind));
    let waits = unwritten(&solo, stream_id);
    let limit = MAX_UNWRITTEN_REQUEST_BYTES;
    assert!((limit - 10_100..=limit).contains(&waits), "{waits}");
    // The refused one has left nothing behind.
    let leftovers = solo.end.session.leftovers();
    let again = solo.control(Local(next), update_to(Local(0), params.clone()));
    assert_eq!(again, Err(too_far_behind));
    assert_eq!(solo.end.session.leftovers(), leftovers);
    assert_eq!(unwritten(&solo, stream_id), waits);

    write_all_but(&mut solo, stream_id, waits - 10_100);
    solo.control(Local(next), update_to(Local(0), params))
        .unwrap();
    let ids = (1..=next).map(|id| 2 * id);
    assert!(ids.eq(update_ids(&solo, stream_id)));
    solo.assert_open();
}

/// It only informs, so it can be left out.
#[test]
fn state_notifications_that_the_peer_does_not_read() {
    let mut solo = serving(Draft22, Setup::default());
    let limit = 1_000;
    solo.end.session.set_max_unwritten_request_bytes(limit);
    let notify = || {
        let notify = PublishStateNotify::default().with_forward(true);
        Message::PublishStateNotify(notify)
    };
    let results = (0..1_000).map(|_| solo.control(Peer(0), notify()));
    let error = results.into_iter().find_map(Result::err);
    assert_eq!(error, Some(MoQPublishError::TooFarBehind.into()));
    let waits = unwritten(&solo, THEIRS);
    assert!((limit - 20..=limit).contains(&waits), "{waits}");
    write_all_but(&mut solo, THEIRS, limit / 2);
    solo.control(Peer(0), notify()).unwrap();
    // The request goes on.
    solo.data(
        THEIRS,
        &small_update(Draft22, FrameType::Subscribe, 2),
        false,
    );
    solo.control(Peer(1), update_ok(0)).unwrap();
    solo.assert_open();
}

// --- Both directions

/// Both sides of a PUBLISH send updates, and hardly anything fits on the way. Only the one that
/// answers stops reading, so they cannot wait for each other.
#[rstest]
#[case::the_subscriber([None, Some(10)])]
#[case::both([Some(60), Some(10)])]
fn updates_in_both_directions(
    #[values(Draft18, Draft22)] version: Version,
    #[case] limits: [Option<u64>; 2],
) {
    const UPDATES: u64 = 20;
    let (mut complete, mut ended) = (0, 0);
    for_random_orders(300, |choices| {
        let mut pair = Pair::connected(version, Options::default());
        let publish = Message::Publish(PublishRequest::new(track("a")));
        pair.control(Client, Local(0), publish).unwrap();
        pair.run(&mut Choices::default());
        let ok = Message::PublishOk(PublishOk::default());
        pair.control(Server, Peer(0), ok).unwrap();
        pair.run(&mut Choices::default());
        for (end, limit) in pair.ends.iter_mut().zip(limits) {
            if let Some(limit) = limit {
                end.session.set_max_unwritten_request_bytes(limit);
            }
        }
        pair.late_written = true;
        pair.window = 0;
        pair.split = 1 + choices.next(8);

        let requests = [Local(0), Peer(0)];
        let mut sent = [0, 0];
        for _ in 0..20_000 {
            let index = choices.next(2);
            let role = ROLES[index];
            let open = pair.end(role).open();
            if !open.iter().any(|(id, _)| *id == requests[index]) {
                break;
            }
            match choices.next(6) {
                0 if sent[index] < UPDATES => {
                    let params = RequestUpdateParameters::default();
                    let update = update_to(requests[index], params);
                    let id = Local(1 + sent[index]);
                    sent[index] += u64::from(pair.control(role, id, update).is_ok());
                }
                1 => {
                    let of_peer =
                        |(id, kind): &(_, Kind)| *kind == Kind::Update && matches!(id, Peer(_));
                    let waiting: Vec<_> = open.into_iter().filter(of_peer).collect();
                    if !waiting.is_empty() {
                        let (id, _) = waiting[choices.next(waiting.len())];
                        pair.control(role, id, update_ok(0)).unwrap();
                    }
                }
                _ => {
                    pair.step(choices);
                }
            }
            pair.check_unwritten();
        }
        pair.run(choices);
        let is_answer = |event: &&Event| {
            let message = match event {
                Event::Control { message, .. } => message,
                _ => return false,
            };
            matches!(message, Message::RequestUpdateOk(_))
        };
        let answers = pair.ends.each_ref().map(|end| {
            assert_eq!(end.closed(), None);
            end.events.iter().filter(is_answer).count() as u64
        });
        if answers == [UPDATES; 2] {
            complete += 1;
        } else {
            let end = Event::Cancel {
                request_id: Local(0),
                code: Some(ResetStreamErrorCode::TOO_FAR_BEHIND),
            };
            assert!(
                pair.end(Client).events.contains(&end),
                "{sent:?} {answers:?}"
            );
            ended += 1;
        }
    });
    assert!(complete > 0, "{ended}");
    // Only who has made the request ends it, and only above its limit.
    assert_eq!(ended > 0, limits[0].is_some(), "{complete} {ended}");
}
