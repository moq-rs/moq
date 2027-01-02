//! The parts of the relay, each on its own. What they do together is in `crate::test`.

mod fetches_test;
mod namespaces_test;
mod peers_test;
mod tracks_test;

use bytes::Bytes;
use moqp::RequestId;
use moqp::object::{DataStreamId, ObjectHeader, TrackItem};
use moqp::track::{AbsoluteLocation, FullTrackName, TrackNamespace};

use super::{RequestKey, SessionId};

const S: DataStreamId = DataStreamId::new(1);

fn key(session: u64, request: u64) -> RequestKey {
    (SessionId(session), RequestId::Peer(request))
}

fn name(track: &str) -> FullTrackName {
    FullTrackName::new(TrackNamespace::new(["live"]), Bytes::from(track.to_owned()))
}

fn at(group: u64, object: u64) -> AbsoluteLocation {
    AbsoluteLocation::new(group, object)
}

fn datagram(group: u64) -> TrackItem {
    TrackItem::Datagram {
        header: ObjectHeader::new(group, 0),
        payload: Bytes::from_static(b"d"),
        last_in_group: false,
        at: std::time::Instant::now(),
    }
}
