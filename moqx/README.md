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
 <a href="https://crates.io/crates/moqx">
  <img src="https://img.shields.io/crates/v/moqx.svg" alt="crates.io">
 </a>
 <a href="https://docs.rs/moqx">
  <img src="https://docs.rs/moqx/badge.svg" alt="Documentation">
 </a>
 <a href="https://doc.rust-lang.org/1.6.0/complement-project-faq.html#why-dual-mitasl2-license">
  <img src="https://img.shields.io/badge/license-MIT%2FApache--2.0-blue" alt="License: MIT/Apache 2.0">
 </a>
</p>
<p align="center">
 Media over QUIC - X Apps
</p>

`moqx` provides five command-line applications for Media over QUIC. The programs
in [`bin/`](bin) use the components in [`src/`](src) to connect peers, forward
tracks and run a relay. They use [`moqt`](https://docs.rs/moqt) for async
sessions, its `moqt::proto` re-export for protocol types and
[`moqr`](https://docs.rs/moqr) for routing and caching.

From the workspace root, run `cargo install --path moqx` to install all five
programs. To install a published release from crates.io, use
`cargo install moqx --locked`. Add `--bin moq_relay_server` to install only the
relay. Run any installed program with `--help` to see its options.

The examples below use `cargo run` from the workspace root and work without
installation. The applications use Tokio and Quinn by default.

| Program | What it does |
| --- | --- |
| [`moq_date_server`](bin/date/moq_date_server.rs) | publishes the time. Every minute is a group, with an object for the date and one for each second |
| [`moq_text_client`](bin/text/moq_text_client.rs) | subscribes to a track and prints its objects |
| [`chat_client`](bin/chat/client.rs) | a chat. Everybody publishes a track, and subscribes to those of the others |
| [`moq_relay_server`](bin/relay/moq_relay_server.rs) | a relay with a cache, for QUIC and WebTransport on one port |
| [`moq_interop_client`](bin/interop/moq_interop_client.rs) | tests a relay and reports the results in TAP 14 |

Contents: [a certificate](#a-certificate), [the time](#the-time), [with a relay](#with-a-relay),
[the chat](#the-chat), [interop client](#interop-client), [common options](#common-options), [what to take from here](#what-to-take-from-here).

## A certificate

Servers need one, and clients have to know it. This makes one for the own machine, as `cert.pem` and `key.pem` in
the current folder:

```bash
openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 -nodes -days 14 \
  -keyout key.pem -out cert.pem -subj "/CN=localhost" \
  -addext "subjectAltName=DNS:localhost,IP:127.0.0.1" \
  -addext "basicConstraints=critical,CA:FALSE"
```

Without the last line, it would be the certificate of an authority, and clients refuse that for a server.

## The time

Without a relay, the date server waits for subscribers itself. Run each program in a terminal of its own:

```bash
cargo run -p moqx --bin moq_date_server -- --cert cert.pem --key key.pem
```

```bash
cargo run -p moqx --bin moq_text_client -- --connect-url moqt://localhost:9667 --ca cert.pem
```

The client prints one number each second, and the date when a minute begins. More options:

| Program | Option | |
| --- | --- | --- |
| `moq_date_server` | `--mode spg` | a stream for each group. This is the default |
| | `--mode spo` | a stream for each object |
| | `--mode datagram` | no streams |
| `moq_text_client` | `--sg`, `--so` | the group and the object to begin with, if they are still to come |
| | `--objects 3` | ends after three objects |

## With a relay

```bash
cargo run -p moqx --bin moq_relay_server -- --cert cert.pem --key key.pem
```

It listens on port 9668, and its path is `/moq-relay`. The date server publishes there, and any number of
clients read:

```bash
cargo run -p moqx --bin moq_date_server -- --relay-url moqt://localhost:9668/moq-relay --ca cert.pem
```

```bash
cargo run -p moqx --bin moq_text_client -- --connect-url moqt://localhost:9668/moq-relay --ca cert.pem
```

| Option of the relay | Default | |
| --- | --- | --- |
| `--listen` | `[::]:9668` | |
| `--endpoint` | `/moq-relay` | the path that clients have to ask for. With `/`, a URI needs no path |
| `--max-connections` | 1024 | how many clients may be connected at the same time |
| `--allowed-ns` | everything | only namespaces that begin with these fields: `a/b/c` |
| `--publisher-policy` | `last-wins` | who has a track that two clients publish with PUBLISH. With `first-wins`, nobody can take it away, but a client that has lost its connection may have to wait 30 seconds before it can publish the track again |
| `--enable-cache` | `true` | |
| `--max-cached-tracks` | 100 | 0: no cache |
| `--max-cached-groups-per-track` | 3 | 0: no cache |

On Unix, the signal `SIGUSR1` makes it tell all clients to leave. `SIGINT` (Ctrl-C) and `SIGTERM` close all sessions
and end it. [This guide](../docs/deployment/README-relay.moq.rs.md) shows how to run it on a public host.

## The chat

Everybody needs another name. Each line goes to all others in the same chat, and `/leave` ends it:

```bash
cargo run -p moqx --bin chat_client -- --connect-url moqt://localhost:9668/moq-relay --ca cert.pem --chat-id room --username bob
```

It also works without a relay. One of them listens, and the others connect to it:

```bash
cargo run -p moqx --bin chat_client -- --listen '[::]:9777' --cert cert.pem --key key.pem --chat-id room --username bob
```

```bash
cargo run -p moqx --bin chat_client -- --connect-url moqt://localhost:9777 --ca cert.pem --chat-id room --username alice
```

## Interop client

The default profile runs ten [moq-interop-runner](https://github.com/englishm/moq-interop-runner) scenarios
against a relay. Select one with `--test`. The client acts as both publisher and subscriber.
It writes TAP 14 to stdout and logs to stderr. Use `--list` to see the test names.

```bash
cargo run -p moqx --bin moq_interop_client -- --relay moqt://relay.moq.rs:443
cargo run -p moqx --bin moq_interop_client -- --relay https://relay.moq.rs:443 --draft 18 --test data-subgroup-basic
```

For the local relay above use `--relay moqt://127.0.0.1:9668/moq-relay --ca cert.pem`.
The client verifies certificates by default. Only use `--tls-disable-verify` with a test relay.

Build the client image from the repository root. The public relay runs separately.

```bash
docker build -f docker/Dockerfile.interop -t moq-interop-client .
docker run --rm -e RELAY_URL=https://relay.moq.rs:443 -e MOQ_CLIENT_VERSION=moq-transport-22 moq-interop-client
```

| Environment | Option | Default |
| --- | --- | --- |
| `RELAY_URL` | `-r`, `--relay` | `https://localhost:4443` |
| `TESTCASE` | `-t`, `--test` | all tests in the selected profile |
| `MEDIA_PROFILE` | `--profile` | `control` in the standard image |
| `MOQ_CLIENT_VERSION` | `--draft` | negotiate, or pin `moq-transport-18` or `moq-transport-22` |
| `TLS_DISABLE_VERIFY` | `--tls-disable-verify` | off |
| `SSL_CERT_FILE` | `--ca` | system PEM bundle on Debian and macOS |
| `VERBOSE` | `-v`, `--verbose` | off |

The client follows the runner’s [test client interface](https://github.com/englishm/moq-interop-runner/blob/main/docs/TEST-CLIENT-INTERFACE.md).
Explicit options override environment variables. The TAP header identifies the client version,
relay authority and draft selection. Each session reports the negotiated draft when available.

- A successful run exits with 0. A failed test reports `not ok` and the run exits with 1.
- A fatal configuration error emits `Bail out!` and exits with 1.
- An unsupported test requested by name emits one `# SKIP` point and exits with 127.
  The default suite and `--list` include only implemented scenarios.

The original announcement scenarios share the runner’s `moq-test/interop` namespace.
Avoid running them concurrently against the same relay. The namespace discovery and
data delivery scenarios use a random prefix for each run.

The [image workflow](../.github/workflows/interop-client.yml) runs the runner's `make test-external`
against both public endpoints at both drafts. Successful builds on `master` publish
`ghcr.io/moq-rs/moq-interop-client` with the commit SHA and `latest` tags.

### Media scenarios

Each media image advertises its own cases through `--list` so the runner can give
each profile a separate 120-second budget. Use a Linux amd64 build for the pinned
TSDuck and player packages. From the repository root, for example,

```bash
docker build --platform linux/amd64 -f docker/Dockerfile.interop-media --target cmsf -t moq-media:cmsf .
docker run --rm moq-media:cmsf --list
docker run --rm -e RELAY_URL=moqt://relay.moq.rs:443 moq-media:cmsf --test cmsf-live-join
```

| Docker target and profile | Scenarios | Verification |
| --- | --- | --- |
| `cmsf` | `cmsf-live-join`, `cmsf-late-join-idle-catalog` | Catalog, manifest hashes, ordering, FFprobe frame counts and live delivery |
| `ts` | `ts-carriage-integrity`, `ts-late-subscriber` | Raw TS on track `ts`, checked against the fixture and arrival log |
| `player` | `publish-subscribe-media` | Draft 22 only. The runner’s moqxr/moqy adapter requires two decoded frames and a clean player exit |

For native runs, pass `--profile` and set `MEDIA_FIXTURE_DIR` to the generated
fixture directory. Each run picks a fresh 128-bit ID. For debugging, set
`MEDIA_RUN_ID` to 32 lowercase hexadecimal digits. CMSF requires FFprobe. The catalog stays idle for 70 seconds
by default. Set `MEDIA_IDLE_SECS` for development runs. TS also requires Python,
TSDuck, and `MEDIA_TS_CHECKER` pointing to the matching `check-ts.py`. The
[media Dockerfile](../docker/Dockerfile.interop-media) pins the fixture generator and checker
to the same runner revision as the TAP parser.
The player image supplies the reference adapter (`MOQXR_ADAPTER`), publisher
(`MOQXR_BIN`), subscriber (`MOQY_BIN`) and video (`MOQXR_FIXTURE`). FFmpeg loops the bundled H.264 fixture at its native rate and passes fragmented
MP4 to moqxr over stdin without transcoding. Live input lets moqxr republish
the catalog once a second. The adapter handles TLS verification and does not expose the native session metadata.

The [media workflow](../.github/workflows/interop-media.yml) tests the three
images against a loopback relay. They are built separately from the published
control client.

## Common options

| | |
| --- | --- |
| `--help` | shows all options of a program |
| `--versions 18`, `--versions 22` | chooses a draft (`--draft` for the interop client). Without it, both sides use 22 if they can |
| `RUST_LOG=info` | an environment variable: shows what happens. `RUST_LOG=debug` shows more |

A URL with `moqt://` stands for QUIC, and one with `https://` for WebTransport. The relay takes both on the same port.
Without a relay, the date server and the chat have only QUIC.

If a client says that it does not trust the certificate, `--ca` is not the file that the server has, or the name in
the URL is not in the certificate.

## What to take from here

| File | What is in it |
| --- | --- |
| [`src/chat.rs`](src/chat.rs) | publish a chat track, discover peers and subscribe to their messages |
| [`src/util.rs`](src/util.rs) | certificates, and a connection to a host with several addresses |
| [`src/forwarder.rs`](src/forwarder.rs) | one track for many subscribers, with `MoQSubscriptionForwarder` and a task for each of them |
| [`src/relay.rs`](src/relay.rs) | the loop around `MoQRelay`, with a task for each session |

## Tests

The tests in [`tests`](tests) start these programs and look at what they print:

```bash
cargo test -p moqx
```
