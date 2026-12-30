<h1 align="center">
 <a href="https://moq.rs"><img src="https://raw.githubusercontent.com/moq-rs/moq-rs.github.io/master/res/moq-rs.png" alt="moq.rs"></a>
 <br>
</h1>
<p align="center">
 <a href="https://github.com/moq-rs/moq/actions">
  <img src="https://github.com/moq-rs/moq/workflows/cargo/badge.svg">
 </a>
 <a href="https://deps.rs/repo/github/moq-rs/moq">
  <img src="https://deps.rs/repo/github/moq-rs/moq/status.svg">
 </a>
 <a href="https://crates.io/crates/moqr">
  <img src="https://img.shields.io/crates/v/moqr.svg">
 </a>
 <a href="https://docs.rs/moqr">
  <img src="https://docs.rs/moqr/badge.svg">
 </a>
 <a href="https://doc.rust-lang.org/1.6.0/complement-project-faq.html#why-dual-mitasl2-license">
  <img src="https://img.shields.io/badge/license-MIT%2FApache--2.0-blue" alt="License: MIT/Apache 2.0">
 </a>
</p>
<p align="center">
 Media over QUIC - Relay
</p>

`MoQRelay` takes each track once from its publisher and gives it to many subscribers, each with its
own filter, priority and pace. Publishers and subscribers may use different drafts, 18 or 22.

- Subscribers find a publisher by its namespaces, and may wait for one.
- Each new subscriber can have the past of a track, from the cache or from the publisher.
- A slow subscriber holds up nobody. When too much waits for it, it gives up its oldest streams.
- If a publisher goes away, another one of the same track takes over.
- All memory has a limit, in `RelaySettings` and `CacheSettings`.

## In a program

It is Sans-IO: no sockets, no tasks and no clock. The sessions come from
[`moqp`](https://crates.io/crates/moqp), or from [`moqt`](https://crates.io/crates/moqt) as
`MoQRelaySession`. The relay takes what all of them have to say, and tells them what to do. Each message
has the ID of its session in front:

| Method | What for |
| --- | --- |
| `add_session`, `session_ready`, `remove_session` | sessions come and go |
| `handle_event`, `handle_read` | requests and objects of a session |
| `poll_event`, `poll_write`, or `flush` for both | commands and objects for a session |
| `handle_timeout`, `poll_timeout` | the time |
| `goaway` | asks all clients to leave |

```rust
use std::time::{Duration, Instant};

use moqr::{CacheSettings, MoQRelay, RelaySettings, SessionId};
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
relay.add_session(SessionId::new(1));
assert!(relay.poll_event().is_none(), "nobody has asked for anything");
```

[`moq_relay_server`](https://github.com/moq-rs/moq/tree/master/examples/examples/relay/moq_relay_server.rs)
is a complete program, for QUIC and WebTransport on one port, and
[`relay.rs`](https://github.com/moq-rs/moq/tree/master/examples/examples/util/relay.rs) is its loop, with
one task for each session:

```bash
cargo run -p examples --example moq_relay_server -- --cert cert.pem --key key.pem
```

## Settings

| `RelaySettings` | Default | |
| --- | --- | --- |
| `cache` | on | `None`: every FETCH goes to the publisher |
| `cache.max_cached_tracks` | 100 | what was not used for the longest time goes first |
| `cache.max_cached_groups_per_track` | 3 | |
| `cache.max_cached_bytes` | 16 MiB | of all tracks |
| `forwarder.max_bytes` | 16 MiB | of one track, for subscribers that are behind |
| `forwarder.max_datagrams` | 64 | for one subscriber |
| `allowed_namespace_prefix` | everything | others may not be published here |
| `max_rendezvous_timeout` | 30 s | how long a subscriber may wait for its publisher |
| `max_fetch_bytes` | 256 KiB | of one FETCH. If there is more, the publisher waits |
| `max_tracks_filter_ranges` | 4,096 | in the filters of all SUBSCRIBE_TRACKS together |

## Range filters

A subscriber at draft 22 can ask for a part of the objects, and with SUBSCRIBE_TRACKS for a part of the
tracks. The publisher needs to know nothing of that, and may well use draft 18: the relay asks it for all
objects, and leaves out what does not pass on the way to the subscriber. So the cache has everything, for
those who come later. The price is that filters do not save anything between the relay and the publisher.

If all SUBSCRIBE_TRACKS together have too many ranges, a new one is refused with CONFLICTING_FILTERS.

## Parts of it

`MoQSubscriptionForwarder` gives one track to many subscribers, and `MoQCache` keeps objects. Both also work
without the relay. The chat among the
[examples](https://github.com/moq-rs/moq/tree/master/examples) uses a forwarder in this way.

Who may do what is not up to the relay. A program can look at each request before the relay gets it, and
answer it itself.
