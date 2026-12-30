# MoQ relay deployment - relay.moq.rs

This guide deploys [`moq_relay_server`](../../examples/examples/relay/moq_relay_server.rs) on a public host, so that
other implementations of MoQT can test against it. The host is the one of `appr.tc`, and the relay runs next to
AppRTC. If AppRTC leaves the host, nothing in this guide changes.

```text
moq.rs, www.moq.rs ──> GitHub Pages: the website, not touched here

relay.moq.rs ──> 173.249.199.192
  UDP 443        moq-relay       drafts 22 and 18, over QUIC and WebTransport
  UDP 4418       moq-relay-18    draft 18 only, over QUIC and WebTransport
                 moq-date@443    publishes the time to the first relay
                 moq-date@4418   publishes the time to the second relay
  TCP 443, 8443, 50051           AppRTC: web server and signaling, as before
  UDP 3478-3497                  AppRTC: SFU media, as before
```

QUIC runs on UDP, and AppRTC has only TCP on port 443, so both can use this number.

The second relay is there because a client with both drafts always gets draft 22. Against the first relay alone, hardly
anybody would test draft 18. The time is a track that is always there, for those who have only a subscriber.

## DNS and firewall

* **A Record** pointing `relay` to the server IP (e.g., `173.249.199.192`)
* **No AAAA Record**: the services below listen on IPv4 only.
* **Note**: Leave the records of `@` and `www` as they are. They belong to the website.

Check it before asking for a certificate:

```bash
dig +short relay.moq.rs
```

Allow UDP `443` and UDP `4418`, at the provider and on the host. TCP `80` is only needed for Certbot standalone
validation. On Fedora:

```bash
sudo firewall-cmd --permanent --add-port=443/udp --add-port=4418/udp
sudo firewall-cmd --reload
```

Nobody else may have the two ports. This should list nothing:

```bash
sudo ss -ulnp '( sport = :443 or sport = :4418 )'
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
cargo build --release -p examples --example moq_relay_server --example moq_date_server --example moq_text_client
cd target/release/examples
sudo install -m 755 moq_relay_server moq_date_server moq_text_client /usr/local/bin/
```

For an upgrade after the systemd units below have already been installed, do the same, and restart the relays. The
publishers of the time come back by themselves:

```bash
sudo systemctl restart moq-relay moq-relay-18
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
ExecStart=/usr/local/bin/moq_relay_server --cert %d/cert.pem --key %d/key.pem --listen 0.0.0.0:443 --endpoint / --max-connections 256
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

### The relay for draft 18

It is the same with another port and `--versions 18`:

```bash
sed -e 's/drafts 22 and 18/draft 18 only/' -e 's/0\.0\.0\.0:443/0.0.0.0:4418/' -e 's/--endpoint \//& --versions 18/' -e 's/^MemoryMax=.*/MemoryMax=512M/' /etc/systemd/system/moq-relay.service | sudo tee /etc/systemd/system/moq-relay-18.service
```

### The time

```bash
nano /etc/systemd/system/moq-date@.service
```

`%i` is what follows the `@`, here the port of a relay:

```ini
[Unit]
Description=Publishes the time to the MoQ relay on port %i
After=network-online.target moq-relay.service moq-relay-18.service
Wants=network-online.target

[Service]
Type=simple
Environment=RUST_LOG=info
ExecStart=/usr/local/bin/moq_date_server --relay-url moqt://relay.moq.rs:%i/ --ca /etc/pki/ca-trust/extracted/pem/tls-ca-bundle.pem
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

The program ends when its session does. So whenever a relay restarts, systemd starts the publisher again, too.

### Start them

```bash
sudo systemctl daemon-reload
sudo systemctl enable --now moq-relay moq-relay-18 moq-date@443 moq-date@4418
sudo systemctl status moq-relay moq-relay-18 moq-date@443 moq-date@4418
```

On SIGTERM, which `systemctl stop` sends, a relay closes all sessions and ends. To ask the clients to leave first:

```bash
sudo systemctl kill --signal=SIGUSR1 moq-relay
```

## Verify production

From **another** machine, with a checkout. Each prints three numbers and ends:

```bash
cargo run -p examples --example moq_text_client -- --connect-url moqt://relay.moq.rs --ca /etc/ssl/cert.pem --objects 3
```

```bash
cargo run -p examples --example moq_text_client -- --connect-url moqt://relay.moq.rs:4418 --ca /etc/ssl/cert.pem --objects 3
```

`/etc/ssl/cert.pem` is the file of macOS. If it works on the host but not from outside, a firewall drops UDP. If the
publishers on the host cannot reach the public address, give them the local one with a line in `/etc/hosts`:
`127.0.0.1 relay.moq.rs`.

The log has the address of each client, its version, what its SETUP says, and how the session has ended:

```bash
sudo journalctl -u moq-relay -f
```

## Certificate renewal

Certbot runs every script in this folder for **every** certificate of the host. `RENEWED_DOMAINS` says which one it was:

```bash
sudo mkdir -p /etc/letsencrypt/renewal-hooks/deploy
sudo tee /etc/letsencrypt/renewal-hooks/deploy/restart-moq-relay.sh >/dev/null <<'EOF'
#!/bin/sh
case " $RENEWED_DOMAINS " in
    *" relay.moq.rs "*) systemctl restart moq-relay moq-relay-18 ;;
esac
EOF
sudo chmod +x /etc/letsencrypt/renewal-hooks/deploy/restart-moq-relay.sh
sudo systemctl enable --now certbot-renew.timer
sudo certbot renew --dry-run
```

**Note**: `restart-apprtc.sh` of AppRTC has no such condition. It would also restart signaling, the web server and the
SFU, and end all calls, when the certificate of the relay is renewed. Give it the same `case`, with `appr.tc`.

## How others test against it

| | QUIC | WebTransport |
| --- | --- | --- |
| Draft 22, or else 18 | `moqt://relay.moq.rs` | `https://relay.moq.rs` |
| Draft 18 only | `moqt://relay.moq.rs:4418` | `https://relay.moq.rs:4418` |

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
* It may restart at any time.
* The log keeps the addresses of the clients.

If somebody misuses it, `--allowed-ns <namespace>` admits only one namespace. Some tests of the runner fail then,
because they use others, and so does the time, unless it is `moq-date`.

## CLI reference

Run `moq_relay_server --help` for the authoritative options. The [README of the examples](../../examples#with-a-relay) has a
table of them.
