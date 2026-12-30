# Examples

Four complete programs on [`moqt`](../moqt), to run, to read and to copy from. They do the same as `moqdateserver`,
`moqtextclient`, `moqchatclient` and `moqrelayserver` of moxygen, and work together with those.

| Program | What it does |
| --- | --- |
| [`moq_date_server`](examples/date/moq_date_server.rs) | publishes the time. Every minute is a group, with an object for the date and one for each second |
| [`moq_text_client`](examples/text/moq_text_client.rs) | subscribes to a track and prints its objects |
| [`chat_client`](examples/chat/client.rs) | a chat. Everybody publishes a track, and subscribes to those of the others |
| [`moq_relay_server`](examples/relay/moq_relay_server.rs) | a relay with a cache, for QUIC and WebTransport on one port |

Contents: [a certificate](#a-certificate), [the time](#the-time), [with a relay](#with-a-relay),
[the chat](#the-chat), [common options](#common-options), [what to take from here](#what-to-take-from-here).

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
cargo run -p examples --example moq_date_server -- --cert cert.pem --key key.pem
```

```bash
cargo run -p examples --example moq_text_client -- --connect-url moqt://localhost:9667 --ca cert.pem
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
cargo run -p examples --example moq_relay_server -- --cert cert.pem --key key.pem
```

It listens on port 9668, and its path is `/moq-relay`. The date server publishes there, and any number of
clients read:

```bash
cargo run -p examples --example moq_date_server -- --relay-url moqt://localhost:9668/moq-relay --ca cert.pem
```

```bash
cargo run -p examples --example moq_text_client -- --connect-url moqt://localhost:9668/moq-relay --ca cert.pem
```

| Option of the relay | Default | |
| --- | --- | --- |
| `--listen` | `[::]:9668` | |
| `--endpoint` | `/moq-relay` | the path that clients have to ask for. With `/`, a URI needs no path |
| `--max-connections` | 1024 | how many clients may be connected at the same time |
| `--allowed-ns` | everything | only namespaces that begin with these fields: `a/b/c` |
| `--enable-cache` | `true` | |
| `--max-cached-tracks` | 100 | |
| `--max-cached-groups-per-track` | 3 | |

On Unix, the signal `SIGUSR1` makes it tell all clients to leave. `SIGINT` (Ctrl-C) and `SIGTERM` close all sessions
and end it. [This guide](../docs/deployment/README-relay.moq.rs.md) shows how to run it on a public host.

## The chat

Everybody needs another name. Each line goes to all others in the same chat, and `/leave` ends it:

```bash
cargo run -p examples --example chat_client -- --connect-url moqt://localhost:9668/moq-relay --ca cert.pem --chat-id room --username bob
```

It also works without a relay. One of them listens, and the others connect to it:

```bash
cargo run -p examples --example chat_client -- --listen '[::]:9777' --cert cert.pem --key key.pem --chat-id room --username bob
```

```bash
cargo run -p examples --example chat_client -- --connect-url moqt://localhost:9777 --ca cert.pem --chat-id room --username alice
```

## Common options

| | |
| --- | --- |
| `--help` | shows all options of a program |
| `--versions 18`, `--versions 22` | chooses a draft. Without it, both sides use 22 if they can |
| `RUST_LOG=info` | an environment variable: shows what happens. `RUST_LOG=debug` shows more |

A URL with `moqt://` stands for QUIC, and one with `https://` for WebTransport. The relay takes both on the same port.
Without a relay, the date server and the chat have only QUIC.

If a client says that it does not trust the certificate, `--ca` is not the file that the server has, or the name in
the URL is not in the certificate.

## What to take from here

| File | What is in it |
| --- | --- |
| [`util/mod.rs`](examples/util/mod.rs) | certificates, and a connection to a host with several addresses |
| [`util/forwarder.rs`](examples/util/forwarder.rs) | one track for many subscribers, with `MoQSubscriptionForwarder` and a task for each of them |
| [`util/relay.rs`](examples/util/relay.rs) | the loop around `MoQRelay`, with a task for each session |

## Tests

The tests in [`tests`](tests) start these programs and look at what they print:

```bash
cargo test -p examples
```
