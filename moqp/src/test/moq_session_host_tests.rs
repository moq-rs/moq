//! The contract between a session and the host that drives it, whatever the host does in its own
//! way: it takes what waits in any order, tells the time late, and ends the session in any state.

use std::time::Duration;

use rstest::rstest;
use sansio::Protocol;

use super::moq_session_random_tests::Random;
use super::moq_session_test_common::*;
use crate::message::Goaway;
use crate::transport::{StreamId, TransportInput};
use crate::{Command, Error, Event, RequestId, Role, Timed, TrackData, Version};

use Version::{Draft18, Draft22};

/// After `Event::Closed`, a session is silent, whatever goes in.
fn assert_silent(pair: &mut Pair) {
    for role in ROLES {
        let now = pair.now + Duration::from_secs(60);
        let end = pair.end(role);
        let is_closed = |event: &&Event| matches!(event, Event::Closed { .. });
        assert_eq!(end.events.iter().filter(is_closed).count(), 1);
        let session = &mut end.session;
        assert!(session.is_closed());
        assert_eq!(session.leftovers(), []);
        for _ in 0..2 {
            assert_eq!(session.poll_write(), None);
            assert_eq!(session.poll_event(), None);
            assert_eq!(session.poll_read(), None);
            assert_eq!(session.poll_timeout(), None);
            session.handle_timeout(now).unwrap();
            session.close(now).unwrap();
            for input in [
                TransportInput::UniStreamCredit { additional: 1 },
                TransportInput::NewBidiStream {
                    stream_id: StreamId::Peer(1_000),
                },
                TransportInput::SessionEnd { code: None },
            ] {
                session.handle_read(Timed::new(now, input)).unwrap();
            }
            let drain = Timed::new(now, Command::Drain);
            assert_eq!(session.handle_event(drain), Err(Error::Closed));
            let data = TrackData::new(RequestId::Peer(0), track_ended());
            let result = session.handle_write(Timed::new(now, data));
            assert_eq!(result, Err(Error::Closed));
        }
    }
}

/// Both sides do what they like, as in the other random test.
fn random_host(version: Version, seed: u64) -> Random {
    let mut random = Random::new(version, seed);
    random.late_timeouts = true;
    for (end, number) in random.pair.ends.iter_mut().zip(1..) {
        let seed = seed.wrapping_mul(0x2545_F491_4F6C_DD1D) ^ number;
        end.drain = Some(Choices::random(seed));
    }
    for _ in 0..500 {
        random.step();
    }
    for role in ROLES {
        random.pair.set_reads(role, true);
    }
    random.pair.window = u64::MAX;
    random.pair.hold_acknowledgements = false;
    random
}

#[rstest]
fn a_host_may_do_things_in_any_order(#[values(Draft18, Draft22)] version: Version) {
    for seed in 1..=300 {
        let mut random = random_host(version, seed);
        let client = Role::Client;
        match seed % 4 {
            // Everything ends one after the other, and then the session does.
            0 => {
                random.end_everything();
                for role in ROLES {
                    random.pair.command(role, Command::Drain).unwrap();
                }
                random.pair.run(&mut random.choices);
                random.pair.wait(Duration::from_secs(3));
            }
            1 => {
                let now = random.pair.now;
                random.pair.end(client).session.close(now).unwrap();
                random.pair.wait(Duration::ZERO);
            }
            // The connection is gone.
            2 => {
                for role in ROLES {
                    let code = None;
                    random.pair.input(role, TransportInput::SessionEnd { code });
                }
            }
            // A second GOAWAY timeout has nothing to wait for.
            _ => {
                let goaway = Goaway::default().with_timeout(Duration::from_secs(1));
                let goaway = Command::Goaway(goaway);
                random.pair.command(client, goaway).unwrap();
                random.pair.wait(Duration::from_secs(10));
            }
        }
        random.pair.run(&mut random.choices);
        assert_silent(&mut random.pair);
    }
}

/// A hash of everything that comes out of both sessions. With `damage`, bytes change on the way.
fn record(version: Version, seed: u64, damage: bool) -> [u64; 2] {
    let mut random = Random::new(version, seed);
    let start = random.pair.now;
    for end in &mut random.pair.ends {
        end.record = Some(Record::new(start));
    }
    for step in 0..600 {
        if damage && step % 50 == 49 {
            random.pair.damage(&mut random.choices);
        }
        random.step();
    }
    random.pair.ends.each_ref().map(|end| {
        let record = end.record.as_ref().unwrap();
        assert!(record.entries > 20);
        record.hash()
    })
}

/// The same input gives the same output. This also compares two versions of the crate, for changes
/// that must not change what it does: with `MOQP_RECORD`, the first run writes the hashes to this
/// file, and the runs after it compare theirs. `MOQP_FUZZ_ROUNDS` is how many seeds there are.
#[test]
fn the_output_only_depends_on_the_input() {
    let rounds = std::env::var("MOQP_FUZZ_ROUNDS").map_or(100, |rounds| rounds.parse().unwrap());
    let mut all = String::new();
    for version in [Draft18, Draft22] {
        for seed in 1..=rounds {
            for damage in [false, true] {
                let hashes = record(version, seed, damage);
                if seed <= 100 {
                    assert_eq!(hashes, record(version, seed, damage), "{version:?} {seed}");
                }
                all += &format!("{version:?} {seed} {damage} {hashes:x?}\n");
            }
        }
    }
    let Ok(path) = std::env::var("MOQP_RECORD") else {
        return;
    };
    match std::fs::read_to_string(&path) {
        Ok(before) => {
            let different = before
                .lines()
                .zip(all.lines())
                .find(|(one, two)| one != two);
            assert_eq!(different, None);
            assert_eq!(before.len(), all.len());
        }
        Err(_) => std::fs::write(&path, all).unwrap(),
    }
}
