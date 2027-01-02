use super::*;
use crate::RequestId;
use crate::code::ResetStreamErrorCode;
use crate::framer::SubgroupHeader;
use crate::object::{BeginSubgroupOptions, DataStreamId, ObjectHeader, SubgroupIdFormat};
use crate::session::bidi_stream_control::TrackSettings;
use crate::session::send_streams::{NewObject, Next, SendRules, SendStreams, StreamName};
use crate::session::track_publisher::TrackPublisher;

const REQUEST: RequestId = RequestId::Peer(0);
const A: StreamName = (REQUEST, DataStreamId::new(1));
const B: StreamName = (REQUEST, DataStreamId::new(2));

/// One accepted subscription.
struct Sender {
    host: Host,
    send: SendStreams,
    settings: TrackSettings,
    publisher: TrackPublisher,
}

impl Sender {
    fn new(is_on_wire: bool) -> Self {
        let mut send = SendStreams::default();
        let settings = TrackSettings::without_data();
        send.add_request(REQUEST, &settings, is_on_wire);
        Self {
            host: Host::new(),
            send,
            settings,
            publisher: TrackPublisher::default(),
        }
    }

    fn rules(&self) -> SendRules<'_> {
        SendRules {
            settings: &self.settings,
            publisher: &self.publisher,
            accepted: true,
        }
    }

    fn add(&mut self, name: StreamName, group: u64) {
        let header = SubgroupHeader {
            track_alias: 0,
            group,
            subgroup: SubgroupIdFormat::Zero,
            priority: None,
            options: BeginSubgroupOptions::default(),
            has_extensions: false,
        };
        let rules = SendRules {
            settings: &self.settings,
            publisher: &self.publisher,
            accepted: true,
        };
        let (context, output) = (&self.host.context, &mut self.host.output);
        self.send.add_subgroup(context, output, name, rules, header);
        self.send.check();
    }

    fn open(&mut self, name: StreamName, stream_id: StreamId) {
        let (context, output) = (&self.host.context, &mut self.host.output);
        assert_eq!(self.send.open(context, output, name, stream_id), None);
        self.send.check();
    }

    /// Returns the request if the stream is over.
    fn end(&mut self, name: StreamName) -> Option<RequestId> {
        let (context, output) = (&self.host.context, &mut self.host.output);
        let ended = self.send.end_of_stream(context, output, name, false);
        self.send.check();
        ended.unwrap()
    }
}

#[test]
fn a_stream_waits_for_its_request_and_then_for_credit() {
    let mut sender = Sender::new(false);
    sender.add(A, 0);
    assert_eq!(sender.send.next_to_open(1), None);
    sender.send.on_request_opened(REQUEST);
    assert_eq!(sender.send.next_to_open(0), None);
    assert_eq!(sender.send.next_to_open(1), Some(A));
    assert_eq!(sender.send.next_to_open(1), None);
}

#[test]
fn the_older_group_is_opened_first() {
    let mut sender = Sender::new(true);
    sender.add(B, 1);
    sender.add(A, 0);
    let opened = [(); 3].map(|()| sender.send.next_to_open(9));
    assert_eq!(opened, [Some(A), Some(B), None]);
}

#[test]
fn a_stream_counts_until_it_is_acknowledged() {
    let mut sender = Sender::new(true);
    sender.add(A, 0);
    let name = sender.send.next_to_open(1).unwrap();
    sender.open(name, OURS);
    assert_eq!(sender.send.by_stream(OURS), Some(A));
    let (context, output) = (&sender.host.context, &mut sender.host.output);
    let header = ObjectHeader::new(0, 0).with_subgroup(0);
    let object = NewObject {
        header: &header,
        length: 0,
        at: context.now(),
    };
    let rules = SendRules {
        settings: &sender.settings,
        publisher: &sender.publisher,
        accepted: true,
    };
    let next = sender.send.begin_object(context, output, A, rules, object);
    assert_eq!(next.unwrap(), Next::Write);
    assert_eq!(sender.send.write_unsent(context, output, A), None);

    // The end of the request may wait for this.
    assert_eq!(sender.end(A), Some(REQUEST));
    assert!(!sender.send.has_streams(REQUEST) && !sender.send.is_idle());
    assert_eq!(sender.send.stream_count(REQUEST), 1);
    assert!(sender.send.unsent_bytes() > 0);
    let (context, output) = (&sender.host.context, &mut sender.host.output);
    sender.send.on_finished(context, output, OURS);
    assert!(sender.send.is_idle());
    assert_eq!(sender.send.unsent_bytes(), 0);
    sender.send.check();
}

#[test]
fn a_cancelled_stream_is_known_until_the_event_is_polled() {
    let mut sender = Sender::new(true);
    sender.add(A, 0);
    let code = ResetStreamErrorCode::CANCELLED;
    let (context, output) = (&sender.host.context, &mut sender.host.output);
    sender.send.cancel_stream(context, output, A, code);
    assert!(sender.send.is_cancelled(A) && !sender.send.contains(A));
    let (request_id, data_stream_id) = A;
    let cancelled = Event::DeliveryCancelled {
        request_id,
        data_stream_id,
        code,
    };
    assert!(sender.host.events().contains(&cancelled));
    // It was never opened, so the peer never hears of it.
    assert_eq!(sender.host.actions(), []);
    sender.send.on_cancel_polled(A);
    assert!(!sender.send.is_cancelled(A));
    assert_eq!(sender.send.unsent_bytes(), 0);
    sender.send.check();
}

#[test]
fn a_paused_subscription_gets_nothing() {
    let mut sender = Sender::new(true);
    let header = ObjectHeader::new(0, 0);
    assert!(sender.rules().check_object(&header).is_ok());
    sender.settings.forward = false;
    assert!(sender.rules().check_object(&header).is_err());
}

#[test]
fn nothing_is_left_of_a_request() {
    let mut sender = Sender::new(true);
    sender.add(A, 0);
    sender.add(B, 1);
    let name = sender.send.next_to_open(1).unwrap();
    sender.open(name, OURS);
    let code = ResetStreamErrorCode::CANCELLED;
    let (context, output) = (&sender.host.context, &mut sender.host.output);
    sender.send.remove_request(context, output, REQUEST, code);
    sender.send.check();
    let leftovers = sender.send.leftovers();
    assert!(
        leftovers.iter().all(|(_, count)| *count == 0),
        "{leftovers:?}"
    );
    let reset = TransportAction::ResetStream {
        stream_id: OURS,
        code,
    };
    assert_eq!(sender.host.actions().last(), Some(&reset));
}
