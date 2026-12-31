//! Test a relay with the moq-interop-runner client interface. Only TAP goes to stdout.
mod cases;
mod data;
mod tls;
#[path = "../util/mod.rs"]
mod util;

use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, ensure};
use clap::{Parser, ValueEnum};
use moqt::MoQSession;
use moqt::proto::Version;
use moqt::transport::quic::quinn::{quinn::ConnectionId, rustls::ClientConfig};
use tokio::time::{sleep, timeout};

use cases::Case;

#[derive(Parser)]
struct Args {
    /// moqt:// for native QUIC or https:// for WebTransport
    #[arg(short, long, env="RELAY_URL", default_value="https://localhost:4443", value_parser=util::parse_url)]
    relay: util::Url,
    /// Run one test (default: all)
    #[arg(short, long, env = "TESTCASE", default_value = "")]
    test: String,
    /// Print test names and exit
    #[arg(short, long)]
    list: bool,
    #[arg(short, long, env="VERBOSE", action=clap::ArgAction::Set, num_args=0..=1, default_missing_value="true", default_value="false", value_parser=flag)]
    verbose: bool,
    /// Only for test relays with untrusted certificates
    #[arg(long, env="TLS_DISABLE_VERIFY", action=clap::ArgAction::Set, num_args=0..=1, default_missing_value="true", default_value="false", value_parser=flag)]
    tls_disable_verify: bool,
    /// Trusted certificates in PEM format
    #[arg(long, env="SSL_CERT_FILE", default_value=if cfg!(target_os="macos") {"/etc/ssl/cert.pem"} else {"/etc/ssl/certs/ca-certificates.crt"})]
    ca: PathBuf,
    /// Pin moq-transport-18 or moq-transport-22 (default: negotiate)
    #[arg(long, env="MOQ_CLIENT_VERSION", value_parser=drafts, default_value="")]
    draft: &'static [Version],
}

fn flag(value: &str) -> Result<bool, String> {
    match value {
        "1" | "true" => Ok(true),
        "0" | "false" | "" => Ok(false),
        _ => Err("expected 1, true, 0 or false".into()),
    }
}

fn drafts(value: &str) -> Result<&'static [Version]> {
    match value.strip_prefix("moq-transport-").unwrap_or(value) {
        "" => Ok(Version::ALL),
        "18" => Ok(&[Version::Draft18]),
        "22" => Ok(&[Version::Draft22]),
        _ => anyhow::bail!("expected moq-transport-18 or moq-transport-22"),
    }
}

struct Session {
    role: &'static str,
    session: MoQSession,
    cid: u128,
}

struct Run<'a> {
    args: &'a Args,
    tls: &'a ClientConfig,
    sessions: Vec<Session>,
}

impl Run<'_> {
    async fn connect(&mut self, role: &'static str) -> Result<MoQSession> {
        let mut cid = 0;
        let connect = util::connect_with(
            &self.args.relay,
            self.tls.clone(),
            self.args.draft,
            Duration::from_millis(900),
            |config| {
                let id = rand::random::<u128>();
                cid = id;
                config.initial_dst_cid_provider(Arc::new(move || {
                    ConnectionId::new(&id.to_be_bytes())
                }));
            },
        );
        let session = timeout(Duration::from_secs(5), connect)
            .await
            .context("SETUP timed out")?
            .with_context(|| format!("{role} SETUP"))?;
        self.sessions.push(Session {
            role,
            session: session.clone(),
            cid,
        });
        Ok(session)
    }

    fn check_sessions(&self) -> Result<()> {
        for s in &self.sessions {
            ensure!(
                !s.session.with(|core, _| core.is_closed())?,
                "{} session closed",
                s.role
            );
        }
        Ok(())
    }

    fn report(&self, index: usize, test: Case, elapsed: Duration, outcome: &Result<()>) {
        let status = if outcome.is_ok() { "ok" } else { "not ok" };
        println!("{status} {index} - {}", test.name());
        println!("  ---\n  duration_ms: {}", elapsed.as_millis());
        if let Err(error) = outcome {
            // A peer's reason phrase must not inject TAP records or YAML.
            let message: String = format!("{error:#}")
                .chars()
                .map(|c| {
                    if c.is_control() || matches!(c, '\u{2028}' | '\u{2029}') {
                        ' '
                    } else {
                        c
                    }
                })
                .collect();
            println!("  message: '{}'", message.replace('\'', "''"));
        }
        if !self.sessions.is_empty() {
            println!("  sessions:");
        }
        for s in &self.sessions {
            let version = s.session.version().alpn();
            println!("    {}:\n      moqt_version: {version}", s.role);
            if self.args.relay.is_web_transport {
                println!(
                    "      transport: webtransport-h3\n      alpn: h3\n      webtransport_protocol: {version}"
                );
            } else {
                println!("      transport: quic\n      alpn: {version}");
            }
            println!(
                "      quic_initial_destination_connection_id: \"{:032x}\"",
                s.cid
            );
        }
        println!("  ...");
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<ExitCode> {
    let args = Args::parse();
    let all = Case::value_variants();
    if args.list {
        for test in all {
            println!("{}", test.name());
        }
        return Ok(ExitCode::SUCCESS);
    }
    let tests: Vec<_> = all
        .iter()
        .copied()
        .filter(|t| args.test.is_empty() || args.test == t.name())
        .collect();
    if tests.is_empty() {
        eprintln!("Unknown test: {}", args.test);
        return Ok(ExitCode::from(127));
    }
    env_logger::Builder::from_env(
        env_logger::Env::default().default_filter_or(if args.verbose { "debug" } else { "warn" }),
    )
    .init();
    let tls = tls::config(&args.ca, args.tls_disable_verify)?;
    println!("TAP version 14\n1..{}", tests.len());
    let mut exit = ExitCode::SUCCESS;
    for (i, test) in tests.into_iter().enumerate() {
        let mut run = Run {
            args: &args,
            tls: &tls,
            sessions: Vec::new(),
        };
        let start = Instant::now();
        let result = timeout(test.limit(), test.run(&mut run))
            .await
            .context("test deadline exceeded")
            .and_then(|r| r)
            .and_then(|_| run.check_sessions());
        run.report(i + 1, test, start.elapsed(), &result);
        if result.is_err() {
            exit = ExitCode::FAILURE;
        }
        for session in run.sessions {
            let _ = timeout(Duration::from_millis(200), session.session.close()).await;
        }
    }
    sleep(Duration::from_millis(200)).await;
    Ok(exit)
}
