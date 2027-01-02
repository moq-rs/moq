use super::*;
use crate::code::SessionCloseErrorCode;
use crate::settings::{EventSettings, MoQSettings};
use crate::timers::TimerId;

const CODE: SessionCloseErrorCode = SessionCloseErrorCode::NO_ERROR;
const SECOND: Duration = Duration::from_secs(1);

#[test]
fn closed_comes_once_and_behind_everything_else() {
    let mut host = Host::new();
    let cancel = Event::Cancel {
        request_id: crate::RequestId::Peer(0),
        code: None,
    };
    host.output.end();
    host.output.emit(&host.context, cancel.clone());
    host.output.finish(&host.context, CODE, true);
    assert!(host.output.is_closed());
    // Data that waits goes first.
    assert_eq!(host.events(), [cancel]);
    let closed = host.output.poll_event(true).map(|event| event.1.message);
    let by_peer = true;
    assert_eq!(
        closed,
        Some(Event::Closed {
            code: CODE,
            by_peer
        })
    );
    assert_eq!(host.output.poll_event(true), None);
}

#[test]
fn closed_has_the_time_of_the_end() {
    let mut host = Host::new();
    let end = host.context.now();
    host.output.end();
    host.output.finish(&host.context, CODE, false);
    host.wait(SECOND);
    assert_eq!(host.output.poll_event(true).unwrap().1.now, end);
}

#[test]
fn there_are_no_timers_after_the_end() {
    let mut host = Host::new();
    host.output.arm(&host.context, TimerId::Setup, SECOND);
    assert!(host.output.is_armed(TimerId::Setup));
    host.output.end();
    host.output.arm(&host.context, TimerId::Setup, SECOND);
    assert_eq!(host.output.next_timeout(), None);
}

#[test]
fn reports_are_only_for_those_who_want_them() {
    let request_id = crate::RequestId::Peer(0);
    let event = crate::stats::MoQStatsEvent::DatagramDropped;
    for stats in [false, true] {
        let settings =
            MoQSettings::default().with_events(EventSettings::default().with_stats(stats));
        let mut host = Host::with(settings);
        host.output
            .publisher_stats(&host.context, request_id, event.clone());
        host.output.set_unsent(3);
        host.output.set_unread(4);
        host.output.set_undecoded(5);
        host.output.emit_buffered(&host.context);
        let buffered = Event::Buffered {
            send: 3,
            receive: 4,
            undecoded: 5,
        };
        let event = event.clone();
        let all = [Event::PublisherStats { request_id, event }, buffered];
        assert_eq!(host.events(), if stats { &all[..] } else { &[] });
    }
}
