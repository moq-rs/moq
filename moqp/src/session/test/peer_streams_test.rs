use super::*;
use crate::session::peer_streams::{MAX_EARLY_STREAMS, PeerStream, PeerStreams};
use crate::session::request_stream::RequestStream;
use crate::settings::{BufferingThresholds, MoQSettings};

#[test]
fn only_requests_keep_the_session_open() {
    let mut streams = PeerStreams::default();
    streams.insert(THEIRS, PeerStream::Discard);
    assert!(streams.contains(THEIRS) && !streams.has_requests());
    let request = RequestStream::of_peer(THEIRS);
    streams.insert(THEIRS, PeerStream::Request(request));
    assert!(streams.is_request(THEIRS) && streams.has_requests());
    streams.remove(THEIRS);
    assert!(!streams.contains(THEIRS) && !streams.has_requests());
}

#[test]
fn an_early_stream_is_paused_when_it_is_full() {
    let settings = MoQSettings::default()
        .with_buffering_thresholds(BufferingThresholds::default().with_per_stream_receive(10));
    let mut host = Host::with(settings);
    let (context, output) = (&host.context, &mut host.output);
    let mut streams = PeerStreams::default();
    assert!(!streams.on_early_data(context, output, THEIRS, 1, false));
    assert!(streams.add_early(context, output, THEIRS, false, 9, false));
    assert!(streams.on_early_data(context, output, THEIRS, 1, false));
    streams.on_early_data(context, output, THEIRS, 1, false);
    streams.check(&host.context, false);
    let readable = |enabled| TransportAction::SetReadable {
        stream_id: THEIRS,
        enabled,
    };
    assert_eq!(host.actions(), [readable(false)], "only once");

    let early = streams.take_early().remove(0);
    let released = early.release(&host.context, &mut host.output);
    assert_eq!(released, (THEIRS, false));
    assert_eq!(host.actions(), [readable(true)]);
    assert!(!streams.is_early(THEIRS));
    streams.check(&host.context, false);
}

#[test]
fn there_are_only_so_many_early_streams() {
    let mut host = Host::new();
    let (context, output) = (&host.context, &mut host.output);
    let mut streams = PeerStreams::default();
    let mut add = |streams: &mut PeerStreams, id| {
        streams.add_early(context, output, StreamId::Peer(id), false, 1, false)
    };
    for id in 0..MAX_EARLY_STREAMS as u64 {
        assert!(add(&mut streams, id));
    }
    assert!(!add(&mut streams, 1000));
    streams.remove_early(THEIRS);
    streams.check(&host.context, false);
    assert!(add(&mut streams, 1000));
}
