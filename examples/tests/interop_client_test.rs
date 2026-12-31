//! Exercise the same executable and environment as the runner, on loopback.
use std::io::{BufRead, BufReader};
use std::path::Path;
use std::process::{Command, Stdio};

fn example(name: &str) -> Command {
    let file = format!("examples/{name}{}", std::env::consts::EXE_SUFFIX);
    let exe = std::env::current_exe().unwrap();
    let program = exe
        .ancestors()
        .map(|dir| dir.join(&file))
        .find(|p| p.is_file())
        .unwrap();
    let mut cmd = Command::new(program);
    for key in [
        "RELAY_URL",
        "TESTCASE",
        "MEDIA_PROFILE",
        "MEDIA_RUN_ID",
        "VERBOSE",
        "RUST_LOG",
        "SSL_CERT_FILE",
        "TLS_DISABLE_VERIFY",
        "MOQ_CLIENT_VERSION",
    ] {
        cmd.env_remove(key);
    }
    cmd
}

fn client() -> Command {
    example("moq_interop_client")
}

#[test]
fn list_and_select() {
    let list = client().arg("--list").output().unwrap();
    assert!(list.status.success());
    let names = String::from_utf8(list.stdout).unwrap();
    assert_eq!(names.lines().count(), 10);
    assert!(names.lines().any(|n| n == "data-subgroup-basic"));
    let unknown = client().env("TESTCASE", "unknown").output().unwrap();
    assert_eq!(unknown.status.code(), Some(127));
    assert!(
        String::from_utf8(unknown.stdout)
            .unwrap()
            .ends_with("1..1\nok 1 - unknown # SKIP not implemented\n")
    );

    let injected = client()
        .args(["--test", "x # TODO\nnot ok 2"])
        .output()
        .unwrap();
    assert_eq!(injected.status.code(), Some(127));
    assert!(
        String::from_utf8(injected.stdout)
            .unwrap()
            .ends_with("1..1\nok 1 - unknown-test # SKIP not implemented\n")
    );
}

#[test]
fn media_discovery_is_scoped_to_the_image() {
    for (profile, expected) in [
        (
            "cmsf",
            &["cmsf-live-join", "cmsf-late-join-idle-catalog"][..],
        ),
        (
            "ts",
            &[
                "ts-carriage-integrity",
                "ts-late-subscriber",
                "ts-clock-step",
                "ts-multi-program",
            ],
        ),
        ("restart", &["ts-publisher-restart"]),
        ("player", &["publish-subscribe-media"]),
    ] {
        let output = client()
            .env("MEDIA_PROFILE", profile)
            .arg("--list")
            .output()
            .unwrap();
        assert!(output.status.success());
        assert_eq!(
            String::from_utf8(output.stdout)
                .unwrap()
                .lines()
                .collect::<Vec<_>>(),
            expected
        );
        let other = client()
            .args(["--profile", profile, "--test", "setup-only"])
            .output()
            .unwrap();
        assert_eq!(other.status.code(), Some(127));
    }
    let invalid = client()
        .arg("--tls-disable-verify")
        .args(["--profile", "cmsf", "-t", "cmsf-live-join"])
        .env("MEDIA_RUN_ID", "not/a/tuple")
        .output()
        .unwrap();
    assert_eq!(invalid.status.code(), Some(1));
    assert!(
        String::from_utf8(invalid.stdout)
            .unwrap()
            .contains("MEDIA_RUN_ID must contain")
    );
    let output = client()
        .env("MEDIA_PROFILE", "ts")
        .arg("--tls-disable-verify")
        .args(["--profile", "player", "--draft", "18"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    let tap = String::from_utf8(output.stdout).unwrap();
    assert!(tap.contains("not ok 1 - publish-subscribe-media"));
    assert!(tap.contains("requires draft 22"));
}

#[test]
fn initialization_errors_bail_out() {
    let missing = Path::new(env!("CARGO_TARGET_TMPDIR")).join("missing-ca.pem");
    let output = client()
        .arg("--ca")
        .arg(missing)
        .args([
            "-r",
            "https://localhost:4443/private?token=secret",
            "-t",
            "setup-only",
        ])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    let tap = String::from_utf8(output.stdout).unwrap();
    assert!(tap.starts_with("TAP version 14\n# moq_interop_client v"));
    assert!(tap.contains("# Relay: https://localhost:4443\n"));
    assert!(!tap.contains("secret"));
    assert!(tap.contains("1..1\nBail out! TLS initialization failed"));
    let invalid = client()
        .env("TLS_DISABLE_VERIFY", "maybe")
        .output()
        .unwrap();
    assert_eq!(invalid.status.code(), Some(1));
    assert!(
        String::from_utf8(invalid.stdout)
            .unwrap()
            .starts_with("TAP version 14\n1..1\nBail out!")
    );
    assert!(!invalid.stderr.is_empty());
}

struct Relay(std::process::Child);

impl Drop for Relay {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn both_drafts_on_both_transports() {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR"));
    let id = std::process::id();
    let cert = dir.join(format!("interop-{id}.pem"));
    let key = dir.join(format!("interop-{id}.key"));
    let made = rcgen::generate_simple_self_signed(["127.0.0.1".to_owned()]).unwrap();
    std::fs::write(&cert, made.cert.pem()).unwrap();
    std::fs::write(&key, made.signing_key.serialize_pem()).unwrap();
    let mut relay = Relay(
        example("moq_relay_server")
            .args(["--listen", "127.0.0.1:0", "--endpoint", "/", "--cert"])
            .arg(&cert)
            .arg("--key")
            .arg(&key)
            .env("RUST_LOG", "info")
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let mut lines = BufReader::new(relay.0.stderr.take().unwrap()).lines();
    let address = lines
        .by_ref()
        .map_while(Result::ok)
        .find_map(|line| line.split_once("listening on ").map(|(_, s)| s.to_owned()))
        .unwrap();
    std::thread::spawn(move || lines.for_each(drop));
    std::fs::remove_file(key).unwrap();
    for (scheme, transport) in [("moqt", "quic"), ("https", "webtransport-h3")] {
        for draft in [18, 22] {
            let output = client()
                .arg("--ca")
                .arg(&cert)
                .env("RELAY_URL", format!("{scheme}://{address}"))
                .env("MOQ_CLIENT_VERSION", format!("moq-transport-{draft}"))
                .env("TESTCASE", "")
                .env("TLS_DISABLE_VERIFY", "false")
                .output()
                .unwrap();
            let tap = String::from_utf8(output.stdout).unwrap();
            assert!(
                output.status.success(),
                "{tap}\n{}",
                String::from_utf8_lossy(&output.stderr)
            );
            assert!(tap.starts_with("TAP version 14\n# moq_interop_client v"));
            assert!(tap.contains(&format!(
                "# Relay: {scheme}://{address}\n# Draft: draft-{draft}\n1..10\n"
            )));
            let diagnostics: Vec<serde_yaml_ng::Value> = tap
                .split("  ---\n")
                .skip(1)
                .map(|block| {
                    serde_yaml_ng::from_str(block.split_once("  ...\n").unwrap().0).unwrap()
                })
                .collect();
            assert_eq!(diagnostics.len(), 10);
            for diag in &diagnostics {
                assert!(diag["duration_ms"].is_u64());
                for session in diag["sessions"].as_mapping().unwrap().values() {
                    let cid = session["quic_initial_destination_connection_id"]
                        .as_str()
                        .unwrap();
                    assert_eq!(cid.len(), 32);
                    assert!(
                        cid.bytes()
                            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
                    );
                    assert_eq!(session["moqt_version"], format!("moqt-{draft}"));
                }
            }
            assert_eq!(tap.lines().filter(|l| l.starts_with("ok ")).count(), 10);
            assert_eq!(
                tap.matches(&format!("moqt_version: moqt-{draft}\n"))
                    .count(),
                18
            );
            assert_eq!(
                tap.matches(&format!("transport: {transport}\n")).count(),
                18
            );
            assert_eq!(
                tap.matches("quic_initial_destination_connection_id:")
                    .count(),
                18
            );
        }
    }
    let url = format!("moqt://{address}");
    let single = client()
        .env("TLS_DISABLE_VERIFY", "1")
        .env("TESTCASE", "unknown")
        .env("RELAY_URL", "moqt://localhost:1")
        .env("VERBOSE", "1")
        .env("RUST_LOG", "warn")
        .args(["-r", &url, "-t", "setup-only"])
        .output()
        .unwrap();
    assert!(single.status.success());
    assert!(String::from_utf8_lossy(&single.stderr).contains("running setup-only"));
    assert!(!String::from_utf8_lossy(&single.stdout).contains("running setup-only"));
    assert!(
        String::from_utf8(single.stdout)
            .unwrap()
            .contains("1..1\nok 1 - setup-only")
    );
    let wrong = client()
        .arg("--ca")
        .arg(&cert)
        .args(["-r", &format!("{url}/wrong"), "-t", "announce-only"])
        .output()
        .unwrap();
    assert_eq!(wrong.status.code(), Some(1));
    assert!(
        String::from_utf8(wrong.stdout)
            .unwrap()
            .contains("not ok 1 - announce-only")
    );
    std::fs::remove_file(cert).unwrap();
}

#[test]
fn silent_relay_reports_a_failed_setup_with_its_initial_connection_id() {
    let socket = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let output = client()
        .args([
            "--tls-disable-verify",
            "-t",
            "setup-only",
            "-r",
            &format!("moqt://{}", socket.local_addr().unwrap()),
        ])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    let tap = String::from_utf8(output.stdout).unwrap();
    assert!(tap.contains("not ok 1 - setup-only"), "{tap}");
    assert!(tap.contains("timed out"), "{tap}");
    assert!(!tap.contains("moqt_version:"));
    let mut initial = [0; 2048];
    socket
        .set_read_timeout(Some(std::time::Duration::from_secs(1)))
        .unwrap();
    let (size, _) = socket.recv_from(&mut initial).unwrap();
    // Long header: first byte, version, DCID length, DCID.
    assert!(size >= 1200);
    assert_eq!(initial[5], 16);
    let id = u128::from_be_bytes(initial[6..22].try_into().unwrap());
    assert!(tap.contains(&format!("{id:032x}")), "{tap}");
}

#[tokio::test]
async fn a_missing_reply_and_a_stalled_shutdown_both_fail() {
    use moqt::proto::{PublishNamespace, PublishNamespaceOk, TrackNamespace, Version};
    use moqt::transport::quic::quinn::{QuinnTransport, rustls, server_config, transport_config};
    use moqt::{Config, MoQSession, Request, Transport, default_runtime};
    use std::sync::Arc;
    use std::time::Duration;
    use tokio::time::timeout;

    let made = rcgen::generate_simple_self_signed(["127.0.0.1".to_owned()]).unwrap();
    let key = rustls::pki_types::PrivatePkcs8KeyDer::from(made.signing_key.serialize_der());
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let tls = rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![made.cert.der().clone()], key.into())
        .unwrap();
    let config = server_config(tls, Version::ALL, transport_config()).unwrap();
    let runtime = default_runtime().unwrap();
    let transport =
        QuinnTransport::server(runtime.clone(), "127.0.0.1:0".parse().unwrap(), config).unwrap();
    let url = format!("moqt://{}", transport.local_addr().unwrap());
    let limit = Duration::from_secs(10);

    for stall_shutdown in [false, true] {
        let child = tokio::process::Command::from(client())
            .kill_on_drop(true)
            .args([
                "-r",
                &url,
                "--tls-disable-verify",
                "-t",
                "publish-namespace-done",
            ])
            .stderr(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let (session, request) = timeout(limit, async {
            let connection = transport.accept().await.unwrap();
            let session = MoQSession::accept(runtime.clone(), connection, Config::default())
                .await
                .unwrap();
            let Some(Request::PublishNamespace(request)) = session.next_request().await.unwrap()
            else {
                panic!("expected PUBLISH_NAMESPACE")
            };
            (session, request)
        })
        .await
        .unwrap();
        assert_eq!(
            request.track_namespace,
            TrackNamespace::new(["moq-test", "interop"])
        );
        let pending =
            session.publish_namespace(PublishNamespace::new(TrackNamespace::new(["pending"])));
        tokio::pin!(pending);
        let _published = if stall_shutdown {
            // Leave a peer request open before acknowledging the client's
            // announcement. The client cannot drain this session cleanly.
            assert!(
                timeout(Duration::from_millis(100), &mut pending)
                    .await
                    .is_err()
            );
            Some(request.accept(PublishNamespaceOk::default()).unwrap())
        } else {
            None
        };
        let output = timeout(limit, child.wait_with_output())
            .await
            .unwrap()
            .unwrap();
        let tap = String::from_utf8(output.stdout).unwrap();
        assert_eq!(output.status.code(), Some(1), "{tap}");
        assert!(tap.contains("not ok 1 - publish-namespace-done"), "{tap}");
        let phase = if stall_shutdown {
            "graceful session shutdown"
        } else {
            "PUBLISH_NAMESPACE response"
        };
        assert!(
            tap.contains(&format!("timed out waiting for {phase}")),
            "{tap}"
        );
        assert!(tap.contains("moqt_version: moqt-22"));
    }
}
