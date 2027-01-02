//! Filters in a chain, with a session or an `ObjectReceiver` at its end.

use std::task::Poll;
use std::time::Instant;

use bytes::Bytes;
use rstest::rstest;

use super::moq_session_test_common::*;
use crate::code::RequestErrorCode;
use crate::filter::{ObjectFilter, TrackConsumerFilter};
use crate::message::{
    ControlMessage, Fetch, PublishNamespace, PublishRequest, SubscribeNamespace, SubscribeOk,
    SubscribeRequest, SubscribeTracks, TrackStatus,
};
use crate::object::{
    DataStreamId, ObjectHeader, ObjectReceiver, ReceivedItem, SubgroupIdFormat, TrackConsumer,
    TrackItem,
};
use crate::request::{Publisher, SubscribeResult, Subscriber, dispatch};
use crate::track::TrackNamespace;
use crate::{Command, Error, Event, MoQPublishError, RequestId, Role, TrackData, Version};

const REQUEST: RequestId = RequestId::Peer(0);

#[derive(Default)]
struct Recorder(Vec<TrackData>);

impl TrackConsumer for Recorder {
    fn consume(&mut self, request_id: RequestId, item: TrackItem) -> Result<(), Error> {
        self.0.push(TrackData::new(request_id, item));
        Ok(())
    }
}

/// A subgroup with these objects. Each has one byte.
fn subgroup(consumer: &mut impl TrackConsumer, begin: TrackItem, objects: &[u64]) {
    let id = begin.data_stream_id().unwrap();
    let TrackItem::BeginSubgroup { group, .. } = begin else {
        panic!("{begin:?}");
    };
    consumer.consume(REQUEST, begin).unwrap();
    for object in objects {
        let header = ObjectHeader::new(group, *object).with_subgroup(objects[0]);
        let payload = Bytes::from_static(b"x");
        consumer
            .object(REQUEST, id, header, payload, Instant::now())
            .unwrap();
    }
    consumer.end_of_subgroup(REQUEST, id).unwrap();
}

fn begin_with(data_stream_id: DataStreamId, group: u64, format: SubgroupIdFormat) -> TrackItem {
    match begin(data_stream_id, group) {
        TrackItem::BeginSubgroup {
            options, priority, ..
        } => TrackItem::BeginSubgroup {
            data_stream_id,
            group,
            subgroup: format,
            priority,
            options,
        },
        item => item,
    }
}

#[test]
fn objects_that_do_not_pass_are_gone_with_their_payload() {
    let mut filter = ObjectFilter::new(Recorder::default(), |header: &ObjectHeader| {
        header.id % 2 == 0
    });
    subgroup(&mut filter, begin(A, 1), &[0, 1, 2, 3]);
    // Nothing of this one passes, so it has no stream.
    subgroup(&mut filter, begin(B, 2), &[1, 3]);
    let now = Instant::now();
    filter.consume(REQUEST, datagram(3, 0, "yes", now)).unwrap();
    filter.consume(REQUEST, datagram(3, 1, "no", now)).unwrap();
    let received = Received::of(&filter.into_downstream().0, REQUEST);
    let expected = Received::new(&["group 1: 0/1 x 2/1 x end"], &["3/0 yes"]);
    assert_eq!(received, expected);
}

#[rstest]
#[case(SubgroupIdFormat::FirstObject, SubgroupIdFormat::Present(4))]
#[case(SubgroupIdFormat::Zero, SubgroupIdFormat::Zero)]
#[case(SubgroupIdFormat::Present(4), SubgroupIdFormat::Present(4))]
fn a_subgroup_without_its_first_object_keeps_its_id(
    #[case] format: SubgroupIdFormat,
    #[case] expected: SubgroupIdFormat,
) {
    let begin_of = |objects: &[u64], first: u64| {
        let passes = move |header: &ObjectHeader| header.id >= first;
        let mut filter = ObjectFilter::new(Recorder::default(), passes);
        subgroup(&mut filter, begin_with(A, 1, format), objects);
        match filter.into_downstream().0.swap_remove(0).item {
            TrackItem::BeginSubgroup {
                subgroup, options, ..
            } => (subgroup, options.begins_with_first_object),
            item => panic!("{item:?}"),
        }
    };
    assert_eq!(begin_of(&[4, 5, 6], 5), (expected, false));
    assert_eq!(begin_of(&[4, 5, 6], 0), (format, true));
}

#[test]
fn a_fetch_passes_whole() {
    let mut filter = ObjectFilter::new(Recorder::default(), |_: &ObjectHeader| false);
    filter.begin_fetch(REQUEST, A).unwrap();
    let now = Instant::now();
    let payload = Bytes::from_static(b"x");
    filter
        .object(REQUEST, A, ObjectHeader::new(0, 0), payload, now)
        .unwrap();
    filter.end_of_fetch(REQUEST, A).unwrap();
    let received = Received::of(&filter.into_downstream().0, REQUEST);
    assert_eq!(received, Received::new(&["fetch: 0.0/1 x end"], &[]));
}

#[test]
fn a_stream_that_was_refused_can_be_offered_again() {
    /// Refuses the first item.
    #[derive(Default)]
    struct Hesitant(bool, Recorder);
    impl TrackConsumer for Hesitant {
        fn consume(&mut self, request_id: RequestId, item: TrackItem) -> Result<(), Error> {
            if !std::mem::replace(&mut self.0, true) {
                return Err(MoQPublishError::TooFarBehind.into());
            }
            self.1.consume(request_id, item)
        }
    }
    let mut filter = ObjectFilter::new(Hesitant::default(), |_: &ObjectHeader| true);
    filter.consume(REQUEST, begin(A, 0)).unwrap();
    let first = object(A, 0, 0, 1, Instant::now());
    filter.consume(REQUEST, first.clone()).unwrap_err();
    filter.consume(REQUEST, first).unwrap();
    filter.consume(REQUEST, payload(A, b"x")).unwrap();
    let received = Received::of(&filter.into_downstream().1.0, REQUEST);
    assert_eq!(received, Received::new(&["group 0: 0/1 x"], &[]));
}

/// One side of a pair, for the one subscription.
struct Side<'a>(&'a mut Pair, Role);

impl TrackConsumer for Side<'_> {
    fn consume(&mut self, request_id: RequestId, item: TrackItem) -> Result<(), Error> {
        self.0.write(self.1, request_id, item) // Which uses `MoQSession::at`.
    }
}

/// Two filters in a chain, a session at its end, and at the other side whole objects.
#[rstest]
fn a_chain_ends_in_a_session(#[values(Version::Draft18, Version::Draft22)] version: Version) {
    let mut pair = Pair::subscribed(version, Options::default());
    let now = pair.now;
    let louder = |_: RequestId, item: TrackItem| {
        Some(match item {
            TrackItem::ObjectPayload {
                data_stream_id,
                payload,
            } => TrackItem::ObjectPayload {
                data_stream_id,
                payload: payload.to_ascii_uppercase().into(),
            },
            item => item,
        })
    };
    let session = Side(&mut pair, Role::Server);
    let not_the_first = ObjectFilter::new(session, |header: &ObjectHeader| header.id > 0);
    let mut chain = TrackConsumerFilter::new(not_the_first, louder);
    chain.consume(REQUEST, begin(A, 0)).unwrap();
    for id in 0..3 {
        let header = ObjectHeader::new(0, id).with_subgroup(0);
        let payload = Bytes::from(format!("object {id}"));
        chain.object(REQUEST, A, header, payload, now).unwrap();
    }
    chain.end_of_subgroup(REQUEST, A).unwrap();
    pair.run(&mut Choices::default());

    let mut receiver = ObjectReceiver::default();
    for data in pair.take_data(Role::Client) {
        receiver.consume(data.request_id, data.item).unwrap();
    }
    let items = std::iter::from_fn(|| receiver.poll_read());
    let objects = items.filter_map(|item| match item {
        ReceivedItem::Object(object) => Some(object.payload),
        _ => None,
    });
    assert_eq!(objects.collect::<Vec<_>>(), ["OBJECT 1", "OBJECT 2"]);
}

/// Serves one track, and leaves the rest to who stands behind it.
struct Local<P>(P);

impl<P: Publisher> Publisher for Local<P> {
    fn downstream(&mut self) -> Option<&mut dyn Publisher> {
        Some(&mut self.0)
    }
    fn subscribe(&mut self, request_id: RequestId, request: SubscribeRequest) -> SubscribeResult {
        if request.full_track_name == track("here") {
            return Ok(Poll::Ready(SubscribeOk::default()));
        }
        self.0.subscribe(request_id, request)
    }
}

struct Nobody;
impl Publisher for Nobody {}
impl Subscriber for Nobody {}

/// The same requests go to an application, or to a session behind it.
#[rstest]
fn a_session_takes_what_a_filter_does_not_serve(
    #[values(Version::Draft18, Version::Draft22)] version: Version,
) {
    let mut pair = Pair::connected(version, Options::default());
    let ids = [RequestId::Local(3), RequestId::Local(4)];
    let status = ControlMessage::TrackStatus(TrackStatus::new(track("there")));
    let sent = [(ids[0], subscribe_to("there")), (ids[1], status.clone())];
    let answers = pair.at(Role::Client, &sent, |session| {
        let mut publisher = Local(session);
        let mut ask = |id, message| dispatch(id, message, &mut publisher, &mut Nobody).unwrap();
        [
            ask(ids[0], subscribe_to("here")),
            ask(ids[0], subscribe_to("there")),
            ask(ids[1], status.clone()),
        ]
    });
    assert!(matches!(
        answers,
        [
            Some(Command::Control {
                message: ControlMessage::SubscribeOk(_),
                ..
            }),
            // The answers follow.
            None,
            None,
        ]
    ));
    pair.run(&mut Choices::default());
    let events = pair.take_events(Role::Server);
    let names = events.iter().map(|event| match event {
        Event::Control {
            message: ControlMessage::Subscribe(request),
            ..
        } => &request.full_track_name,
        Event::Control {
            message: ControlMessage::TrackStatus(request),
            ..
        } => &request.full_track_name,
        event => panic!("{event:?}"),
    });
    assert_eq!(names.collect::<Vec<_>>(), [&track("there"); 2]);

    // Without anybody behind it, a request is refused.
    let refused = dispatch(ids[1], status, &mut Local(Nobody), &mut Nobody).unwrap();
    let Some(Command::Control { message, .. }) = refused else {
        panic!("no answer");
    };
    assert!(matches!(
        message,
        ControlMessage::RequestError(error)
            if error.error_code == RequestErrorCode::NOT_SUPPORTED
    ));
}

#[rstest]
fn a_session_sends_every_request(#[values(Version::Draft18, Version::Draft22)] version: Version) {
    let mut pair = Pair::connected(version, Options::default());
    let namespace = |name: &str| TrackNamespace::new([name.to_owned()]);
    let fetch = Fetch::new(track("f"));
    let namespaces = SubscribeNamespace::new(namespace("a"));
    let tracks = SubscribeTracks::new(namespace("b"));
    let publish = PublishRequest::new(track("p"));
    let ours = PublishNamespace::new(namespace("n"));
    let id = RequestId::Local;
    let sent = [
        (id(1), ControlMessage::Fetch(fetch.clone())),
        (
            id(2),
            ControlMessage::SubscribeNamespace(namespaces.clone()),
        ),
        (id(3), ControlMessage::SubscribeTracks(tracks.clone())),
        (id(4), ControlMessage::Publish(publish.clone())),
        (id(5), ControlMessage::PublishNamespace(ours.clone())),
    ];
    pair.at(Role::Client, &sent, |mut session| {
        assert_eq!(session.fetch(id(1), fetch), Ok(Poll::Pending));
        let answer = session.subscribe_namespace(id(2), namespaces);
        assert_eq!(answer, Ok(Poll::Pending));
        assert_eq!(session.subscribe_tracks(id(3), tracks), Ok(Poll::Pending));
        assert_eq!(session.publish(id(4), publish), Ok(Poll::Pending));
        let answer = session.publish_namespace(id(5), ours.clone());
        assert_eq!(answer, Ok(Poll::Pending));
        // The ID is in use, so nothing is sent.
        let error = session.publish_namespace(id(5), ours).unwrap_err();
        assert_eq!(error.error_code, RequestErrorCode::INTERNAL_ERROR);
    });
    pair.run(&mut Choices::default());
    assert_eq!(pair.take_events(Role::Server).len(), sent.len());
}
