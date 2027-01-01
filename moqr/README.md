<h1 align="center">
 <a href="https://moq.rs"><img src="https://raw.githubusercontent.com/moq-rs/moq-rs.github.io/master/res/moq-rs.png" alt="moq.rs"></a>
 <br>
</h1>
<p align="center">
 <a href="https://github.com/moq-rs/moq/actions">
  <img src="https://github.com/moq-rs/moq/workflows/cargo/badge.svg" alt="Build status">
 </a>
 <a href="https://deps.rs/repo/github/moq-rs/moq">
  <img src="https://deps.rs/repo/github/moq-rs/moq/status.svg" alt="Dependency status">
 </a>
 <a href="https://crates.io/crates/moqr">
  <img src="https://img.shields.io/crates/v/moqr.svg" alt="crates.io">
 </a>
 <a href="https://docs.rs/moqr">
  <img src="https://docs.rs/moqr/badge.svg" alt="Documentation">
 </a>
 <a href="https://doc.rust-lang.org/1.6.0/complement-project-faq.html#why-dual-mitasl2-license">
  <img src="https://img.shields.io/badge/license-MIT%2FApache--2.0-blue" alt="License: MIT/Apache 2.0">
 </a>
</p>
<p align="center">
 Media over QUIC - Relay
</p>

`moqr` is a relay for [Media over QUIC Transport][draft] (MOQT), as a Sans-IO library. It takes each track
once from its publisher and gives it to many subscribers, each with its own filter, priority and pace.

- **Any mix of drafts.** Publishers and subscribers may use draft 18 or 22.
- **Finds publishers** by their namespaces. A subscriber may come first, and wait for one.
- **Has the past of a track,** from its cache or from the publisher.
- **A slow subscriber holds up nobody.** When too much waits for it, it loses its oldest streams.
- **Changes the publisher.** If one goes away, another one of the same track takes over.
- **All memory has a limit.**

It has no sockets, no tasks and no clock. For a relay that is ready to run, see
[`moq_relay_server`](#a-complete-relay).

## Installation

```toml
[dependencies]
moqr = "0.2"
moqp = "0.2"
sansio = "2"
```

## In a program

The sessions come from [`moqp`](https://crates.io/crates/moqp), or from
[`moqt`](https://crates.io/crates/moqt) as `MoQTSession<Relay>`. The relay takes what all of them have to say,
and tells them what to do. Each message has the ID of its session in front:

| Method | What for |
| --- | --- |
| `add_session`, `session_ready`, `remove_session` | sessions come and go |
| `handle_event`, `handle_read` | requests and objects of a session |
| `flush`, or `poll_event` and `poll_write` | commands and objects for a session |
| `handle_timeout`, `poll_timeout` | the time |
| `goaway` | asks all clients to leave |

```rust
use moqp::{Error, Event, Timed};
use moqr::{MoQRelay, RelayAction, SessionId, SessionMessage};
use sansio::Protocol;

/// A session has an event, and the relay says what follows from it.
fn on_event(
    relay: &mut MoQRelay,
    session_id: SessionId,
    event: Timed<Event>,
    mut run: impl FnMut(SessionId, RelayAction) -> Result<(), Error>,
) -> Result<(), Error> {
    let now = event.now;
    relay.handle_event(Timed::new(now, SessionMessage::new(session_id, event.message)))?;
    // `run` calls `handle_event` or `handle_write` of the session, and returns its error.
    // 500 at a time. With threads, let others have the relay in between.
    while relay.flush(now, 500, |session_id, action| run(session_id, action.message)) {}
    Ok(())
}
```

The [documentation](https://docs.rs/moqr) has a complete example.

## A complete relay

[`moq_relay_server`](https://github.com/moq-rs/moq/tree/master/moqx/bin/relay/moq_relay_server.rs) is
a relay for QUIC and WebTransport on one port. Its loop is in
[`relay.rs`](https://github.com/moq-rs/moq/tree/master/moqx/src/relay.rs), with one task for each
session:

```bash
cargo run -p moqx --bin moq_relay_server -- --cert cert.pem --key key.pem
```

## Settings

```rust
use std::time::{Duration, Instant};

use moqr::{CacheSettings, MoQRelay, RelaySettings};
use moqp::TrackNamespace;
use sansio::Protocol;

let mut cache = CacheSettings::default();
cache.max_cached_groups_per_track = 10;
cache.max_cached_bytes = 64 << 20;

let mut settings = RelaySettings::default();
settings.cache = Some(cache);
settings.allowed_namespace_prefix = TrackNamespace::new(["live"]);
settings.max_rendezvous_timeout = Duration::from_secs(10);

let mut relay = MoQRelay::new(Instant::now(), settings);
let session_id = relay.add_session();
assert!(relay.poll_event().is_none(), "nobody has asked for anything");
```

| `RelaySettings` | Default | |
| --- | --- | --- |
| `cache` | on | `None`: every FETCH goes to the publisher |
| `cache.max_cached_tracks` | 100 | what was not used for the longest time goes first. Zero in any of the three: no cache |
| `cache.max_cached_groups_per_track` | 3 | |
| `cache.max_cached_bytes` | 16 MiB | of all tracks, with the objects that are still arriving |
| `forwarder.max_bytes` | 16 MiB | of one track, for subscribers that are behind |
| `forwarder.max_datagrams` | 64 | for one subscriber |
| `allowed_namespace_prefix` | everything | others may not be published here |
| `publisher_policy` | `LastWins` | who has a track that two sessions publish. With `FirstWins`, nobody can take it away, but a publisher that has lost its connection can only return when its old session has timed out |
| `max_rendezvous_timeout` | 30 s | how long a subscriber may wait for its publisher |
| `max_fetch_bytes` | 256 KiB | of one FETCH. If there is more, the publisher waits |
| `max_tracks_filter_ranges` | 4,096 | in the filters of all SUBSCRIBE_TRACKS together |

`MoQRelay::backlog()` says how much of all this is in use: what waits for slow subscribers, what waits for an
answer, what the cache has, and how many commands wait for `flush`. One event can lead to a command for every session or every track.
So a program that takes new events before `flush` has returned `false` should take no more while `num_commands()` is
large.

The relay does not decide who may do what, apart from `allowed_namespace_prefix` and `publisher_policy`. A program
can look at each request before the relay gets it, and answer it itself. The
[documentation](https://docs.rs/moqr) has an example, and `Relay::with_authorization` in
[`relay.rs`](https://github.com/moq-rs/moq/tree/master/moqx/src/relay.rs) does the same for real sessions.

## Range filters

A subscriber at draft 22 can ask for a part of the objects, and with SUBSCRIBE_TRACKS for a part of the
tracks. The publisher needs to know nothing of that, and may well use draft 18: the relay asks it for all
objects, and leaves out what does not pass on the way to the subscriber. So the cache has everything, for
those who come later. The price is that filters do not save anything between the relay and the publisher.

If all SUBSCRIBE_TRACKS together have too many ranges, a new one is refused with CONFLICTING_FILTERS.

## One track for many, without a relay

`MoQSubscriptionForwarder` is the part that gives one track to many subscribers. It also works on its own, for
a publisher that serves its subscribers itself, like the chat in
[MoQ X Apps](https://github.com/moq-rs/moq/tree/master/moqx).

## Documentation

- [API documentation](https://docs.rs/moqr), with a guide
- [The repository](https://github.com/moq-rs/moq)

## Minimum supported Rust version

Rust 1.89.

## License

Licensed under either of [Apache License, Version 2.0](https://github.com/moq-rs/moq/blob/master/LICENSE-APACHE)
or [MIT license](https://github.com/moq-rs/moq/blob/master/LICENSE-MIT) at your option.

[draft]: https://www.ietf.org/archive/id/draft-ietf-moq-transport-22.txt
