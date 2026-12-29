//! Runs `moq_date_server` and `moq_text_client` as a user does: two programs that find
//! each other on the network.

use std::io::{BufRead, BufReader};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use moqt::proto::{
    self, ControlMessage, Event, FullTrackName, MoQSettings, PublishOk, RequestId, RequestUpdate,
    RequestUpdateParameters, Setup, Timed, TrackData, TrackItem, TrackNamespace, Version,
};
use moqt::transport::quinn::rustls::{self, pki_types};
use moqt::transport::quinn::{QuinnTransport, server_config, transport_config};
use moqt::{Connection, MoQServer, UdpHandle, UdpOutput, default_runtime};
use pki_types::pem::PemObject;
use pki_types::{CertificateDer, PrivateKeyDer};
use sansio::Protocol;

/// Nothing here takes longer, unless it hangs.
const TIMEOUT: Duration = Duration::from_secs(30);

/// `cargo test` builds the examples, next to the tests.
fn example(name: &str) -> Command {
    let test = std::env::current_exe().unwrap();
    let file = format!("examples/{name}{}", std::env::consts::EXE_SUFFIX);
    let programs = test.ancestors().map(|folder| folder.join(&file));
    let program = programs.into_iter().find(|program| program.exists());
    let mut command = Command::new(program.expect("run `cargo build --examples` first"));
    command
        .env("RUST_LOG", "info")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    command
}

/// A certificate and its key, as PEM files.
struct Certificate {
    cert: PathBuf,
    key: PathBuf,
}

impl Certificate {
    fn new(name: &str) -> Self {
        let made = rcgen::generate_simple_self_signed(vec!["127.0.0.1".to_owned()]).unwrap();
        let folder = Path::new(env!("CARGO_TARGET_TMPDIR"));
        // Another run of the tests may be under way.
        let name = format!("{name}-{}", std::process::id());
        let cert = folder.join(format!("{name}.cert.pem"));
        let key = folder.join(format!("{name}.key.pem"));
        std::fs::write(&cert, made.cert.pem()).unwrap();
        std::fs::write(&key, made.signing_key.serialize_pem()).unwrap();
        Self { cert, key }
    }
}

/// Never outlives its test.
struct Program(Option<Child>);

impl Program {
    fn start(mut command: Command) -> Self {
        Self(Some(command.spawn().unwrap()))
    }

    /// Waits until it ends by itself.
    fn output(mut self) -> Output {
        let end = Instant::now() + TIMEOUT;
        while self.0.as_mut().unwrap().try_wait().unwrap().is_none() {
            assert!(Instant::now() < end, "it does not end");
            std::thread::sleep(Duration::from_millis(20));
        }
        self.0.take().unwrap().wait_with_output().unwrap()
    }
}

impl Drop for Program {
    fn drop(&mut self) {
        if let Some(child) = &mut self.0 {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

impl Drop for Certificate {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.cert);
        let _ = std::fs::remove_file(&self.key);
    }
}

struct DateServer {
    program: Program,
    address: SocketAddr,
    certificate: Certificate,
}

impl DateServer {
    fn start(name: &str, mode: &str) -> Self {
        let certificate = Certificate::new(name);
        let mut command = example("moq_date_server");
        command
            .args(["--listen", "127.0.0.1:0", "--mode", mode])
            .arg("--cert")
            .arg(&certificate.cert)
            .arg("--key")
            .arg(&certificate.key);
        let mut program = Program::start(command);
        let log = program.0.as_mut().unwrap().stderr.take().unwrap();
        let mut lines = BufReader::new(log).lines().map(Result::unwrap);
        let address = lines.find_map(|line| Some(line.split_once("listening on ")?.1.to_owned()));
        // Somebody has to read the rest, or the server waits at some time.
        std::thread::spawn(move || lines.for_each(drop));
        Self {
            program,
            address: address
                .expect("the server does not listen")
                .parse()
                .unwrap(),
            certificate,
        }
    }

    fn client(&self, arguments: &[&str]) -> Program {
        let mut command = example("moq_text_client");
        command
            .args(["--connect-url", &format!("moqt://{}", self.address)])
            .arg("--ca")
            .arg(&self.certificate.cert)
            .args(arguments);
        Program::start(command)
    }

    /// As with Ctrl-C.
    #[cfg(unix)]
    fn stop(self) {
        let id = self.program.0.as_ref().unwrap().id().to_string();
        let result = Command::new("kill").args(["-INT", &id]).status();
        assert!(result.unwrap().success());
        assert!(self.program.output().status.success());
    }

    /// There is no such signal, so it is killed.
    #[cfg(not(unix))]
    fn stop(self) {
        drop(self.program);
    }
}

/// The seconds, or the date at the beginning of a minute, or the end of one.
#[track_caller]
fn assert_is_time(line: &str) {
    let is_second = line.parse::<u64>().is_ok_and(|second| second < 60);
    let is_minute = line.len() == "2026-12-28 10:30:".len() && line.ends_with(':');
    let is_end = line.starts_with("ObjectStatus=") || line.is_empty();
    assert!(is_second || is_minute || is_end, "{line:?}");
}

/// Both versions at once, on one server.
fn assert_clients_see_the_time(mode: &str) {
    let server = DateServer::start(mode, mode);
    let clients = [
        server.client(&["--versions", "18", "--objects", "2"]),
        server.client(&["--versions", "22", "--objects", "3", "--sg", "0"]),
    ];
    for (client, objects) in clients.into_iter().zip([2, 3]) {
        let output = client.output();
        let log = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{log}");
        let text = String::from_utf8(output.stdout).unwrap();
        let lines: Vec<_> = text.lines().collect();
        assert_eq!(lines.len(), objects, "{text}");
        lines.into_iter().for_each(assert_is_time);
    }
    server.stop();
}

#[test]
fn a_stream_per_group() {
    assert_clients_see_the_time("spg");
}

#[test]
fn a_stream_per_object() {
    assert_clients_see_the_time("spo");
}

#[test]
fn a_datagram_per_object() {
    assert_clients_see_the_time("datagram");
}

#[test]
fn a_track_that_is_not_there() {
    let server = DateServer::start("missing", "spg");
    let output = server.client(&["--track-name", "weather"]).output();
    assert!(!output.status.success());
    let log = String::from_utf8_lossy(&output.stderr);
    assert!(log.contains("no such track"), "{log}");
    server.stop();
}

#[test]
fn a_version_that_nobody_knows() {
    let mut command = example("moq_date_server");
    command.args(["--versions", "22,17"]);
    let output = Program::start(command).output();
    assert!(!output.status.success());
    let log = String::from_utf8_lossy(&output.stderr);
    assert!(log.contains("the versions are 18 and 22"), "{log}");
}

/// The date server connects to a relay, which is played by this test.
async fn relay(mut server: UdpHandle<MoQServer<QuinnTransport>>, version: Version) {
    let mut objects = 0;
    loop {
        let (session_id, event) = match server.next().await.unwrap() {
            UdpOutput::Event(event) => event.message,
            UdpOutput::Data(data) => {
                let (session_id, TrackData { item, .. }) = data.message;
                if !matches!(item, TrackItem::BeginObject { .. }) {
                    continue;
                }
                objects += 1;
                if objects == 2 {
                    let mut params = RequestUpdateParameters::default();
                    params.forward = Some(false);
                    let update = RequestUpdate::new(RequestId::Peer(0), params);
                    let command = proto::Command::Control {
                        request_id: RequestId::Local(0),
                        message: ControlMessage::RequestUpdate(update),
                    };
                    let send = |server: &mut MoQServer<_>, now| {
                        server.handle_event(Timed::new(now, (session_id, command)))
                    };
                    server.with(send).unwrap();
                }
                continue;
            }
            other => panic!("{other:?}"),
        };
        match event {
            Event::Setup(setup) => {
                assert_eq!(setup.path.as_deref(), Some("/live"));
                let chosen = |server: &mut MoQServer<QuinnTransport>, _| {
                    server.connection(session_id).unwrap().version()
                };
                assert_eq!(server.with(chosen), Some(version));
            }
            Event::Control {
                request_id,
                message: ControlMessage::Publish(publish),
            } => {
                let track = FullTrackName::new(TrackNamespace::new(["clock"]), "date");
                assert_eq!(publish.full_track_name, track);
                let command = proto::Command::Control {
                    request_id,
                    message: ControlMessage::PublishOk(PublishOk::default()),
                };
                let send = |server: &mut MoQServer<_>, now| {
                    server.handle_event(Timed::new(now, (session_id, command)))
                };
                server.with(send).unwrap();
            }
            Event::Control {
                message: ControlMessage::RequestUpdateOk(_),
                ..
            } => {
                // Two more would come. One may have been under way.
                tokio::time::sleep(Duration::from_millis(2200)).await;
                let mut late = 0;
                while let Some(data) = server.with(|server, _| server.poll_read()) {
                    let (_, TrackData { item, .. }) = data.message;
                    late += usize::from(matches!(item, TrackItem::BeginObject { .. }));
                }
                assert!(late <= 1, "{late}");
                return server.close().await.unwrap();
            }
            other => panic!("{other:?}"),
        }
    }
}

async fn assert_a_relay_gets_the_time(name: &str, version: Version, versions: &str) {
    let certificate = Certificate::new(name);
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let cert = CertificateDer::from_pem_file(&certificate.cert).unwrap();
    let key = PrivateKeyDer::from_pem_file(&certificate.key).unwrap();
    let tls = rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![cert], key)
        .unwrap();
    let quic = server_config(tls, Version::ALL, transport_config()).unwrap();
    let now = Instant::now();
    let adapter = QuinnTransport::server(now, quic);
    let server = MoQServer::new(now, adapter, Setup::default(), MoQSettings::default()).unwrap();
    let runtime = default_runtime().unwrap();
    let server = UdpHandle::bind(runtime, "127.0.0.1:0".parse().unwrap(), server).unwrap();

    let mut command = example("moq_date_server");
    command
        .args([
            "--relay-url",
            &format!("moqt://{}/live", server.local_addr()),
        ])
        .arg("--ca")
        .arg(&certificate.cert)
        .args(["--ns", "clock", "--versions", versions]);
    let program = Program::start(command);
    let relay = tokio::time::timeout(TIMEOUT, relay(server, version));
    relay.await.expect("the relay waits");

    // Without a relay there is nothing to do.
    let output = program.output();
    assert!(!output.status.success());
    let log = String::from_utf8_lossy(&output.stderr);
    assert!(log.contains("the session has ended"), "{log}");
}

#[tokio::test]
async fn a_relay_gets_the_time_at_draft_18() {
    assert_a_relay_gets_the_time("relay18", Version::Draft18, "18").await;
}

#[tokio::test]
async fn a_relay_gets_the_time_at_draft_22() {
    assert_a_relay_gets_the_time("relay22", Version::Draft22, "22,18").await;
}
