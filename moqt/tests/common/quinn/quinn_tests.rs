//! What only the transport on `quinn` can do: ECN, and the same again.

use std::time::Duration;

use moqt::proto::Version;
use rstest::rstest;

use Version::{Draft18, Draft22};

use crate::common::live::{Show, Track};
use crate::common::priority_tests::options as link_options;
use crate::simulation::Options;

const SECOND: Duration = Duration::from_secs(1);

const fn ms(ms: u64) -> Duration {
    Duration::from_millis(ms)
}

/// The queue says that it gets full, before it has to drop anything.
#[rstest]
fn a_marked_packet_slows_the_sender_down(#[values(Draft18, Draft22)] version: Version) {
    let mut options = Options::new(version);
    options.down.bits_per_second = 3_000_000;
    options.down.marks = true;
    let track = Track::new("video", 128, 20_000, 25);
    let show = Show::begin(&options, &[track], 5 * SECOND);
    show.play_until(5 * SECOND);
    let path = *show.simulation.server_path.lock().unwrap();
    let (marked, lost) = show.simulation.down(|down| (down.marked, down.lost));
    assert!(marked > 0);
    assert!(path.congestion_events > 0);
    assert_eq!((path.lost_packets, lost), (0, 0));
}

/// Otherwise nothing that is measured here could be compared.
#[rstest]
fn the_same_seed_gives_the_same_result(#[values(Draft18, Draft22)] version: Version) {
    let mut options = link_options(version, 3_000, ms(20), 100);
    options.down.lost_per_mille = 20;
    let mut video = Track::new("video", 128, 4_500, 25);
    video.params.object_delivery_timeout = Some(SECOND);
    let tracks = [Track::new("audio", 0, 64, 50), video];
    let run = |options: &Options| Show::run(options, &tracks, 4 * SECOND);
    let first = run(&options);
    assert_eq!(first, run(&options));
    options.seed = 2;
    assert_ne!(first, run(&options));
}
