//! `RequestUpdates` and `RequestNotices`: who wakes whom, and what is left when one of them goes.

use std::pin::pin;
use std::sync::Arc;
use std::task::Poll;

use moqp::code::{RequestErrorCode, SessionCloseErrorCode};
use moqp::filter::LocationFilter;
use moqp::message::{
    Goaway, PublishOk, PublishRequest, PublishStateNotify, RequestError, RequestUpdateOk, Setup,
};
use moqp::object::TrackItem;
use moqp::parameter::RequestUpdateParameters;
use moqp::track::AbsoluteLocation;
use moqp::transport::TransportInput;
use moqp::{MoQPublishError, Version};
use rstest::rstest;

use super::mock_test::{Wakes, now_or_never};
use super::state_test::{
    CLIENT, Pair, SERVER, begin, ended, header, next_subscribe, received, subscribed, wants, zeros,
};
use crate::session::{
    Config, MoQTSession, Request, RequestNotice, SubscriptionHandle, TrackPublisher,
};
use crate::{Error, RequestUpdates};

use Version::{Draft18, Draft22};

/// The client publishes. So both sides can update the subscription.
fn published(
    pair: &mut Pair,
    client: &MoQTSession,
    server: &MoQTSession,
) -> (TrackPublisher, SubscriptionHandle) {
    let wakes = Arc::new(Wakes::default());
    let name = wants("a").full_track_name;
    let mut publish = pin!(client.publish(PublishRequest::new(name)));
    assert!(wakes.poll(publish.as_mut()).is_pending());
    pair.run();
    let Some(Request::Publish(request)) = now_or_never(server.next_request()).unwrap() else {
        panic!("not the PUBLISH");
    };
    let subscription = request.accept(PublishOk::default()).unwrap();
    pair.run();
    let Poll::Ready(track) = wakes.poll(publish.as_mut()) else {
        panic!("it was accepted");
    };
    (track.unwrap(), subscription)
}

fn priority(priority: u8) -> RequestUpdateParameters {
    RequestUpdateParameters::default().with_priority(priority)
}

/// Sends an update, and does not wait for its answer.
fn send_update(track: &mut TrackPublisher, params: RequestUpdateParameters) {
    let wakes = Arc::new(Wakes::default());
    assert!(wakes.poll(pin!(track.request_update(params))).is_pending());
}

fn refused(error: &Error) -> &RequestError {
    match error {
        Error::Request(error) => error,
        other => panic!("{other:?}"),
    }
}

/// The priorities that the updates have asked for. All of them are accepted.
fn accept_all(updates: &mut RequestUpdates) -> Vec<Option<u8>> {
    let wakes = Arc::new(Wakes::default());
    let mut priorities = Vec::new();
    while let Poll::Ready(Ok(Some(update))) = wakes.poll(pin!(updates.next())) {
        priorities.push(update.params.priority);
        update.accept(RequestUpdateOk::default()).unwrap();
    }
    priorities
}

#[rstest]
fn each_receiver_is_there_once(#[values(Draft18, Draft22)] version: Version) {
    let (mut pair, client, server) = Pair::new(version, &Config::default());
    let (mut subscription, mut track) = subscribed(&mut pair, &client, &server);
    let is_taken = |error: &Error| {
        let Error::Api(moqp::Error::MoQPublishError(error)) = error else {
            return false;
        };
        matches!(error, MoQPublishError::ApiError(text) if text.contains("taken"))
    };
    let updates = track.take_updates().unwrap();
    assert!(is_taken(&track.take_updates().unwrap_err()));
    drop(updates);
    assert!(is_taken(&track.take_updates().unwrap_err()));
    let notices = track.take_notices().unwrap();
    assert!(is_taken(&track.take_notices().unwrap_err()));
    drop(notices);
    assert!(is_taken(&track.take_notices().unwrap_err()));
    // The other side has its own.
    drop(subscription.take_updates().unwrap());
    drop(subscription.take_notices().unwrap());
    drop((subscription, track));
    pair.run();
    pair.assert_empty();
}

/// A future that is dropped takes nothing with it.
#[rstest]
fn an_update_comes_once(#[values(Draft18, Draft22)] version: Version) {
    let (mut pair, client, server) = Pair::new(version, &Config::default());
    let (mut track, mut subscription) = published(&mut pair, &client, &server);
    // Before anybody has asked for them.
    send_update(&mut track, priority(1));
    send_update(&mut track, priority(2));
    pair.run();
    let mut updates = subscription.take_updates().unwrap();
    assert_eq!(accept_all(&mut updates), [Some(1), Some(2)]);

    let wakes = Arc::new(Wakes::default());
    assert!(wakes.poll(pin!(updates.next())).is_pending());
    send_update(&mut track, priority(3));
    pair.run();
    assert_eq!(wakes.take(), 1, "the waker of the last future counts");
    assert_eq!(accept_all(&mut updates), [Some(3)]);
    assert!(wakes.poll(pin!(updates.next())).is_pending());
    pair.run();
    // All answers were for nobody.
    assert_eq!(pair.leftovers(CLIENT)[0], 0);
}

/// Data, updates and notices wake only whoever waits for them, in any order.
#[rstest]
fn one_task_for_each(
    #[values(Draft18, Draft22)] version: Version,
    #[values([0, 1, 2], [0, 2, 1], [1, 0, 2], [1, 2, 0], [2, 0, 1], [2, 1, 0])] order: [usize; 3],
) {
    let (mut pair, client, server) = Pair::new(version, &Config::default());
    let (mut track, mut subscription) = published(&mut pair, &client, &server);
    let mut updates = subscription.take_updates().unwrap();
    let mut notices = subscription.take_notices().unwrap();
    let wakes: [Arc<Wakes>; 3] = Default::default();
    let mut item = pin!(subscription.next());
    let mut update = pin!(updates.next());
    let mut notice = pin!(notices.next());
    assert!(wakes[0].poll(item.as_mut()).is_pending());
    assert!(wakes[1].poll(update.as_mut()).is_pending());
    assert!(wakes[2].poll(notice.as_mut()).is_pending());
    for kind in order {
        match kind {
            0 => drop(now_or_never(begin(&mut track, 0)).unwrap()),
            1 => send_update(&mut track, priority(7)),
            _ => track.goaway(Goaway::default()).unwrap(),
        }
        pair.run();
        // Nobody takes what has come, and the next one arrives nevertheless.
        for (of, wakes) in wakes.iter().enumerate() {
            assert_eq!(wakes.take() > 0, of == kind, "{of} after {kind}");
        }
    }
    let begun = wakes[0].poll(item);
    let is_begin = matches!(
        begun,
        Poll::Ready(Ok(Some(TrackItem::BeginSubgroup { .. })))
    );
    assert!(is_begin, "{begun:?}");
    let Poll::Ready(Ok(Some(update))) = wakes[1].poll(update) else {
        panic!("no update");
    };
    assert_eq!(update.params, priority(7));
    update.accept(RequestUpdateOk::default()).unwrap();
    let Poll::Ready(Ok(Some(notice))) = wakes[2].poll(notice) else {
        panic!("no notice");
    };
    assert_eq!(notice, RequestNotice::Goaway(Goaway::default()));
}

/// Each message has only what has changed. So together they have the newest of everything.
#[test]
fn changes_of_the_state_come_together() {
    let (mut pair, client, server) = Pair::new(Draft22, &Config::default());
    let (mut subscription, mut track) = subscribed(&mut pair, &client, &server);
    let mut notices = subscription.take_notices().unwrap();
    let at = AbsoluteLocation::new;
    let mut notify = |largest, forward, filter| {
        let mut notify = PublishStateNotify::default();
        (notify.largest, notify.forward, notify.filter) = (largest, forward, filter);
        track.publish_state_notify(notify.clone()).unwrap();
        pair.run();
        notify
    };
    let start = LocationFilter::AbsoluteStart(at(2, 0));
    notify(Some(at(3, 4)), Some(true), None);
    notify(Some(at(5, 0)), None, Some(start));
    notify(None, Some(false), None);
    let merged = PublishStateNotify::default()
        .with_largest(at(5, 0))
        .with_forward(false)
        .with_filter(start);
    let next = now_or_never(notices.next()).unwrap();
    assert_eq!(next, Some(RequestNotice::PublishStateNotify(merged)));

    // What was taken is not in the next one, and a GOAWAY stands on its own.
    let last = notify(None, Some(true), None);
    track.goaway(Goaway::default()).unwrap();
    pair.run();
    let next = now_or_never(notices.next()).unwrap();
    assert_eq!(next, Some(RequestNotice::Goaway(Goaway::default())));
    let next = now_or_never(notices.next()).unwrap();
    assert_eq!(next, Some(RequestNotice::PublishStateNotify(last)));
    let wakes = Arc::new(Wakes::default());
    assert!(wakes.poll(pin!(notices.next())).is_pending());
}

/// The request goes on, and what the peer says is thrown away.
#[rstest]
fn notices_that_nobody_wants(#[values(Draft18, Draft22)] version: Version) {
    let (mut pair, client, server) = Pair::new(version, &Config::default());
    let (mut track, mut subscription) = published(&mut pair, &client, &server);
    let notices = subscription.take_notices().unwrap();
    track.goaway(Goaway::default()).unwrap();
    pair.run();
    drop(notices);
    let mut stream = now_or_never(begin(&mut track, 0)).unwrap();
    now_or_never(stream.object(header(0, 0), zeros(10))).unwrap();
    stream.end_of_subgroup().unwrap();
    pair.run();
    assert_eq!(received(&mut subscription), (vec![10], 1));
}

/// What waits is refused, and what comes later as well. Who has an update can still answer it, and
/// the answers keep their order.
#[rstest]
fn updates_that_nobody_wants(
    #[values(Draft18, Draft22)] version: Version,
    #[values(false, true)] is_first_taken: bool,
) {
    let (mut pair, client, server) = Pair::new(version, &Config::default());
    let (mut track, mut subscription) = published(&mut pair, &client, &server);
    let mut updates = subscription.take_updates().unwrap();
    let wakes = Arc::new(Wakes::default());
    if is_first_taken {
        {
            let mut first = pin!(track.request_update(priority(1)));
            assert!(wakes.poll(first.as_mut()).is_pending());
            pair.run();
            let token = now_or_never(updates.next()).unwrap().unwrap();
            drop(updates);
            token.accept(RequestUpdateOk::default()).unwrap();
            pair.run();
            let Poll::Ready(answer) = wakes.poll(first) else {
                panic!("no answer");
            };
            answer.unwrap();
        }
        let mut second = pin!(track.request_update(priority(2)));
        assert!(wakes.poll(second.as_mut()).is_pending());
        pair.run();
        let Poll::Ready(Err(error)) = wakes.poll(second) else {
            panic!("it was not refused");
        };
        assert_eq!(refused(&error).error_code, RequestErrorCode::NOT_SUPPORTED);
        return;
    }
    let mut first = pin!(track.request_update(priority(1)));
    assert!(wakes.poll(first.as_mut()).is_pending());
    pair.run();
    assert!(
        wakes.poll(first.as_mut()).is_pending(),
        "it can still be read"
    );
    drop(updates);
    pair.run();
    let Poll::Ready(Err(error)) = wakes.poll(first) else {
        panic!("it was not refused");
    };
    assert_eq!(refused(&error).error_code, RequestErrorCode::NOT_SUPPORTED);
}

/// The receivers outlive their handle, and learn that it is gone. They do not keep the session
/// alive.
#[rstest]
fn receivers_without_a_handle(
    #[values(Draft18, Draft22)] version: Version,
    #[values(false, true)] is_something_there: bool,
) {
    let (mut pair, client, server) = Pair::new(version, &Config::default());
    let (mut track, mut subscription) = published(&mut pair, &client, &server);
    let mut updates = subscription.take_updates().unwrap();
    let mut notices = subscription.take_notices().unwrap();
    let wakes: [Arc<Wakes>; 2] = Default::default();
    {
        let mut update = pin!(updates.next());
        let mut notice = pin!(notices.next());
        assert!(wakes[0].poll(update.as_mut()).is_pending());
        assert!(wakes[1].poll(notice.as_mut()).is_pending());
        if is_something_there {
            send_update(&mut track, priority(1));
            track.goaway(Goaway::default()).unwrap();
            pair.run();
        }
        drop(subscription);
        for wakes in &wakes {
            assert!(wakes.take() > 0);
        }
        assert!(matches!(wakes[0].poll(update), Poll::Ready(Ok(None))));
        assert!(matches!(wakes[1].poll(notice), Poll::Ready(Ok(None))));
    }
    drop(track);
    pair.run();
    pair.assert_empty();
    drop(server);
    pair.run();
    let no_error = SessionCloseErrorCode::NO_ERROR;
    assert_eq!(pair.sides[SERVER].closed, Some(no_error));
    assert!(now_or_never(updates.next()).unwrap().is_none());
    assert!(now_or_never(notices.next()).unwrap().is_none());
}

/// What the publisher has said before its end still arrives.
#[rstest]
fn a_notice_before_the_end(#[values(Draft18, Draft22)] version: Version) {
    let (mut pair, client, server) = Pair::new(version, &Config::default());
    let (mut track, mut subscription) = published(&mut pair, &client, &server);
    let mut notices = subscription.take_notices().unwrap();
    let mut updates = subscription.take_updates().unwrap();
    track.goaway(Goaway::default()).unwrap();
    track.publish_done(ended()).unwrap();
    pair.run();
    let item = now_or_never(subscription.next()).unwrap();
    assert_eq!(item, Some(TrackItem::PublishDone(ended())));
    let notice = now_or_never(notices.next()).unwrap();
    assert_eq!(notice, Some(RequestNotice::Goaway(Goaway::default())));
    assert!(now_or_never(notices.next()).unwrap().is_none());
    assert!(now_or_never(updates.next()).unwrap().is_none());
}

/// The whole session ends, in good order or not.
#[rstest]
fn receivers_at_the_end_of_the_session(
    #[values(Draft18, Draft22)] version: Version,
    #[values(SessionCloseErrorCode::NO_ERROR, SessionCloseErrorCode::INTERNAL_ERROR)]
    code: SessionCloseErrorCode,
) {
    let (mut pair, client, server) = Pair::new(version, &Config::default());
    let (_track, mut subscription) = published(&mut pair, &client, &server);
    let mut updates = subscription.take_updates().unwrap();
    let mut notices = subscription.take_notices().unwrap();
    let wakes: [Arc<Wakes>; 2] = Default::default();
    let mut update = pin!(updates.next());
    let mut notice = pin!(notices.next());
    assert!(wakes[0].poll(update.as_mut()).is_pending());
    assert!(wakes[1].poll(notice.as_mut()).is_pending());
    let mut close = pin!(client.close_with(code, ""));
    assert!(wakes[0].poll(close.as_mut()).is_pending());
    pair.run();
    for wakes in &wakes {
        assert!(wakes.take() > 0);
    }
    let is_good = code == SessionCloseErrorCode::NO_ERROR;
    let is_right = |result: Result<bool, Error>| match result {
        Ok(is_none) => is_good && is_none,
        Err(Error::Closed {
            code: with,
            by_peer,
        }) => !is_good && with == code && by_peer,
        Err(_) => false,
    };
    let Poll::Ready(update) = wakes[0].poll(update) else {
        panic!("it still waits");
    };
    assert!(is_right(update.map(|update| update.is_none())));
    let Poll::Ready(notice) = wakes[1].poll(notice) else {
        panic!("it still waits");
    };
    assert!(is_right(notice.map(|notice| notice.is_none())));
}

/// At draft 18, a side reads only so many updates that have no answer. The answer to one of its own
/// can be behind them. So it has to read them.
#[rstest]
fn an_answer_behind_an_update(#[values(false, true)] is_future_dropped: bool) {
    let config = Config::default().with_setup(Setup::default().with_max_request_updates(1));
    let (mut pair, client, server) = Pair::new(Draft18, &config);
    let (mut track, mut subscription) = published(&mut pair, &client, &server);
    let mut theirs = subscription.take_updates().unwrap();
    let mut ours = track.take_updates().unwrap();
    let wakes = Arc::new(Wakes::default());

    // Both ask at the same time.
    let mut asks = Box::pin(track.request_update(priority(1)));
    assert!(wakes.poll(asks.as_mut()).is_pending());
    {
        let mut other = pin!(subscription.request_update(priority(2)));
        assert!(wakes.poll(other.as_mut()).is_pending());
        pair.run();
        assert_eq!(accept_all(&mut theirs), [Some(1)]);
        pair.run();
        // Its answer is there, but our update comes before it.
        assert!(wakes.poll(asks.as_mut()).is_pending());
        let asks = if is_future_dropped {
            drop(asks);
            pair.run();
            None
        } else {
            Some(asks)
        };
        assert!(wakes.poll(other.as_mut()).is_pending());
        assert_eq!(accept_all(&mut ours), [Some(2)]);
        pair.run();
        assert!(matches!(wakes.poll(other), Poll::Ready(Ok(_))));
        if let Some(mut asks) = asks {
            assert!(matches!(wakes.poll(asks.as_mut()), Poll::Ready(Ok(_))));
        }
    }
    // The late answer is gone, and the next update works.
    assert_eq!(pair.leftovers(CLIENT)[0], 0);
    let mut next = pin!(track.request_update(priority(3)));
    assert!(wakes.poll(next.as_mut()).is_pending());
    pair.run();
    assert_eq!(accept_all(&mut theirs), [Some(3)]);
    pair.run();
    assert!(matches!(wakes.poll(next), Poll::Ready(Ok(_))));
}

/// Nobody calls `next_request`. What has come and gone leaves nothing, and what is still open comes
/// in order.
#[rstest]
fn requests_that_nobody_looks_at(#[values(Draft18, Draft22)] version: Version) {
    let (mut pair, client, server) = Pair::new(version, &Config::default());
    let wakes = Arc::new(Wakes::default());
    for round in 0..2_000 {
        let additional = 1;
        pair.input(CLIENT, TransportInput::BidiStreamCredit { additional });
        let mut subscribe = pin!(client.subscribe(wants("a")));
        assert!(wakes.poll(subscribe.as_mut()).is_pending());
        // Some of them never arrive.
        if round % 3 > 0 {
            pair.run();
        }
    }
    pair.run();
    pair.assert_empty();
    assert!(wakes.poll(pin!(server.next_request())).is_pending());
    let mut open = ["b", "c", "d"].map(|name| {
        let mut subscribe = Box::pin(client.subscribe(wants(name)));
        assert!(wakes.poll(subscribe.as_mut()).is_pending());
        subscribe
    });
    pair.run();
    for subscribe in &mut open {
        let track = next_subscribe(&server).accept(Default::default());
        pair.run();
        assert!(matches!(wakes.poll(subscribe.as_mut()), Poll::Ready(Ok(_))));
        drop(track);
    }
}

/// A session ends although nobody has read its data, and the data is still there.
#[rstest]
fn unread_data_at_the_end_of_the_session(#[values(Draft18, Draft22)] version: Version) {
    let (mut pair, client, server) = Pair::new(version, &Config::default());
    let (mut subscription, mut track) = subscribed(&mut pair, &client, &server);
    let mut stream = now_or_never(begin(&mut track, 0)).unwrap();
    for id in 0..3 {
        now_or_never(stream.object(header(0, id), zeros(100))).unwrap();
    }
    stream.end_of_subgroup().unwrap();
    pair.run();
    let wakes = Arc::new(Wakes::default());
    let mut closes = pin!(server.close());
    assert!(wakes.poll(closes.as_mut()).is_pending());
    pair.run();
    // Nobody waits for the reader.
    pair.lose_driver(CLIENT);
    assert!(now_or_never(client.next_request()).unwrap().is_none());
    assert!(now_or_never(client.next_event()).unwrap().is_none());
    now_or_never(client.close());
    drop(client);
    assert_eq!(received(&mut subscription), (vec![100; 3], 1));
}
