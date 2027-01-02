use moqp::object::{BeginSubgroupOptions, SubgroupIdFormat, TrackItem};
use moqp::{Command, RequestId};

use super::{S, datagram, key};
use crate::SubscriberId;
use crate::relay::peers::{ITEMS_PER_TURN, Next, Peers, Reader, Request};
use crate::relay::{SessionId, TrackId};

fn begin() -> TrackItem {
    TrackItem::BeginSubgroup {
        data_stream_id: S,
        group: 0,
        subgroup: SubgroupIdFormat::Zero,
        priority: None,
        options: BeginSubgroupOptions::default(),
    }
}

fn cancel() -> Command {
    Command::Cancel {
        request_id: RequestId::Peer(0),
        code: None,
    }
}

fn reader(subscriber: u64) -> Reader {
    Reader::Subscriber(TrackId(1), SubscriberId(subscriber))
}

/// What comes next, in short.
fn next(peers: &mut Peers) -> Option<(u64, &'static str)> {
    Some(match peers.poll_next()? {
        Next::Command(command) => (command.session_id.0, "command"),
        Next::News(key) => (key.0.0, "news"),
        Next::Again(data) => (data.session_id.0, "again"),
        Next::Read(session_id, _) => (session_id.0, "read"),
    })
}

/// An old ID never means a new session.
#[test]
fn ids_are_not_used_again() {
    let mut peers = Peers::default();
    let one = peers.add();
    peers.remove(one);
    assert_ne!(peers.add(), one);
}

#[test]
fn nothing_is_left_of_a_session() {
    let mut peers = Peers::default();
    let (one, two) = (peers.add(), peers.add());
    for session_id in [one, two] {
        peers.command(session_id, cancel());
        peers.mark_ready(session_id, reader(0));
    }
    peers.remove(one);
    assert_eq!(peers.num_commands(), 1);
    assert_eq!(next(&mut peers), Some((two.0, "command")));
    assert!(!peers.has_commands());
    peers.command(one, cancel());
    assert!(!peers.has_commands());
    assert_eq!(next(&mut peers), Some((two.0, "read")));
    peers.remove(two);
    assert!(peers.leftovers().iter().all(|(_, left)| *left == 0));
}

#[test]
fn who_goes_away_gets_no_requests() {
    let mut peers = Peers::default();
    let one = peers.add();
    assert!(peers.is_usable(one));
    peers.set_going_away(one);
    assert!(!peers.is_usable(one));
    assert!(!peers.is_usable(SessionId(7)));
}

/// A session without room for a stream gets nothing until it has some. The others go on.
#[test]
fn a_full_session_is_left_out() {
    let mut peers = Peers::default();
    let (one, two) = (peers.add(), peers.add());
    peers.set_request(key(one.0, 0), Request::SubscribeNamespace);
    peers.mark_ready(one, reader(0));
    peers.refuse(key(one.0, 0), S, begin());
    assert_eq!(peers.refused().count(), 1);
    assert_eq!(next(&mut peers), None);
    peers.mark_ready(two, reader(1));
    assert_eq!(next(&mut peers), Some((two.0, "read")));
    peers.mark_read(two, reader(1));

    peers.has_room(one);
    assert_eq!(next(&mut peers), Some((one.0, "again")));
    assert_eq!(next(&mut peers), Some((one.0, "read")));
}

/// Within a stream, what was refused waits for the stream alone.
#[test]
fn a_refused_item_waits_for_its_stream() {
    let mut peers = Peers::default();
    let one = peers.add();
    let key = key(one.0, 0);
    peers.refuse(key, S, TrackItem::EndOfSubgroup { data_stream_id: S });
    peers.mark_ready(one, reader(0));
    assert_eq!(next(&mut peers), Some((one.0, "read")));
    peers.unblock(key, S);
    assert_eq!(next(&mut peers), Some((one.0, "again")));
    assert_eq!(peers.refused().count(), 0);

    // With the request, the item goes too.
    peers.refuse(key, S, datagram(0));
    peers.remove_request(key);
    assert_eq!(peers.refused().count(), 0);
}

/// Each of them may have any amount, so they take turns. Whoever has little does not lose its turn.
#[test]
fn sessions_have_turns() {
    let mut peers = Peers::default();
    let ids: Vec<_> = (0..3).map(|_| peers.add()).collect();
    for id in &ids {
        peers.mark_ready(*id, reader(0));
    }
    let turn = |peers: &mut Peers, id: SessionId| {
        for _ in 0..ITEMS_PER_TURN {
            assert_eq!(next(peers), Some((id.0, "read")));
        }
    };
    for id in [0, 1, 2, 0] {
        turn(&mut peers, ids[id]);
    }
    // The second one has only one item.
    assert_eq!(next(&mut peers), Some((1, "read")));
    peers.mark_read(ids[1], reader(0));
    turn(&mut peers, ids[2]);
    peers.remove(ids[0]);
    // There is nobody else.
    turn(&mut peers, ids[2]);
    turn(&mut peers, ids[2]);
}

/// The commands of a session go before its news and its data, but not before those of another one.
#[test]
fn commands_wait_for_their_turn() {
    let mut peers = Peers::default();
    let (one, two) = (peers.add(), peers.add());
    for _ in 0..2 * ITEMS_PER_TURN {
        peers.command(one, cancel());
    }
    peers.mark_ready(two, reader(0));
    peers.command(two, cancel());
    peers.set_news(key(two.0, 0), true);
    for _ in 0..ITEMS_PER_TURN {
        assert_eq!(next(&mut peers), Some((one.0, "command")));
    }
    // Data does not need the news, so these two alternate.
    for what in ["command", "news", "read", "news", "read", "news"] {
        assert_eq!(next(&mut peers), Some((two.0, what)));
    }
    peers.set_news(key(two.0, 0), false);
    assert_eq!(next(&mut peers), Some((two.0, "read")));
    peers.mark_read(two, reader(0));
    for _ in 0..ITEMS_PER_TURN {
        assert_eq!(next(&mut peers), Some((one.0, "command")));
    }
    assert_eq!(next(&mut peers), None);
    assert!(!peers.has_commands());

    // No room for data is room enough for commands.
    peers.refuse(key(one.0, 0), S, begin());
    peers.command(one, cancel());
    assert_eq!(next(&mut peers), Some((one.0, "command")));
    assert_eq!(next(&mut peers), None);
}
