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
 <a href="https://crates.io/crates/moqp">
  <img src="https://img.shields.io/crates/v/moqp.svg" alt="crates.io">
 </a>
 <a href="https://docs.rs/moqp">
  <img src="https://docs.rs/moqp/badge.svg" alt="Documentation">
 </a>
 <a href="https://doc.rust-lang.org/1.6.0/complement-project-faq.html#why-dual-mitasl2-license">
  <img src="https://img.shields.io/badge/license-MIT%2FApache--2.0-blue" alt="License: MIT/Apache 2.0">
 </a>
</p>
<p align="center">
 Media over QUIC - Protocol
</p>

`moqp` is the protocol of [Media over QUIC Transport][draft] (MOQT) as a Sans-IO library: the types, the
codec and the state machine of a session, for drafts 18 and 22. It opens no socket, reads no clock, spawns
no task and knows no QUIC library. Bytes go in, bytes and events come out.

- **Complete.** SUBSCRIBE, PUBLISH, FETCH, namespaces, priorities, delivery timeouts, datagrams and range
  filters, for publishers and subscribers.
- **Two drafts, one interface.** Applications see the same types for both.
- **Repeatable.** Time is an argument. A test can let hours pass at once, and repeat exactly what has
  happened before.
- **Robust.** Nothing that a peer sends causes a panic, and every buffer has a limit.

## Which crate do I need?

| Crate | For |
| --- | --- |
| [`moqt`](https://crates.io/crates/moqt) | applications: an async API over QUIC and WebTransport |
| [`moqr`](https://crates.io/crates/moqr) | relays, and publishers that serve many subscribers themselves: routing, forwarder and cache, as a Sans-IO library |
| `moqp` | whoever builds such a layer: another runtime, another transport, a simulation, a test |

`moqt` has this crate as `moqt::proto`, so an application need not depend on it.

## Installation

```toml
[dependencies]
moqp = "0.2"
sansio = "2"
```

[`sansio`](https://crates.io/crates/sansio) has the trait `Protocol`, whose methods a session is driven with.

## A session

`MoQSession` is one session with one peer. It has one pair of methods for each neighbor:

| | In | Out |
| --- | --- | --- |
| The transport | `handle_read`: streams, bytes, datagrams, credit | `poll_write`: open, write, reset, close |
| The application, objects | `handle_write` | `poll_read` |
| The application, requests and answers | `handle_event` | `poll_event` |
| The time | `handle_timeout` | `poll_timeout` |

A program calls them in a loop. This is one turn of it:

```rust
use std::iter::from_fn;
use std::time::Instant;

use moqp::message::Setup;
use moqp::settings::MoQSettings;
use moqp::transport::{TransportAction, TransportInput, TransportType};
use moqp::{Error, Event, MoQSession, Role, Timed, Version};
use sansio::Protocol;

/// One turn of the loop around a session.
fn turn(
    session: &mut MoQSession,
    now: Instant,
    inputs: Vec<TransportInput>,
) -> Result<(Vec<TransportAction>, Vec<Event>), Error> {
    for input in inputs {
        session.handle_read(Timed::new(now, input))?;
    }
    if session.poll_timeout().is_some_and(|at| at <= now) {
        session.handle_timeout(now)?;
    }
    let events = from_fn(|| session.poll_event()).map(|event| event.message).collect();
    let actions = from_fn(|| session.poll_write()).map(|action| action.message).collect();
    Ok((actions, events))
}

fn main() -> Result<(), Error> {
    let now = Instant::now();
    let (setup, settings) = (Setup::default(), MoQSettings::default());
    let transport = TransportType::WebTransport;
    let mut session =
        MoQSession::new(now, Version::Draft22, Role::Client, transport, setup, settings)?;
    // As soon as there may be a stream, the session opens its control stream and sends SETUP.
    let credit = TransportInput::UniStreamCredit { additional: 3 };
    let (actions, _) = turn(&mut session, now, vec![credit])?;
    assert!(matches!(
        actions[..],
        [
            TransportAction::CreateUniStream { .. },
            TransportAction::WriteStreamData { fin: false, .. },
            ..
        ]
    ));
    Ok(())
}
```

The [documentation](https://docs.rs/moqp) has an example with two sessions in memory, from the SUBSCRIBE
to the object. With the traits `Publisher` and `Subscriber`, an application gets a method for each request
instead of messages.

## Range filters

At draft 22, a subscriber can say which objects it wants: by Subgroup ID, Object ID, priority, or a
property. Filters with the same set ID must all pass, and it is enough if one set does. For
SUBSCRIBE_TRACKS, there are also filters on the properties of a track.

The session applies the filters of its requests on both sides: a publisher writes all objects, and only
those that pass go out. The filters also work on their own:

```rust
use std::iter::once;

use moqp::Error;
use moqp::filter::{RangeFilter, RangeFilters};
use moqp::object::ObjectHeader;

fn main() -> Result<(), Error> {
    let mut filters = RangeFilters::default();
    filters.update(&[
        // The first object of each group,
        RangeFilter::object_id(0, once(0..=0))?,
        // or, up to object 9, what is important.
        RangeFilter::object_id(1, once(1..=9))?,
        RangeFilter::priority(1, once(0..=100))?,
    ])?;

    let mut header = ObjectHeader::new(7, 0).with_priority(200);
    assert!(filters.passes_object(&header, None));
    header.id = 5;
    assert!(!filters.passes_object(&header, None));
    header.priority = Some(50);
    assert!(filters.passes_object(&header, None));
    Ok(())
}
```

A peer says in its SETUP how many ranges it takes. If it takes none, a request with filters fails with
`Error::NotSupported`, and nothing goes out.

## What to rely on

- **Whatever the peer sends, there is no panic.** It is no `Err` for the caller either: the session
  answers with an error, or closes with the code that the draft names.
- **Every buffer has a limit,** in `MoQSettings`, whose documentation says how much memory a session can
  need. When one is full, the peer has to wait, or the request ends.
- **What comes out has its own memory.** To keep one small object does not keep a large buffer of the
  transport.
- **Each request can have an owner.** `poll_ready` says which request has something, and
  `poll_request_event`, `poll_request_update` and `poll_request_data` give it. So no queues are needed
  behind the session. `poll_event` and `poll_read` give the same in its order.
- **One slow subscription does not hold up the others.** The peer may only open so many streams. When
  too many of them wait for a subscription that nobody reads, the oldest ones are given up.
- **Equal requests get equal shares,** by the number of bytes, whether they have one long stream or many
  short ones.
- **Each request and each stream ends exactly once,** also if the session closes.

The [conformance table][conformance] lists the rules of both drafts, and for each one the test that shows
it. Authorization tokens arrive as they are, because the token cache is not there yet.

## Documentation

- [API documentation](https://docs.rs/moqp), with a guide
- [Draft 18](https://www.ietf.org/archive/id/draft-ietf-moq-transport-18.txt) and
  [draft 22][draft] of the protocol
- [The repository](https://github.com/moq-rs/moq)

## Minimum supported Rust version

Rust 1.89.

## License

Licensed under either of [Apache License, Version 2.0](https://github.com/moq-rs/moq/blob/master/LICENSE-APACHE)
or [MIT license](https://github.com/moq-rs/moq/blob/master/LICENSE-MIT) at your option.

[draft]: https://www.ietf.org/archive/id/draft-ietf-moq-transport-22.txt
[conformance]: https://github.com/moq-rs/moq/blob/master/docs/conformance.md
