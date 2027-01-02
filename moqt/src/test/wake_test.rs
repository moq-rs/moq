//! Who is woken, and how often. Nobody should be woken for nothing, and nobody forgotten.

use std::pin::{Pin, pin};
use std::sync::Arc;
use std::task::Poll;

use moqp::Version;
use moqp::code::ResetStreamErrorCode;
use moqp::parameter::RequestUpdateParameters;
use moqp::settings::{BufferingThresholds, EventSettings, MoQSettings};
use moqp::transport::TransportInput;
use rstest::rstest;

use super::mock_test::{Wakes, now_or_never};
use super::state_test::*;
use crate::session::{Config, MoQTSession, StreamPublisher, SubscriptionHandle, TrackPublisher};
use crate::{Error, Request};

type Begin<'a> = Pin<Box<dyn Future<Output = Result<StreamPublisher, Error>> + 'a>>;

/// The session of the server is full, and nothing goes out.
struct Full {
    pair: Pair,
    _client: MoQTSession,
    _server: MoQTSession,
    subscriptions: Vec<SubscriptionHandle>,
    tracks: Vec<TrackPublisher>,
    _first: (SubscriptionHandle, TrackPublisher),
    /// The one that fills the session.
    stream: Option<StreamPublisher>,
}

fn full(tracks: usize) -> Full {
    let config = Config::default()
        .with_settings(MoQSettings::default().with_buffering_thresholds(
            BufferingThresholds::default().with_per_session_send(1_000),
        ));
    let (mut pair, client, server) = Pair::new(Version::Draft22, &config);
    let mut first = subscribed(&mut pair, &client, &server);
    let all = (0..tracks).map(|_| subscribed(&mut pair, &client, &server));
    let (subscriptions, tracks) = all.collect();
    pair.set_stuck(true);
    let mut stream = now_or_never(begin(&mut first.1, 0)).unwrap();
    pair.run();
    now_or_never(stream.object(header(0, 0), zeros(5_000))).unwrap();
    pair.run();
    Full {
        pair,
        _client: client,
        _server: server,
        subscriptions,
        tracks,
        _first: first,
        stream: Some(stream),
    }
}

/// Each one with a task of its own.
fn waiting(tracks: &mut [TrackPublisher]) -> Vec<(Arc<Wakes>, Begin<'_>)> {
    let futures = tracks.iter_mut().map(|track| {
        let wakes = Arc::new(Wakes::default());
        let mut future: Begin<'_> = Box::pin(begin(track, 0));
        assert!(wakes.poll(future.as_mut()).is_pending());
        (wakes, future)
    });
    futures.collect()
}

/// How often each of them was woken since the last time.
fn woken(waiting: &[(Arc<Wakes>, Begin<'_>)]) -> Vec<usize> {
    waiting.iter().map(|(wakes, _)| wakes.take()).collect()
}

/// With one call, so there is one chance to wake somebody.
fn make_room(stream: &mut Option<StreamPublisher>) {
    let stream = stream.take().unwrap();
    stream.reset(ResetStreamErrorCode::CANCELLED).unwrap();
}

/// An input that changes nothing.
fn nothing(pair: &Pair, size: usize) {
    pair.input(SERVER, TransportInput::MaxDatagramSize(Some(1_200 + size)));
}

/// However many inputs come, each track is woken once: when it is its turn.
#[test]
fn streams_begin_one_after_the_other() {
    let mut all = full(19);
    let mut waiting = waiting(&mut all.tracks);
    for size in 0..10 {
        nothing(&all.pair, size);
    }
    assert_eq!(woken(&waiting), [0; 19]);

    make_room(&mut all.stream);
    let mut begun = Vec::new();
    for turn in 0..19 {
        let mut expected = vec![0; 19];
        expected[turn] = 1;
        assert_eq!(woken(&waiting), expected, "{turn}");
        let (wakes, future) = &mut waiting[turn];
        let Poll::Ready(stream) = wakes.poll(future.as_mut()) else {
            panic!("there is room");
        };
        begun.push(stream.unwrap());
    }
    nothing(&all.pair, 10);
    assert_eq!(woken(&waiting), [0; 19]);
}

/// The second one has its turn when the first one is gone, whether that was woken or not.
#[rstest]
fn a_future_that_is_dropped(#[values(false, true)] is_woken: bool) {
    let mut all = full(3);
    let mut waiting = waiting(&mut all.tracks);
    if is_woken {
        make_room(&mut all.stream);
        assert_eq!(woken(&waiting), [1, 0, 0]);
        drop(waiting.remove(0));
    } else {
        drop(waiting.remove(0));
        assert_eq!(woken(&waiting), [0, 0]);
        make_room(&mut all.stream);
    }
    assert_eq!(woken(&waiting), [1, 0]);
}

/// Somebody has a future that was woken, and does not poll it. The others do not wait for that.
#[test]
fn a_future_that_nobody_polls() {
    let mut all = full(3);
    let mut waiting = waiting(&mut all.tracks);
    make_room(&mut all.stream);
    let mut count = woken(&waiting);
    assert_eq!(count, [1, 0, 0]);
    for size in 0..5 {
        nothing(&all.pair, size);
        for (count, more) in count.iter_mut().zip(woken(&waiting)) {
            *count += more;
        }
    }
    assert_eq!(count, [1; 3]);
    for (wakes, future) in &mut waiting {
        assert!(matches!(wakes.poll(future.as_mut()), Poll::Ready(Ok(_))));
    }
}

/// Somebody else was faster, so the first one waits again, and is still the first one.
#[test]
fn room_that_is_gone_again() {
    let mut all = full(3);
    let (first, others) = all.tracks.split_at_mut(2);
    let mut waiting = waiting(first);
    make_room(&mut all.stream);
    assert_eq!(woken(&waiting), [1, 0]);
    let mut stream = now_or_never(begin(&mut others[0], 0)).unwrap();
    now_or_never(stream.object(header(0, 0), zeros(5_000))).unwrap();
    all.pair.run();
    for (wakes, future) in waiting.iter_mut().rev() {
        assert!(wakes.poll(future.as_mut()).is_pending());
        wakes.take();
    }
    nothing(&all.pair, 0);
    assert_eq!(woken(&waiting), [0, 0]);

    stream.reset(ResetStreamErrorCode::CANCELLED).unwrap();
    assert_eq!(woken(&waiting), [1, 0]);
}

/// The subscriber does not want the track any more while its publisher waits. The publisher hears
/// that, and the next one is not held up.
#[test]
fn a_track_that_is_cancelled_while_it_waits() {
    let mut all = full(3);
    let mut waiting = waiting(&mut all.tracks);
    drop(all.subscriptions.remove(0));
    all.pair.run();
    assert_eq!(woken(&waiting), [1, 0, 0]);
    let (wakes, future) = &mut waiting[0];
    assert!(matches!(wakes.poll(future.as_mut()), Poll::Ready(Err(_))));
    assert_eq!(woken(&waiting), [0, 0, 0]);
    make_room(&mut all.stream);
    assert_eq!(woken(&waiting), [0, 1, 0]);
}

/// Two requests, and two tasks for them. `together`: the second one comes before the first task
/// runs.
#[rstest]
fn requests_for_two_tasks(#[values(false, true)] together: bool) {
    let (mut pair, client, server) = Pair::new(Version::Draft22, &Config::default());
    let tasks: [Arc<Wakes>; 3] = Default::default();
    let mut next: Vec<_> = (0..3).map(|_| Box::pin(server.next_request())).collect();
    for (wakes, future) in tasks.iter().zip(&mut next) {
        assert!(wakes.poll(future.as_mut()).is_pending());
    }
    let count = || tasks.iter().map(|wakes| wakes.take()).collect::<Vec<_>>();
    let other = Arc::new(Wakes::default());
    let mut one = pin!(client.subscribe(wants("a")));
    let mut two = pin!(client.subscribe(wants("b")));
    assert!(other.poll(one.as_mut()).is_pending());
    if !together {
        pair.run();
    }
    assert!(other.poll(two.as_mut()).is_pending());
    pair.run();
    assert_eq!(count(), [1, 0, 0]);
    let mut take = |task: usize| {
        let request = tasks[task].poll(next[task].as_mut());
        assert!(matches!(
            request,
            Poll::Ready(Ok(Some(Request::Subscribe(_))))
        ));
    };
    // Whoever takes the first one leaves another one behind.
    take(0);
    assert_eq!(count(), [0, 1, 0]);
    take(1);
    // The third one has nothing to do.
    assert!(tasks[2].poll(next[2].as_mut()).is_pending());
    assert_eq!(tasks[2].take(), 0);
}

/// Both tasks were told of something, or the first one has to tell the second one. Nothing stays
/// behind while somebody waits for it.
#[rstest]
fn events_for_two_tasks(#[values(false, true)] is_first_dropped: bool) {
    let config = Config::default().with_settings(
        MoQSettings::default().with_events(EventSettings::default().with_frames(true)),
    );
    let (mut pair, client, server) = Pair::new(Version::Draft22, &config);
    while Arc::new(Wakes::default())
        .poll(pin!(server.next_event()))
        .is_ready()
    {}
    let tasks: [Arc<Wakes>; 2] = Default::default();
    let mut next: Vec<_> = (0..2)
        .map(|_| Some(Box::pin(server.next_event())))
        .collect();
    for (wakes, future) in tasks.iter().zip(&mut next) {
        assert!(wakes.poll(future.as_mut().unwrap().as_mut()).is_pending());
    }
    // Both frames come in one input.
    let other = Arc::new(Wakes::default());
    let (mut subscription, _track) = {
        let mut subscribe = pin!(client.subscribe(wants("a")));
        assert!(other.poll(subscribe.as_mut()).is_pending());
        pair.run();
        assert_eq!(tasks.each_ref().map(|wakes| wakes.take()), [1, 0]);
        if is_first_dropped {
            next[0] = None; // It was told, but it has not looked.
        } else {
            let first = next[0].as_mut().unwrap();
            assert!(tasks[0].poll(first.as_mut()).is_ready());
        }
        let track = next_subscribe(&server).accept(Default::default()).unwrap();
        pair.run();
        let Poll::Ready(subscription) = other.poll(subscribe.as_mut()) else {
            panic!("it was accepted");
        };
        (subscription.unwrap(), track)
    };
    assert_eq!(tasks[1].take(), 1);
    let second = next[1].as_mut().unwrap();
    assert!(tasks[1].poll(second.as_mut()).is_ready());
    let update = subscription.request_update(RequestUpdateParameters::default());
    assert!(other.poll(pin!(update)).is_pending());
}

/// The end is for everybody.
#[test]
fn everybody_hears_the_end() {
    let (pair, _client, server) = Pair::new(Version::Draft22, &Config::default());
    let tasks: [Arc<Wakes>; 3] = Default::default();
    let mut requests: Vec<_> = (0..3).map(|_| Box::pin(server.next_request())).collect();
    for (wakes, future) in tasks.iter().zip(&mut requests) {
        assert!(wakes.poll(future.as_mut()).is_pending());
    }
    pair.lose_driver(SERVER);
    assert_eq!(tasks.each_ref().map(|wakes| wakes.take()), [1; 3]);
}
