use super::*;
use crate::RequestId;
use crate::framer::FrameType;
use crate::message::Setup;
use crate::session::bidi_stream_control::{Request, Track, TrackSettings};
use crate::session::request_stream::RequestStream;
use crate::session::requests::Requests;
use crate::track::{FullTrackName, TrackNamespace};

fn request(stream: RequestStream) -> Request {
    let name = FullTrackName::new(TrackNamespace::new(["a"]), "b");
    let settings = TrackSettings::without_data();
    Request::new(
        Instant::now(),
        FrameType::TrackStatus,
        name,
        stream,
        settings,
        Track::Status,
    )
}

const FIRST: RequestId = RequestId::Local(7);
const SECOND: RequestId = RequestId::Local(3);

#[test]
fn requests_get_streams_in_the_order_in_which_they_were_made() {
    let mut requests = Requests::new(Role::Client, &Setup::default());
    for request_id in [FIRST, SECOND] {
        requests.add(request_id, request(RequestStream::waiting()));
    }
    let next = requests.give_stream(OURS).map(|(id, _)| id);
    assert_eq!(next, Some(FIRST));
    assert_eq!(requests.by_stream(OURS), Some(FIRST));
    // One that has gone does not wait any more.
    assert!(requests.has_waiting());
    requests.remove(SECOND);
    assert!(!requests.has_waiting());
    assert!(requests.give_stream(StreamId::Local(1)).is_none());
}

#[test]
fn a_request_takes_all_its_names_with_it() {
    let mut requests = Requests::new(Role::Client, &Setup::default());
    let request_id = requests.name_peer_request();
    requests.add(request_id, request(RequestStream::of_peer(THEIRS)));
    assert!(requests.is_in_use(request_id) && requests.has_open());
    let update_id = requests.name_peer_request();
    assert_ne!(update_id, request_id);
    requests.add_update(update_id, request_id);
    assert_eq!(requests.updated_by(update_id), Some(request_id));
    requests.remove_update(update_id);
    assert!(!requests.is_in_use(update_id));
    assert!(requests.remove(request_id).is_some());
    assert!(requests.remove(request_id).is_none());
    assert!(requests.leftovers().iter().all(|(_, count)| *count == 0));
    assert!(!requests.has_open());
}

#[test]
fn request_ids_are_used_once() {
    let mut requests = Requests::new(Role::Client, &Setup::default());
    let first = requests.next_wire_id();
    assert_eq!(requests.use_wire_id(), first);
    assert_eq!(requests.next_wire_id(), first + 2);
    let theirs = requests.next_peer_id();
    assert!(requests.may_come(theirs));
    assert!(requests.use_peer_id(theirs));
    assert!(!requests.use_peer_id(theirs), "twice");
    assert!(!requests.use_peer_id(first), "one of ours");
}

#[test]
fn the_setups_limit_the_updates() {
    let setup = Setup {
        max_request_updates: Some(1),
        max_filter_ranges: Some(5),
        ..Setup::default()
    };
    let mut requests = Requests::new(Role::Client, &setup);
    let request = request(RequestStream::waiting());
    assert!(requests.has_room_for_update(&request) && requests.may_send_update(&request));
    assert_eq!(requests.max_filter_ranges(), 5);
    assert_eq!(requests.peer_max_filter_ranges(), 0);
    requests.on_peer_setup(&setup);
    assert_eq!(requests.peer_max_filter_ranges(), 5);
}
