# MoQ relay deployment - relay.moq.rs

This guide deploys [`moq_relay_server`](../../moqx/bin/relay/moq_relay_server.rs) on a public host, so that
other implementations of MoQT can test against it. The host is the one of `appr.tc`, and the relay runs next to
AppRTC. If AppRTC leaves the host, nothing in this guide changes.

```text
moq.rs, www.moq.rs ──> GitHub Pages: the website, not touched here

relay.moq.rs ──> 173.249.199.192
  UDP 443        moq-relay       drafts 22 and 18, over QUIC and WebTransport
                 moq-date        publishes the time to the relay
  TCP 443, 8443, 50051           AppRTC: web server and signaling, as before
  UDP 3478-3497                  AppRTC: SFU media, as before
```

QUIC runs on UDP, and AppRTC has only TCP on port 443, so both can use this number.

## Architecture

Two services work together. Clients connect only to `moq-relay`:

```text
     anywhere                                    the host relay.moq.rs
                                              +--------------------------------------+
                                              |  moq-date.service                    |
                                              |  publishes the track moq-date / date |
                                              |          |                           |
                                              |          |  QUIC, on the same host   |
                                              |          v                           |
  your publisher  -- QUIC or WebTransport --> |  moq-relay.service, UDP 443          |
  your subscriber <-- QUIC or WebTransport -- |  forwards tracks to subscribers      |
                                              +--------------------------------------+
```

The arrows show the way of the objects. `moq_text_client` is such a subscriber.

| | `moq-relay.service` | `moq-date.service` |
| --- | --- | --- |
| Program | `moq_relay_server` | `moq_date_server --relay-url moqt://relay.moq.rs` |
| Its part in MOQT | the relay: a server for publishers and subscribers | a publisher, and a client of the relay |
| Port | listens on UDP 443 | none |
| Certificate | has the one of `relay.moq.rs`, with its key | none. It checks the one of the relay, as every client does |
| Without it | nobody can connect | the relay works, but the track `date` is missing |

### What the relay does

It has no content of its own. It takes the tracks of publishers, and forwards their objects to everybody who has
subscribed to them.

* **One port for both transports.** The client says in its TLS handshake what it speaks (ALPN): `moqt-22` or `moqt-18` is
  QUIC, and `h3` is WebTransport. So `moqt://relay.moq.rs` and `https://relay.moq.rs` reach the same relay and the same
  tracks.
* **Each session has its own transport and draft.** A subscriber over WebTransport at draft 18 can read what a publisher
  sends over QUIC at draft 22.
* **Everything is in memory.** For each track it keeps the last groups, for clients that ask for the past. A restart
  forgets all of it, and ends all sessions.

### What moq-date does

An interop test needs somebody at the other end. `moq-date` is that for everybody who has only a subscriber: a publisher
that is always there. It knows nothing about the clients. To the relay, it is a publisher like any other, and could run on
any other computer.

### The format of the track

`moq-date` publishes the track `date` in the namespace `moq-date`. Its format is the one of moxygen's date
server. Each minute is a group, and its number is the number of minutes since 1970 (UTC). By default, a group has one
subgroup, so it is one QUIC stream. The objects are text in UTF-8:

| Object | Payload | Example |
| --- | --- | --- |
| 0 | the date, the hour and the minute, in the time zone of the server | `2026-12-30 16:25:` |
| 1 to 60 | the second, from 0 to 59: the number of the object minus 1 | `10` in object 11 |
| 61 | none, but the status "end of group" | |

A subscriber who asks for nothing else begins with the next object, in the middle of a minute. So `moq_text_client`
prints only seconds at first, and the date when the next minute begins:

```text
58
59
ObjectStatus=EndOfGroup
2026-12-30 16:25:
0
1
```

As with video, a group is a place to join, and object 0 is like its keyframe: the others mean something only together
with it.

### What happens in a test

This is what the check in [Verify production](#verify-production) does:

1. When the services start, `moq-date` connects to the relay and offers its track (PUBLISH). The relay accepts it, but
   asks for no objects yet, because nobody wants them.
2. `moq_text_client` connects to the relay, and subscribes to `moq-date` / `date` (SUBSCRIBE).
3. The relay knows the track. It tells `moq-date` to send (REQUEST_UPDATE), and forwards each object to the client.
4. A second client gets the same objects. `moq-date` does not notice, and sends everything only once.
5. When the last client has left, the relay tells `moq-date` to pause.

So one command tests the publisher, the relay and the subscriber. The scheme of the URL changes only the way between the
client and the relay.

## DNS and firewall

* **A Record** pointing `relay` to the server IP (e.g., `173.249.199.192`)
* **No AAAA Record**: the services below listen on IPv4 only.
* **Note**: Leave the records of `@` and `www` as they are. They belong to the website.

Check it before asking for a certificate:

```bash
dig +short relay.moq.rs
```

Allow UDP `443` at the provider, if it has a firewall. TCP `80` is only needed for Certbot standalone validation.

The host may have a firewall of its own, or none. This shows its rules. Without any output, it blocks nothing, and there
is nothing to do:

```bash
sudo nft list ruleset
```

If `firewalld` is running there:

```bash
sudo firewall-cmd --permanent --add-port=443/udp
sudo firewall-cmd --reload
```

**Note**: `firewall-cmd: command not found` means that there is no `firewalld`. Do not install it only for this: once it
runs, it blocks the ports of AppRTC until they are allowed, too.

Nobody else may have this port. This should list nothing:

```bash
sudo ss -ulnp 'sport = :443'
```

## Install prerequisites

On Fedora:

```bash
sudo dnf install -y git rsync certbot gcc cmake rust cargo
```

The build needs Rust 1.89 or newer. If `rustc --version` says less, use:

```bash
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh
```

## TLS certificates

```bash
sudo certbot certonly --standalone -d relay.moq.rs --agree-tos
```

The result:

```text
/etc/letsencrypt/live/relay.moq.rs/fullchain.pem
/etc/letsencrypt/live/relay.moq.rs/privkey.pem
```

A certificate of a public authority matters here: the clients of others, and browsers, need no special option then.

## Install and build

From the checkout on your machine:

```bash
rsync -avz --exclude target --exclude .git --exclude .idea ./ root@173.249.199.192:/opt/moq/
```

This also copies your `Cargo.lock`, which is not in Git. The host then builds with the versions that you have tested.

On the host:

```bash
cd /opt/moq
cargo build --release -p moqx --bin moq_relay_server --bin moq_date_server --bin moq_text_client
cd target/release
sudo install -m 755 moq_relay_server moq_date_server moq_text_client /usr/local/bin/
```

For an upgrade after the systemd units below have already been installed, do the same, and restart the relay. The
publisher of the time comes back by itself:

```bash
sudo systemctl restart moq-relay
```

## Production services

### The relay

```bash
nano /etc/systemd/system/moq-relay.service
```

```ini
[Unit]
Description=MoQ relay, drafts 22 and 18
After=network-online.target
Wants=network-online.target

[Service]
Type=simple
Environment=RUST_LOG=info
LoadCredential=cert.pem:/etc/letsencrypt/live/relay.moq.rs/fullchain.pem
LoadCredential=key.pem:/etc/letsencrypt/live/relay.moq.rs/privkey.pem
ExecStart=/usr/local/bin/moq_relay_server --cert %d/cert.pem --key %d/key.pem --listen 0.0.0.0:443 --endpoint / --max-connections 256 --publisher-policy first-wins
Restart=always
RestartSec=5
TimeoutStopSec=30

# Strangers send packets to it, so it is not root.
DynamicUser=yes
AmbientCapabilities=CAP_NET_BIND_SERVICE
CapabilityBoundingSet=CAP_NET_BIND_SERVICE
NoNewPrivileges=yes
ProtectSystem=strict
ProtectHome=yes
PrivateTmp=yes

# AppRTC on the same host needs its share.
MemoryMax=1G
CPUQuota=100%

[Install]
WantedBy=multi-user.target
```

* `--endpoint /` lets clients leave out the path: `moqt://relay.moq.rs`. The default is `/moq-relay`.
* `LoadCredential` reads the certificate and the key as root, and hands them to the service at `%d`. `DynamicUser` could
  not read them itself.
* `MemoryMax` is the limit that counts: one connection may have up to 128 MiB on its way. Above the limit, the kernel ends
  the relay, and systemd starts it again. Choose the numbers for your host.

### The time

```bash
nano /etc/systemd/system/moq-date.service
```

```ini
[Unit]
Description=Publishes the time to the MoQ relay
After=network-online.target moq-relay.service
Wants=network-online.target

[Service]
Type=simple
Environment=RUST_LOG=info
ExecStart=/usr/local/bin/moq_date_server --relay-url moqt://relay.moq.rs --ca /etc/pki/ca-trust/extracted/pem/tls-ca-bundle.pem
Restart=always
RestartSec=5
DynamicUser=yes
NoNewPrivileges=yes
ProtectSystem=strict
ProtectHome=yes
PrivateTmp=yes

[Install]
WantedBy=multi-user.target
```

`--ca` has the authorities that it trusts. On Debian and Ubuntu, the file is `/etc/ssl/certs/ca-certificates.crt`.

The program ends when its session does. So whenever the relay restarts, systemd starts the publisher again, too.

### Start them

```bash
sudo systemctl daemon-reload
sudo systemctl enable --now moq-relay moq-date
sudo systemctl status moq-relay moq-date
```

On SIGTERM, which `systemctl stop` sends, the relay closes all sessions and ends. To ask the clients to leave first:

```bash
sudo systemctl kill --signal=SIGUSR1 moq-relay
```

## Verify production

From **another** machine, with a checkout, read the time with `moq_text_client`. The scheme of the URL chooses the
transport. Over QUIC:

```bash
RUST_LOG=info cargo run -p moqx --bin moq_text_client -- --connect-url moqt://relay.moq.rs --ca /etc/ssl/cert.pem --objects 3
```

Over WebTransport:

```bash
RUST_LOG=info cargo run -p moqx --bin moq_text_client -- --connect-url https://relay.moq.rs --ca /etc/ssl/cert.pem --objects 3
```

Each says `connected with Draft22 over QUIC` or `over WebTransport`, prints three objects, one each second, and ends. Most of
them are only [the number of the second](#the-format-of-the-track). Add `--versions 18` to test draft 18.

`/etc/ssl/cert.pem` is the file of macOS. If it works on the host but not from outside, a firewall drops UDP. If the
publisher on the host cannot reach the public address, give it the local one with a line in `/etc/hosts`:
`127.0.0.1 relay.moq.rs`.

If something is wrong, the client tells which service to look at:

| What the client says | Where to look |
| --- | --- |
| It cannot connect | `moq-relay` is not running, or something blocks UDP 443 |
| `nobody publishes this track` | `moq-date` is not running, or not connected to the relay. After a restart of the relay, it takes some seconds to come back |

The logs of both, while a client runs:

```bash
sudo journalctl -u moq-relay -u moq-date -f
```

`moq-relay` logs the address of each client, its version, what its SETUP says, and how the session has ended. `moq-date`
logs `forward: true` when the first client comes, and `forward: false` when the last one has left.

## Certificate renewal

Certbot runs every script in this folder for **every** certificate of the host. `RENEWED_DOMAINS` says which one it was:

```bash
sudo mkdir -p /etc/letsencrypt/renewal-hooks/deploy
sudo tee /etc/letsencrypt/renewal-hooks/deploy/restart-moq-relay.sh >/dev/null <<'EOF'
#!/bin/sh
case " $RENEWED_DOMAINS " in
    *" relay.moq.rs "*) systemctl restart moq-relay ;;
esac
EOF
sudo chmod +x /etc/letsencrypt/renewal-hooks/deploy/restart-moq-relay.sh
sudo systemctl enable --now certbot-renew.timer
sudo certbot renew --dry-run
```

**Note**: `restart-apprtc.sh` of AppRTC has no such condition. It would also restart signaling, the web server and the
SFU, and end all calls, when the certificate of the relay is renewed. Give it the same `case`, with `appr.tc`.

## How others test against it

| QUIC | WebTransport |
| --- | --- |
| `moqt://relay.moq.rs:443` | `https://relay.moq.rs:443` |

The port is the default one, but moxygen's client does not find the relay over QUIC without it.

A client with both drafts gets draft 22. To test draft 18, it has to offer only that one.

* **To subscribe**: the namespace `moq-date` with the track `date` has an object each second, and a new group each minute.
* **To publish**: any namespace. Put something random in it, so that two people do not disturb each other.
* **With [moq-interop-runner](https://github.com/englishm/moq-interop-runner)**, and the image of a client that follows
  its interface:

  ```bash
  make test-external RELAY_URL=https://relay.moq.rs CLIENT_IMAGE=<image>
  ```

  With these URLs as `remote` endpoints in its `implementations.json`, the runner also tests the relay every night.

Everybody should know the rules of such a relay:

* It is for tests only. There is no authorization: everybody can see all namespaces and subscribe to all tracks.
* Who publishes a track with PUBLISH keeps it. Another client that publishes the same track gets a REQUEST_ERROR with
  `UNINTERESTED`, until the first one has gone. If a publisher loses its connection without closing it, that takes up
  to 30 seconds, and only then can it publish the track again. This reserves no names: several clients may publish the
  same namespace, and the relay asks the last one.
* It may restart at any time.
* The log keeps the addresses of the clients.

If somebody misuses it, `--allowed-ns <namespace>` admits only one namespace. Some tests of the runner fail then,
because they use others, and so does the time, unless it is `moq-date`.

## CLI reference

Run `moq_relay_server --help` for the authoritative options. The [MoQ X Apps README](../../moqx#with-a-relay) has a
table of them.
