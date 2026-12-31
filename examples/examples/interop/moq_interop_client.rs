//! Test a relay with the moq-interop-runner client interface. Only TAP goes to stdout.
mod cases;
mod data;
mod media;
mod tap;
mod tls;
#[path = "../util/mod.rs"]
mod util;

use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, ensure};
use clap::{Parser, ValueEnum};
use moqt::MoQSession;
use moqt::proto::Version;
use moqt::transport::quic::quinn::{quinn::ConnectionId, rustls::ClientConfig};
use tokio::task::JoinSet;
use tokio::time::{sleep, timeout};

use cases::Case;

#[derive(Parser)]
struct Args {
    /// moqt:// for native QUIC or https:// for WebTransport
    #[arg(short, long, env="RELAY_URL", default_value="https://localhost:4443", value_parser=util::parse_url)]
    relay: util::Url,
    /// Select the suite advertised to the runner
    #[arg(long, env = "MEDIA_PROFILE", value_enum, default_value = "control")]
    profile: media::Profile,
    /// Run one test in this suite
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
    finished: bool,
    role: &'static str,
    session: Option<MoQSession>,
    cid: Arc<OnceLock<u128>>,
}

struct Run<'a> {
    args: &'a Args,
    tls: &'a ClientConfig,
    sessions: Vec<Session>,
    media: media::Report,
}

/// Bound each protocol wait independently of the scenario deadline.
async fn wait_for<T>(limit: Duration, what: &str, operation: impl Future<Output = T>) -> Result<T> {
    timeout(limit, operation).await.with_context(|| {
        format!(
            "timed out waiting for {what} after {} ms",
            limit.as_millis()
        )
    })
}

impl Run<'_> {
    async fn connect(&mut self, role: &'static str) -> Result<MoQSession> {
        // Keep the Initial DCID even when SETUP fails or the scenario times out.
        self.sessions.push(Session {
            role,
            session: None,
            finished: false,
            cid: Arc::default(),
        });
        let attempt = self.sessions.last_mut().unwrap();
        let connect = util::connect_with(
            &self.args.relay,
            self.tls.clone(),
            self.args.draft,
            Duration::from_millis(900),
            |config| {
                attempt.cid = Arc::default();
                let cid = attempt.cid.clone();
                config.initial_dst_cid_provider(Arc::new(move || {
                    let id = cid.get_or_init(rand::random::<u128>);
                    ConnectionId::new(&id.to_be_bytes())
                }));
            },
        );
        let session = wait_for(Duration::from_secs(5), &format!("{role} SETUP"), connect)
            .await?
            .with_context(|| format!("{role} SETUP"))?;
        attempt.session = Some(session.clone());
        Ok(session)
    }

    // Drain in parallel so a five-session scenario has one shutdown deadline.
    // Unlike close(), drain() returns the transport or protocol error.
    async fn finish(&self) -> Result<()> {
        let mut drains = JoinSet::new();
        for attempt in self.sessions.iter().filter(|s| !s.finished) {
            if let Some(session) = &attempt.session {
                ensure!(
                    !session.with(|core, _| core.is_closed())?,
                    "{} session closed",
                    attempt.role
                );
                let role = attempt.role;
                let session = session.clone();
                drains.spawn(async move {
                    session
                        .drain()
                        .await
                        .with_context(|| format!("{role} shutdown"))
                });
            }
        }
        while let Some(result) = drains.join_next().await {
            result??;
        }
        Ok(())
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> ExitCode {
    let args = match Args::try_parse() {
        Ok(args) => args,
        Err(error) if !error.use_stderr() => error.exit(),
        Err(error) => {
            let _ = error.print();
            println!("TAP version 14\n1..1");
            return tap::bail_out("invalid client configuration (see stderr)");
        }
    };
    let all = Case::value_variants()
        .iter()
        .copied()
        .filter(|c| c.profile() == args.profile);
    if args.list {
        for test in all {
            println!("{}", test.name());
        }
        return ExitCode::SUCCESS;
    }
    let tests: Vec<_> = all
        .filter(|t| args.test.is_empty() || args.test == t.name())
        .collect();
    tap::header(&args, tests.len().max(1));
    if tests.is_empty() {
        return tap::unsupported(&args.test);
    }
    let mut logger =
        env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("warn"));
    if args.verbose {
        logger.filter_module(module_path!(), log::LevelFilter::Debug);
    }
    logger.init();
    let tls = match tls::config(&args.ca, args.tls_disable_verify) {
        Ok(tls) => tls,
        Err(error) => return tap::bail_out(&format!("TLS initialization failed: {error:#}")),
    };
    let mut exit = ExitCode::SUCCESS;
    for (i, test) in tests.into_iter().enumerate() {
        let mut run = Run {
            args: &args,
            tls: &tls,
            sessions: Vec::new(),
            media: Default::default(),
        };
        log::debug!("running {}", test.name());
        let start = Instant::now();
        let result = wait_for(test.limit(), &test.name(), async {
            Box::pin(test.run(&mut run)).await?;
            wait_for(
                Duration::from_secs(2),
                "graceful session shutdown",
                run.finish(),
            )
            .await?
        })
        .await
        .and_then(|result| result);
        if let Err(error) = tap::report(&run, i + 1, test, start.elapsed(), &result) {
            return tap::bail_out(&format!("cannot encode diagnostics: {error}"));
        }
        if result.is_err() {
            exit = ExitCode::FAILURE;
            // A failed or cancelled scenario may still have active requests.
            for session in run.sessions.into_iter().filter_map(|s| s.session) {
                let _ = timeout(Duration::from_millis(200), session.close()).await;
            }
        }
    }
    sleep(Duration::from_millis(200)).await;
    exit
}
