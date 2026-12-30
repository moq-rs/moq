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
 <a href="https://crates.io/crates/moqp">
  <img src="https://img.shields.io/crates/v/moqp.svg">
 </a>
 <a href="https://docs.rs/moqp">
  <img src="https://docs.rs/moqp/badge.svg">
 </a>
 <a href="https://doc.rust-lang.org/1.6.0/complement-project-faq.html#why-dual-mitasl2-license">
  <img src="https://img.shields.io/badge/license-MIT%2FApache--2.0-blue" alt="License: MIT/Apache 2.0">
 </a>
</p>
<p align="center">
 Media over QUIC - Protocol
</p>

`moqp` is the Sans-IO implementation of the MoQ Transport protocol, drafts 18 and 22:
types, codec and session. It opens no socket, reads no clock and needs no async runtime.

Applications that want a connection use [`moqt`](https://crates.io/crates/moqt), the async
layer on top of it. This crate is for those who write such a layer, a relay or a test.

## A session

`MoQSession` implements `Protocol` of the crate [`sansio`](https://crates.io/crates/sansio). Data and
control messages go separate ways, so that they can have separate limits:

| | In | Out |
| --- | --- | --- |
| The transport | `handle_read`: streams, bytes, datagrams, credit | `poll_write`: open, write, reset, close |
| The application, objects | `handle_write` | `poll_read` |
| The application, requests and answers | `handle_event` | `poll_event` |
| The time | `handle_timeout` | `poll_timeout` |

All that goes in says when it happened. So a test can let hours pass in no time, and what happened once
can be repeated exactly.

```rust
use std::iter::from_fn;
use std::time::Instant;

use moqp::{
    Error, Event, MoQSession, MoQSettings, Role, Setup, Timed, TransportAction, TransportInput,
    TransportType, Version,
};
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

Whoever does not want this loop with their own hands can take the `Publisher` and `Subscriber` traits
with `dispatch`, or `moqt`.

## Range filters

At draft 22, a subscriber can say which objects it wants: by Subgroup ID, Object ID, priority, or a
property. Filters with the same set ID must all pass, and it is enough if one set does. For
SUBSCRIBE_TRACKS, there are also filters on the properties of a track.

The session applies the filters of its requests, on the side of the publisher and on that of the
subscriber: an application writes all objects, and only those that pass go out. The filters also work
on their own:

```rust
use std::iter::once;

use moqp::{Error, ObjectHeader, RangeFilter, RangeFilters};

fn main() -> Result<(), Error> {
    let mut filters = RangeFilters::default();
    filters.update(&[
        // The first object of each group,
        RangeFilter::object_id(0, once(0..=0))?,
        // or, up to object 9, what is important.
        RangeFilter::object_id(1, once(1..=9))?,
        RangeFilter::priority(1, once(0..=100))?,
    ])?;

    let mut header = ObjectHeader::new(7, 0);
    header.priority = Some(200);
    assert!(filters.passes_object(&header, None));
    header.id = 5;
    assert!(!filters.passes_object(&header, None));
    header.priority = Some(50);
    assert!(filters.passes_object(&header, None));
    Ok(())
}
```

How many ranges the peer may use is up to `Setup::max_filter_ranges`. Without a value we allow 64 in one
request. If the peer has not said that it takes any, a request with filters is an
`Error::NotSupported`, and nothing goes out.

## What to rely on

- **Whatever the peer sends, there is no panic.** It is no `Err` for the caller either: the session
  answers with an error, or closes with the code that the draft names.
- **Every buffer has a limit,** in `MoQSettings`. When one is full, the peer has to wait, or the request
  ends.
- **One slow subscription does not hold up the others.** The peer may only open so many streams. When
  too many of them wait for a subscription that nobody reads, the oldest ones are given up.
- **Equal requests get equal shares,** by the number of bytes, whether they have one long stream or many
  short ones.
- **Each request and each stream ends exactly once,** also if the session closes.
- **The drafts differ only in the codec.** Applications see the same types for both.

[docs/conformance.md](https://github.com/moq-rs/moq/blob/master/docs/conformance.md) lists the rules of
both drafts with the tests that show them.
