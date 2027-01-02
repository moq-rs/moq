use bytes::Bytes;

use super::*;
use crate::session::control_streams::ControlStreams;
use crate::session::stream_credit::StreamCredit;

#[test]
fn credit_is_spent_once() {
    let mut credit = StreamCredit::default();
    assert_eq!(credit.open_uni(), None);
    credit.add_uni(2);
    credit.add_bidi(1);
    let opened = [credit.open_uni(), credit.open_bidi(), credit.open_uni()];
    assert!(opened.iter().all(Option::is_some));
    assert!(opened[0] != opened[1] && opened[1] != opened[2] && opened[0] != opened[2]);
    assert_eq!((credit.uni(), credit.open_uni()), (0, None));
    assert_eq!(credit.open_bidi(), None);
    credit.add_uni(u64::MAX);
    credit.add_uni(1);
    assert_eq!(credit.uni(), u64::MAX);
}

#[test]
fn a_datagram_has_to_fit() {
    let mut credit = StreamCredit::default();
    assert!(!credit.fits_datagram(1));
    credit.set_max_datagram_size(Some(10));
    assert!(credit.fits_datagram(10) && !credit.fits_datagram(11));
    credit.set_max_datagram_size(None);
    assert!(!credit.fits_datagram(1));
}

#[test]
fn the_setup_goes_first_on_our_stream() {
    let mut host = Host::new();
    let mut control = ControlStreams::new(Bytes::from_static(b"setup"));
    control.send_goaway(&host.context, &mut host.output, Bytes::from_static(b"bye"));
    assert!(control.has_sent_goaway() && control.is_draining() && !control.is_open());
    assert_eq!(host.actions(), []);
    control.open(&host.context, &mut host.output, OURS);
    assert!(control.is_ours(OURS));
    let actions = host.actions();
    assert!(matches!(
        actions[0],
        TransportAction::CreateUniStream { .. }
    ));
    let written: Vec<_> = actions[1..]
        .iter()
        .map(|action| match action {
            TransportAction::WriteStreamData { data, .. } => &data[..],
            other => panic!("{other:?}"),
        })
        .collect();
    assert_eq!(written, [&b"setup"[..], b"bye"]);
}

#[test]
fn both_setups_make_it_complete() {
    let mut host = Host::new();
    let mut control = ControlStreams::new(Bytes::new());
    assert!(control.on_peer_stream());
    assert!(!control.on_peer_stream(), "a second one");
    assert!(!control.has_peer_setup());
    control.on_peer_setup(crate::message::Setup::default());
    assert!(control.has_peer_setup() && !control.is_setup_complete());
    control.open(&host.context, &mut host.output, OURS);
    assert!(control.is_setup_complete());
}
