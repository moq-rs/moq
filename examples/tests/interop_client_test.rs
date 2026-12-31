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
        "VERBOSE",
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
            assert!(tap.starts_with("TAP version 14\n1..10\n"));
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
        .args(["-r", &url, "-t", "setup-only"])
        .output()
        .unwrap();
    assert!(single.status.success());
    assert!(
        String::from_utf8(single.stdout)
            .unwrap()
            .starts_with("TAP version 14\n1..1\nok 1 - setup-only")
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
