# Examples

Four programs on [`moqt`](../moqt), after those of moxygen: `moqdateserver`, `moqtextclient`, `moqchatclient` and
`moqrelayserver`.

| Program | What it does |
| --- | --- |
| [`moq_date_server`](examples/date/moq_date_server.rs) | publishes the time. Every minute is a group, with an object for the date and one for each second |
| [`moq_text_client`](examples/text/moq_text_client.rs) | subscribes to a track and prints its objects |
| [`chat_client`](examples/chat/client.rs) | a chat. Everybody publishes a track, and subscribes to those of the others |
| [`moq_relay_server`](examples/relay/moq_relay_server.rs) | a relay with a cache, for QUIC and WebTransport on one port |

`--help` shows all options. `RUST_LOG=info` shows what happens, and `RUST_LOG=debug` shows more. The clients use
QUIC. `--versions 18` or `--versions 22` chooses a draft, otherwise 22 is better.

## A certificate

Servers need one, and clients have to know it. For the own machine:

```bash
openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 -nodes -days 14 \
  -keyout key.pem -out cert.pem -subj "/CN=localhost" \
  -addext "subjectAltName=DNS:localhost,IP:127.0.0.1" \
  -addext "basicConstraints=critical,CA:FALSE"
```

Without the last line, it would be the certificate of an authority, and clients refuse that for a server.

## The time

Without a relay, the date server waits for subscribers itself:

```bash
cargo run -p examples --example moq_date_server -- --cert cert.pem --key key.pem
```

```bash
cargo run -p examples --example moq_text_client -- --connect-url moqt://localhost:9667 --ca cert.pem
```

`--mode` says how the objects travel: `spg` has a stream for each group, `spo` one for each object, and
`datagram` none. For the client, `--sg` and `--so` name the group and the object to begin with, if they are still
to come, and `--objects 3` ends after three objects.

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
| `--endpoint` | `/moq-relay` | the path that clients have to ask for |
| `--allowed-ns` | everything | only namespaces that begin with these fields: `a/b/c` |
| `--enable-cache` | `true` | |
| `--max-cached-tracks` | 100 | |
| `--max-cached-groups-per-track` | 3 | |

On Unix, the signal `SIGUSR1` makes it tell all clients to leave.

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

## What to take from here

- `util/mod.rs`: certificates, and a connection to a host with several addresses.
- `util/forwarder.rs`: gives one track to many subscribers, with `MoQSubscriptionForwarder` and a task for each
  of them.
- `util/relay.rs`: the loop around `MoQRelay`, with a task for each session.

The tests in [`tests`](tests) start these programs and look at what they print:

```bash
cargo test -p examples
```
