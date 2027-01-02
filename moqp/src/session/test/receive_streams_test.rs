use bytes::{Bytes, BytesMut};

use super::*;
use crate::RequestId;
use crate::code::ResetStreamErrorCode;
use crate::codec::{MoQObjectStreamCodec, MoQObjectStreamWriter, ObjectStreamItem};
use crate::framer::{StreamHeader, SubgroupHeader};
use crate::object::{BeginSubgroupOptions, ObjectHeader, SubgroupIdFormat, TrackItem};
use crate::session::bidi_stream_control::TrackSettings;
use crate::session::receive_streams::{
    DataHeader, Ended, FetchData, ReceiveStreams, Selection, TrackState,
};
use crate::settings::BufferingThresholds;
use crate::track::{FullTrackName, TrackNamespace};

const A: RequestId = RequestId::Local(0);
const B: RequestId = RequestId::Local(1);
const ALIAS: u64 = 5;
const CODE: ResetStreamErrorCode = ResetStreamErrorCode::CANCELLED;

struct Receiver {
    host: Host,
    receive: ReceiveStreams,
}

impl Receiver {
    fn new() -> Self {
        let host = Host::new();
        let receive = ReceiveStreams::new(host.context.now(), &BufferingThresholds::default());
        Self { host, receive }
    }

    fn select(state: TrackState) -> Selection {
        Selection {
            state,
            settings: TrackSettings::without_data(),
            updates: Vec::new(),
            largest: None,
        }
    }

    fn subscribe(&mut self, request_id: RequestId, state: TrackState) {
        let name = FullTrackName::new(TrackNamespace::new(["a"]), "b");
        self.receive.add_track(request_id, Self::select(state));
        let (context, output) = (&self.host.context, &mut self.host.output);
        self.receive
            .add_alias(context, output, request_id, name, ALIAS);
    }

    /// A subgroup with one object.
    fn subgroup(&mut self, stream_id: StreamId, fin: bool) -> Vec<Ended> {
        let header = SubgroupHeader {
            track_alias: ALIAS,
            group: 0,
            subgroup: SubgroupIdFormat::Zero,
            priority: None,
            options: BeginSubgroupOptions::default(),
            has_extensions: false,
        };
        let mut bytes = BytesMut::new();
        let version = self.host.context.version();
        let mut writer = MoQObjectStreamWriter::subgroup(&mut bytes, version, header);
        let object = ObjectHeader::new(0, 0).with_subgroup(0);
        writer.write_object(&mut bytes, &object, 3).unwrap();
        bytes.extend_from_slice(b"abc");
        let mut codec = MoQObjectStreamCodec::new(version, 64 << 10);
        codec.push(bytes.freeze());
        let item = codec.poll_item().unwrap();
        let Some(ObjectStreamItem::Header(StreamHeader::Subgroup(header))) = item else {
            panic!("{item:?}");
        };
        let header = DataHeader::Subgroup(header);
        self.receive.add_stream(stream_id, codec, header);
        let (context, output) = (&self.host.context, &mut self.host.output);
        let ended = self.receive.read(context, output, stream_id, fin);
        self.receive.check();
        ended.unwrap()
    }

    fn data(&mut self) -> Vec<(RequestId, TrackItem)> {
        let (context, output) = (&self.host.context, &mut self.host.output);
        let data = std::iter::from_fn(|| self.receive.next_data(context, output));
        let data = data.map(|data| (data.message.request_id, data.message.item));
        let data = data.collect();
        self.receive.check();
        data
    }

    fn remove(&mut self, request_id: RequestId) {
        let (context, output) = (&self.host.context, &mut self.host.output);
        self.receive.stop_fetches(context, output, request_id, CODE);
        self.receive
            .remove_request(context, output, request_id, CODE);
        self.receive.check();
    }

    fn assert_empty(&self) {
        let leftovers = self.receive.leftovers();
        assert!(
            leftovers.iter().all(|(_, count)| *count == 0),
            "{leftovers:?}"
        );
    }
}

#[test]
fn an_object_goes_to_all_who_share_the_alias() {
    let mut receiver = Receiver::new();
    receiver.subscribe(A, TrackState::Accepted);
    receiver.subscribe(B, TrackState::Accepted);
    let ended = receiver.subgroup(THEIRS, true);
    assert_eq!(ended, [Ended::Subscription(A), Ended::Subscription(B)]);
    let data = receiver.data();
    for request_id in [A, B] {
        let items = data.iter().filter(|(id, _)| *id == request_id);
        let payload = |(_, item): &&(_, TrackItem)| match item {
            TrackItem::ObjectPayload { payload, .. } => Some(payload.clone()),
            _ => None,
        };
        assert_eq!(items.clone().count(), 4);
        assert_eq!(
            items.filter_map(|it| payload(&it)).collect::<Vec<_>>(),
            [Bytes::from_static(b"abc")]
        );
    }
    // Nobody can tell which of them PUBLISH_DONE has counted.
    receiver.receive.set_stream_count(A, Some(1));
    assert!(!receiver.receive.has_all_streams(A));
    receiver.receive.set_final(A);
    assert!(receiver.receive.has_all_streams(A));
    receiver.remove(A);
    receiver.remove(B);
    receiver.assert_empty();
}

#[test]
fn an_offered_track_waits_for_the_answer() {
    let mut receiver = Receiver::new();
    receiver.subscribe(A, TrackState::Offered);
    assert_eq!(receiver.subgroup(THEIRS, true), []);
    assert_eq!(receiver.data(), []);
    assert_eq!(receiver.receive.held_streams_of(ALIAS), [THEIRS]);

    let accepted = Receiver::select(TrackState::Accepted);
    receiver.receive.set_selection(A, accepted);
    let (context, output) = (&receiver.host.context, &mut receiver.host.output);
    let ended = receiver.receive.release_stream(context, output, THEIRS);
    assert_eq!(ended, [Ended::Subscription(A)]);
    assert_eq!(receiver.data().len(), 4);
    receiver.receive.set_stream_count(A, Some(1));
    assert!(receiver.receive.has_all_streams(A));
    receiver.receive.set_stream_count(A, Some(2));
    assert!(receiver.receive.misses_streams(A));
}

#[test]
fn only_the_last_subscription_stops_a_stream() {
    let mut receiver = Receiver::new();
    receiver.subscribe(A, TrackState::Accepted);
    receiver.subscribe(B, TrackState::Accepted);
    receiver.subgroup(THEIRS, false);
    receiver.remove(A);
    assert_eq!(receiver.host.actions(), []);
    assert!(receiver.receive.contains(THEIRS));
    receiver.remove(B);
    let stop = TransportAction::StopSending {
        stream_id: THEIRS,
        code: CODE,
    };
    assert_eq!(receiver.host.actions(), [stop]);
    receiver.data();
    receiver.assert_empty();
}

#[test]
fn a_paused_request_keeps_its_data() {
    let mut receiver = Receiver::new();
    receiver.subscribe(A, TrackState::Accepted);
    receiver.subgroup(THEIRS, true);
    let (context, output) = (&receiver.host.context, &mut receiver.host.output);
    receiver.receive.pause_request(context, output, A);
    assert!(receiver.receive.is_paused(A) && !receiver.receive.has_data());
    receiver.remove(A);
    assert!(receiver.receive.is_paused(A), "it can still be read");
    let (context, output) = (&receiver.host.context, &mut receiver.host.output);
    receiver.receive.unpause_request(context, output, A);
    assert_eq!(receiver.data().len(), 4);
    receiver.assert_empty();
}

#[test]
fn a_fetch_ends_once() {
    let mut receiver = Receiver::new();
    receiver.receive.add_fetch(A);
    assert_eq!(receiver.receive.fetch(A), Some(FetchData::NotBegun));
    assert_eq!(receiver.receive.end_fetch(A), Some(FetchData::NotBegun));
    assert_eq!(receiver.receive.end_fetch(A), Some(FetchData::Ended));
    assert_eq!(receiver.receive.end_fetch(B), None);
    receiver.remove(A);
    receiver.assert_empty();
}
