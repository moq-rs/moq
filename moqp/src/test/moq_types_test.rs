use std::time::{Duration, Instant};

use crate::code::{
    PublishDoneStatusCode, RequestErrorCode, ResetStreamErrorCode, SessionCloseErrorCode,
};
use crate::compat18::{
    FetchType, JoiningStart, fill_to_18, from_standalone_fetch, to_exclusive, to_inclusive,
    to_standalone_fetch, to_subscription_filter,
};
use crate::filter::LocationFilter;
use crate::message::{
    ControlMessage, PublishRequest, RequestError, SubscribeOk, SubscribeRequest, TrackStatus,
    TrackStatusOk,
};
use crate::protocol::matching_command;
use crate::request::{
    Publisher, ReplyContext, SubscribeResult, Subscriber, TrackStatusResult, dispatch,
};
use crate::settings::MoQSettings;
use crate::track::AbsoluteLocation;
use crate::transport::{RankInRequest, SendPriority};
use crate::{Command, Error, Event, RequestId, Timed, Version};

const START: AbsoluteLocation = AbsoluteLocation::new(5, 6);

#[test]
fn versions_have_their_alpn() {
    assert_eq!(Version::Draft18.alpn(), "moqt-18");
    assert_eq!(Version::Draft22.alpn(), "moqt-22");
    for version in Version::ALL {
        assert_eq!(Version::from_alpn(version.alpn()), Some(*version));
    }
    assert_eq!(Version::from_alpn("moqt-16"), None);
}

#[test]
fn unknown_codes_count_as_internal_error() {
    // The first is reserved to test just this.
    for unknown in [0x9D, 0x7F * 3 + 0x9D, u64::MAX] {
        let request = RequestErrorCode::new(unknown);
        assert_eq!(request.name(), None);
        assert_eq!(
            request.or_internal_error(),
            RequestErrorCode::INTERNAL_ERROR
        );
        let reset = ResetStreamErrorCode::new(unknown);
        assert_eq!(
            reset.or_internal_error(),
            ResetStreamErrorCode::INTERNAL_ERROR
        );
        let done = PublishDoneStatusCode::new(unknown);
        assert_eq!(
            done.or_internal_error(),
            PublishDoneStatusCode::INTERNAL_ERROR
        );
        let close = SessionCloseErrorCode::new(unknown);
        assert_eq!(
            close.or_internal_error(),
            SessionCloseErrorCode::INTERNAL_ERROR
        );
    }
    let known = RequestErrorCode::new(0x34);
    assert_eq!(known.name(), Some("REDIRECT"));
    assert_eq!(known.or_internal_error(), known);
}

#[test]
fn filters_of_draft_18() {
    for filter in [
        LocationFilter::RelativeStart(0),
        LocationFilter::NextObject,
        LocationFilter::AbsoluteStart(START),
        LocationFilter::AbsoluteStartGroupEnd {
            start: START,
            end_group: 9,
        },
    ] {
        let there = to_subscription_filter(filter).unwrap();
        assert_eq!(LocationFilter::from(there), filter);
    }
    assert_eq!(
        to_subscription_filter(LocationFilter::RelativeStart(1)),
        None
    );
}

#[test]
fn end_of_a_fetch_at_draft_18() {
    let last = AbsoluteLocation::new(9, 3);
    assert_eq!(to_exclusive(last), AbsoluteLocation::new(9, 4));
    assert_eq!(to_inclusive(to_exclusive(last)), last);
    // Object 0 is the whole group.
    let whole = AbsoluteLocation::new(9, u64::MAX);
    assert_eq!(to_exclusive(whole), AbsoluteLocation::new(9, 0));
    assert_eq!(to_inclusive(to_exclusive(whole)), whole);

    for filter in [
        LocationFilter::AbsoluteRange {
            start: START,
            end: last,
        },
        LocationFilter::AbsoluteStartGroupEnd {
            start: START,
            end_group: 9,
        },
    ] {
        let Some(FetchType::Standalone { start, end }) = to_standalone_fetch(filter) else {
            panic!("{filter:?}");
        };
        assert_eq!(from_standalone_fetch(start, end), filter);
    }
    assert_eq!(to_standalone_fetch(LocationFilter::NextObject), None);
}

#[test]
fn fill_at_draft_18() {
    let joining = |start| Some(FetchType::Joining(start));
    assert_eq!(fill_to_18(LocationFilter::RelativeStart(0)), None);
    assert_eq!(fill_to_18(LocationFilter::NextObject), None);
    // 1 is the current group, which a joining FETCH calls 0 groups back.
    assert_eq!(
        fill_to_18(LocationFilter::RelativeStart(1)),
        joining(JoiningStart::Relative(0))
    );
    assert_eq!(
        fill_to_18(LocationFilter::AbsoluteStart(START)),
        joining(JoiningStart::Absolute(5))
    );
}

#[test]
fn an_event_becomes_the_matching_command() {
    let request_id = RequestId::Peer(3);
    let message: ControlMessage = SubscribeOk::default().into();
    let event = Event::Control {
        request_id,
        message: message.clone(),
    };
    assert_eq!(
        matching_command(event),
        Some(Command::Control {
            request_id,
            message
        })
    );
    let closed = Event::Closed {
        code: SessionCloseErrorCode::NO_ERROR,
        by_peer: true,
    };
    assert_eq!(matching_command(closed), None);
}

struct Tracks;

impl Publisher for Tracks {
    fn subscribe(&mut self, _: RequestId, _: SubscribeRequest) -> SubscribeResult {
        Ok(std::task::Poll::Pending)
    }
    fn track_status(&mut self, _: RequestId, _: TrackStatus) -> TrackStatusResult {
        Ok(std::task::Poll::Ready(TrackStatusOk::default()))
    }
}

impl Subscriber for Tracks {}

#[test]
fn dispatch_and_typed_replies() {
    let request_id = RequestId::Peer(1);
    #[allow(clippy::result_large_err)] // As `dispatch` itself.
    let call = |message| dispatch(request_id, message, &mut Tracks, &mut Tracks);
    let subscribe = SubscribeRequest::default();
    assert_eq!(call(ControlMessage::Subscribe(subscribe.clone())), Ok(None));
    let answer = call(ControlMessage::TrackStatus(TrackStatus::default()));
    assert!(matches!(
        answer,
        Ok(Some(Command::Control {
            message: ControlMessage::TrackStatusOk(_),
            ..
        }))
    ));
    let Ok(Some(Command::Control {
        message: ControlMessage::RequestError(error),
        ..
    })) = call(ControlMessage::Publish(PublishRequest::default()))
    else {
        panic!("a PUBLISH that nobody takes is refused");
    };
    assert_eq!(error.error_code, RequestErrorCode::NOT_SUPPORTED);
    let other: ControlMessage = SubscribeOk::default().into();
    assert_eq!(call(other.clone()), Err(other));

    let reply = ReplyContext::new(request_id, &subscribe);
    assert_eq!(
        reply.ok(SubscribeOk::default()),
        Command::Control {
            request_id,
            message: ControlMessage::SubscribeOk(SubscribeOk::default()),
        }
    );
}

#[test]
fn send_priority_order() {
    let now = Instant::now();
    assert_eq!(Timed::new(now, 1).now, now);
    let data = |subscriber, publisher, request, group| SendPriority::Data {
        subscriber,
        publisher,
        request: RequestId::Peer(request),
        rank: RankInRequest {
            fill_in_other_order: false,
            group,
            from_subscription: true,
            subgroup: 0,
        },
    };
    assert!(SendPriority::Control < SendPriority::Request);
    assert!(SendPriority::Request < data(0, 0, 1, 0));
    assert!(data(1, 9, 1, 0) < data(2, 0, 2, 0));
    assert!(data(1, 1, 1, 9) < data(1, 2, 1, 0));
    assert!(data(1, 1, 1, 3) < data(1, 1, 1, 4));
    // Two requests with equal priorities have no order.
    assert_eq!(data(1, 1, 1, 3).partial_cmp(&data(1, 1, 2, 4)), None);
}

#[test]
fn errors_become_request_errors() {
    let error = RequestError::from(Error::NotSupported("x"));
    assert_eq!(error.error_code, RequestErrorCode::NOT_SUPPORTED);
    let error = RequestError::from(Error::Closed);
    assert_eq!(error.error_code, RequestErrorCode::INTERNAL_ERROR);
    assert!(MoQSettings::default().setup_timeout > Duration::ZERO);
}
