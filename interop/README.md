# Interop tests

`moqt` against other implementations of MoQ Transport, at drafts 18 and 22, over plain QUIC and over
WebTransport.

| Peer | Test | What runs |
| --- | --- | --- |
| [google/quiche](google/quiche) | `quiche` | its `MoqtSession`, in a small program of ours, and over WebTransport its relay and its chat |
| [facebookexperimental/moxygen](facebookexperimental/moxygen) | `moxygen` | its relay, text client, date server, chat client, its test server, client and publisher, and its own interop tests |

Our side is a session of `moqt` in the test itself. The peer is a program that the test starts on
a free port of 127.0.0.1. So a test sees each object, and compares it with what was sent.

## How to run them

A plain `cargo test` leaves these tests out, because the programs of the peer must be built first. That takes a
while the first time. For QUICHE:

```bash
interop/google/quiche/build.sh
```

```bash
cargo test -p interop --features transport-quinn --test quiche -- --ignored
```

And for moxygen:

```bash
interop/facebookexperimental/moxygen/build.sh
```

```bash
cargo test -p interop --features transport-quinn --test moxygen -- --ignored
```

What the scripts need is in the README of each peer. The builds go to `target/interop`. To test programs from
elsewhere, name their folder in `QUICHE_BIN` or `MOXYGEN_BIN`. If a test fails, it shows the log of the peer.
`RUST_LOG=debug` adds ours.

## Transports

A feature of this crate chooses the transport:

| Feature | Between the peers | Our side is on |
| --- | --- | --- |
| `transport-quinn` (default) | QUIC | `quinn` |
| `transport-quiche` | QUIC | Cloudflare's `quiche` |
| `web-transport-quinn` | WebTransport | `quinn` |
| `web-transport-quiche` | WebTransport | Cloudflare's `quiche` |

Every test runs on all four of them, with both peers. A server of ours for WebTransport also takes
clients with plain QUIC on the same port, which has its own tests.

## What is tested

The tests also run the parts of our examples that need no transport of their own: the chat, the
forwarder that gives one track to many subscribers, and the relay. The tests of the relay begin with
`our_relay`: there it is between the peer's own programs, which may be at different drafts, and
sometimes a session of ours is with them.

| | moxygen | QUICHE |
| --- | --- | --- |
| Setup, and the choice of the draft | 18, 22 | 18, 22 |
| Subscriptions, either side as the publisher | streams per group and per object, two streams per group, datagrams | streams per group and per object, datagrams |
| A track of theirs with more than 1,000 streams that we do not read | their relay, next to a track that goes on | yes |
| FETCH | 18, 22 | 18 |
| Fills, joining FETCH | both | our live track beside a fill |
| TRACK_STATUS, namespaces, GOAWAY | yes | yes, GOAWAY only at 22 |
| SUBSCRIBE_TRACKS | yes | QUICHE does not have it yet |
| Range filters | behind our relay | behind our relay |
| Their relay with us, our relay with them | yes | yes, theirs over WebTransport |
| Chat | yes | over WebTransport |

### Range filters

Neither of the two has them so far. So the relay of ours stands in between: moxygen or
QUICHE publishes, at draft 18 or 22, and several subscribers of ours each want another part of the track, live
and from the cache. The publisher sees nothing of that. A subscriber of QUICHE beside them still gets
everything, and moxygen's client later finds nothing missing in the cache. And if we are connected with
one of them directly, a request with a filter fails on our side, and the session goes on.

### Programs of theirs and of ours

moxygen brings programs for nearly everything that we want to test, over QUIC and over WebTransport, so we
write none. The programs of QUICHE speak only WebTransport, and do little more than subscribe. So
[`raw_moqt_bin.cc`](google/quiche/raw_moqt_bin.cc) is a small one around QUICHE's session. The protocol in
it is all QUICHE's.

## In CI

CI runs all of this for every pull request, in [`interop.yml`](../.github/workflows/interop.yml). Each peer has a file
`REVISION` with the commit that we test. A change there makes CI build it again, else the programs come from the
cache.

## The files

| File | What it is |
| --- | --- |
| `*/*/*_test.rs` | the tests of one peer |
| `util/mod.rs` | what all tests share: ports, certificates, and our side of a session |
| `util/peer.rs` | starts a program, reads what it prints, and ends it |
| `util/track.rs` | the objects of a test track, how to publish them, and how to receive them |
| `util/filters.rs` | our subscribers with range filters |
| `util/relay_server.rs` | our relay, on a free port |
| `util/transport.rs` | the four transports |
