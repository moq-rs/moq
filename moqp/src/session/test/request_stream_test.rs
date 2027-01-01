use bytes::Bytes;

use super::*;
use crate::ResetStreamErrorCode;
use crate::session::request_stream::{MAX_UNREAD_REQUEST_BYTES, RequestStream};

const CODE: ResetStreamErrorCode = ResetStreamErrorCode::CANCELLED;

fn message(text: &'static str) -> Bytes {
    Bytes::from_static(text.as_bytes())
}

#[test]
fn messages_wait_for_credit_in_their_order() {
    let mut host = Host::new();
    let mut stream = RequestStream::waiting();
    let (context, output) = (&host.context, &mut host.output);
    assert_eq!(stream.send(context, output, message("one"), false), None);
    assert_eq!(stream.send(context, output, message("two"), true), None);
    // The FIN was the last of it.
    assert_eq!(stream.send(context, output, message("no"), false), None);
    assert!(stream.has_send_ended());
    assert_eq!(stream.stream_id(), None);
    assert_eq!(output.poll_action(), None);

    assert_eq!(stream.open(context, output, OURS), Some(OURS));
    let actions = host.actions();
    assert!(matches!(
        actions[0],
        TransportAction::CreateBidiStream { .. }
    ));
    let write = |text, fin| TransportAction::WriteStreamData {
        stream_id: OURS,
        data: message(text),
        fin,
    };
    assert_eq!(actions[1..], [write("one", false), write("two", true)]);
    assert_eq!(stream.unwritten(), 6);
    stream.on_written(4);
    stream.on_written(2);
    assert_eq!(stream.unwritten(), 2);
}

#[test]
fn each_half_ends_once() {
    let mut host = Host::new();
    let (context, output) = (&host.context, &mut host.output);
    let mut stream = RequestStream::of_peer(THEIRS);
    assert_eq!(stream.finish(context, output), Some(THEIRS));
    assert_eq!(stream.finish(context, output), None);
    stream.abandon(context, output, CODE);
    stream.on_receive_ended();
    stream.abandon(context, output, CODE);
    let fin = TransportAction::WriteStreamData {
        stream_id: THEIRS,
        data: Bytes::new(),
        fin: true,
    };
    let stop = TransportAction::StopSending {
        stream_id: THEIRS,
        code: CODE,
    };
    assert_eq!(host.actions(), [fin, stop]);

    let (context, output) = (&host.context, &mut host.output);
    let mut stream = RequestStream::of_peer(THEIRS);
    stream.on_receive_ended();
    stream.reset(context, output, CODE);
    stream.reset(context, output, CODE);
    let reset = TransportAction::ResetStream {
        stream_id: THEIRS,
        code: CODE,
    };
    assert_eq!(host.actions(), [reset]);
}

#[test]
fn reading_stops_when_too_much_waits() {
    let mut host = Host::new();
    let mut stream = RequestStream::of_peer(THEIRS);
    let readable = |enabled| TransportAction::SetReadable {
        stream_id: THEIRS,
        enabled,
    };
    stream.push(vec![0; MAX_UNREAD_REQUEST_BYTES - 1].into());
    stream.limit(&host.context, &mut host.output, false);
    assert_eq!(host.actions(), []);
    stream.push(vec![0; 1].into());
    stream.limit(&host.context, &mut host.output, false);
    stream.limit(&host.context, &mut host.output, false);
    assert_eq!(host.actions(), [readable(false)]);
    // Even if nobody reads the rest, it must not block the connection.
    stream.release(&host.context, &mut host.output);
    assert_eq!(host.actions(), [readable(true)]);
}
