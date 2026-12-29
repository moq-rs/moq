//! Whether what is more important arrives first when the link is too slow.

use std::time::Duration;

use moqt::proto::{
    Command, ControlMessage, GroupOrder, RequestId, RequestUpdate, RequestUpdateParameters, Version,
};
use rstest::rstest;

use Version::{Draft18, Draft22};

use crate::live::{Report, Show, Track};
use crate::network::Link;
use crate::simulation::Options;

const SECOND: Duration = Duration::from_secs(1);

const fn ms(ms: u64) -> Duration {
    Duration::from_millis(ms)
}

/// The queue in milliseconds of sending.
fn options(version: Version, kbps: u64, delay: Duration, queue_ms: u64) -> Options {
    let link = Link {
        bits_per_second: kbps * 1000,
        delay,
        queue: usize::try_from(kbps * queue_ms / 8).unwrap(),
        lost_per_mille: 0,
        ..Link::default()
    };
    let mut options = Options::new(version);
    (options.up, options.down) = (link, link);
    options
}

fn assert_complete(report: &Report, name: &str) {
    let arrived = report.arrivals[name].len() as u64;
    assert_eq!(arrived, report.made[name], "{name}");
}

/// PRI-1, PRI-3.
#[rstest]
#[case(3_000, ms(20), 100)]
#[case(3_000, ms(100), 200)]
#[case(20_000, ms(50), 100)]
fn important_data_overtakes_the_rest(
    #[values(Draft18, Draft22)] version: Version,
    #[case] kbps: u64,
    #[case] delay: Duration,
    #[case] queue_ms: u64,
) {
    let options = options(version, kbps, delay, queue_ms);
    // Together they need more than the link has.
    let audio = Track::new("audio", 0, 64, 50);
    let base = Track::new("base", 64, kbps / 3, 25);
    let high = Track::new("high", 128, kbps, 25);
    let mut report = Show::run(&options, &[high, base, audio], 10 * SECOND);
    // Nothing has a timeout, so nothing may be missing.
    for name in ["audio", "base", "high"] {
        assert_complete(&report, name);
    }
    // The congestion control has found out by then what the link can do. The queue of
    // the link is full all the time, and the adapter can only add little to that.
    report.drop_made_before(3 * SECOND);
    let link = delay + ms(queue_ms);
    assert!(report.latency("audio", 95) < link + ms(20));
    assert!(report.latency("base", 90) < link + ms(80));
    assert!(report.latency("high", 50) > SECOND);
}

/// A subscriber that wants to see what happens now, not what has happened.
#[rstest]
fn the_newest_group_overtakes_older_ones(#[values(Draft18, Draft22)] version: Version) {
    let options = options(version, 3_000, ms(20), 100);
    let mut video = Track::new("video", 128, 4_500, 25);
    let run = |video: &Track| Show::run(&options, std::slice::from_ref(video), 6 * SECOND);

    let oldest_first = run(&video);
    assert_complete(&oldest_first, "video");
    assert!(oldest_first.latency("video", 90) > SECOND);

    video.params.group_order = Some(GroupOrder::NewestFirst);
    let newest_first = run(&video);
    // Most of a group arrives while it is the newest one.
    assert!(newest_first.latency("video", 50) < SECOND);
    assert!(newest_first.latency("video", 50) < oldest_first.latency("video", 50) / 2);

    // What is too old is not sent, so that there is room for the rest.
    video.params.object_delivery_timeout = Some(SECOND);
    // Less important data from long ago makes no difference.
    let mut first = Track::new("first", 200, 8, 1);
    first.interval = 100 * SECOND;
    let with_timeout = Show::run(&options, &[first, video], 6 * SECOND);
    assert!(with_timeout.arrivals["video"].len() < 150);
    assert!(with_timeout.latency("video", 90) < ms(1200));
    assert!(with_timeout.latency("video", 100) < ms(1500));
}

/// After a loss, the congestion window is smaller than what is under way. Then only
/// the most important data may still go out, and it must not queue behind the rest.
/// So not even the worst audio object is late, from the first second on.
#[rstest]
#[case(3_000, ms(20), 100)]
#[case(2_000, ms(40), 150)]
fn a_loss_does_not_hold_up_what_is_urgent(
    #[values(Draft18, Draft22)] version: Version,
    #[case] kbps: u64,
    #[case] delay: Duration,
    #[case] queue_ms: u64,
) {
    let options = options(version, kbps, delay, queue_ms);
    let audio = Track::new("audio", 0, 64, 50);
    let video = Track::new("video", 128, 2 * kbps, 25);
    let report = Show::run(&options, &[video, audio], 6 * SECOND);
    assert!(report.lost_packets > 10);
    let worst = report.latency("audio", 100);
    assert!(worst < delay + ms(queue_ms) + ms(20), "{worst:?}");
}

/// The streams that are open already follow, too.
#[rstest]
fn an_update_changes_the_priority(#[values(Draft18, Draft22)] version: Version) {
    let options = options(version, 3_000, ms(20), 100);
    let tracks = [
        Track::new("a", 100, 2_000, 25),
        Track::new("b", 200, 2_000, 25),
    ];
    let mut show = Show::begin(&options, &tracks, 10 * SECOND);
    show.play_until(4 * SECOND - ms(500));
    let mut params = RequestUpdateParameters::default();
    params.priority = Some(250);
    let update = RequestUpdate::new(RequestId::Local(0), params);
    let command = Command::Control {
        request_id: RequestId::Local(2),
        message: ControlMessage::RequestUpdate(update),
    };
    show.simulation.client_command(command).unwrap();
    show.play();
    let report = show.finish();
    let mean = |name, from: Duration, to: Duration| {
        let arrivals = report.arrivals[name].iter();
        let made = arrivals.filter(|a| (from..to).contains(&a.made_at));
        let latencies: Vec<_> = made.map(|a| a.latency).collect();
        latencies.iter().sum::<Duration>() / u32::try_from(latencies.len()).unwrap()
    };
    let (middle, end) = (4 * SECOND, 10 * SECOND);
    assert!(mean("a", SECOND, 3 * SECOND) < ms(200));
    assert!(mean("b", SECOND, 3 * SECOND) > ms(400));
    // `b` still has to catch up.
    assert!(mean("a", middle + SECOND, end) > ms(400));
    assert!(mean("b", middle + 4 * SECOND, end) < ms(200));
}

#[rstest]
fn equal_requests_share_the_link(#[values(Draft18, Draft22)] version: Version) {
    let options = options(version, 3_000, ms(20), 100);
    let tracks = ["a", "b", "c"].map(|name| Track::new(name, 128, 2_000, 25));
    let report = Show::run(&options, &tracks, 4 * SECOND);
    let latencies = ["a", "b", "c"].map(|name| report.latency(name, 50));
    let (min, max) = (latencies.iter().min(), latencies.iter().max());
    assert!(*max.unwrap() < *min.unwrap() * 11 / 10, "{latencies:?}");
}

#[rstest]
fn a_link_is_used_well(#[values(Draft18, Draft22)] version: Version) {
    let options = options(version, 3_000, ms(100), 200);
    let bulk = Track::new("bulk", 128, 12_000, 25);
    let report = Show::run(&options, &[bulk], 3 * SECOND);
    let seconds = (report.latency("bulk", 100) + 3 * SECOND).as_secs_f64();
    let used = report.delivered_bytes as f64 * 8.0 / seconds / 3_000_000.0;
    assert!(used > 0.88, "{used}");
}

/// Otherwise nothing that is measured here could be compared.
#[rstest]
fn the_same_seed_gives_the_same_result(#[values(Draft18, Draft22)] version: Version) {
    let mut options = options(version, 3_000, ms(20), 100);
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
