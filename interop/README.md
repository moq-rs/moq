# Interop tests

`moqt` against other implementations of MoQ Transport, at drafts 18 and 22, over plain QUIC and over
WebTransport.

| Peer | Test | What runs |
| --- | --- | --- |
| [google/quiche](google/quiche) | `quiche` | its `MoqtSession`, in a small program of ours, and over WebTransport its relay and its chat |
| [facebookexperimental/moxygen](facebookexperimental/moxygen) | `moxygen` | its relay, text client, date server, chat client, its test server, client and publisher, and its own interop tests |

Our side is a session of `moqt` in the test itself. The peer is a program that the test starts on
a free port of 127.0.0.1. So a test sees each object, and compares it with what was sent.

A plain `cargo test` leaves these tests out, because the programs must be built first:

    interop/google/quiche/build.sh
    cargo test -p interop --features transport-quinn --test quiche -- --ignored

    interop/facebookexperimental/moxygen/build.sh
    cargo test -p interop --features transport-quinn --test moxygen -- --ignored

A feature of this crate chooses the transport:

| Feature | Between the peers | Our side is on |
| --- | --- | --- |
| `transport-quinn` (default) | QUIC | `quinn` |
| `transport-quiche` | QUIC | Cloudflare's `quiche` |
| `web-transport-quinn` | WebTransport | `quinn` |
| `web-transport-quiche` | WebTransport | Cloudflare's `quiche` |

The tests also run the parts of our examples that need no transport of their own: the chat, the
forwarder that gives one track to many subscribers, and the relay. The tests of the relay begin with
`our_relay`: there it is between the peer's own programs, which may be at different drafts, and
sometimes a session of ours is with them.

Every test runs on all four of them, with both peers. A server of ours for WebTransport also takes
clients with plain QUIC on the same port, which has its own tests.

The builds go to `target/interop`. To test programs from elsewhere, name their folder in
`QUICHE_BIN` or `MOXYGEN_BIN`. If a test fails, it shows the log of the peer. `RUST_LOG=debug` adds
ours.

CI does the same for every pull request (`.github/workflows/interop.yml`). Each peer has a file
`REVISION` with the commit that we test. A change there makes CI build it again, else the programs
come from the cache.

Not covered: SUBSCRIBE_TRACKS with QUICHE, which does not have it yet.
