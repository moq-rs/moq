//! TAP 14 for moq-interop-runner. Keep the plan and test points on stdout.
use std::collections::BTreeMap;
use std::process::ExitCode;
use std::time::Duration;

use anyhow::Result;
use serde::Serialize;

use super::{Args, Case, Run};

fn one_line(value: &str) -> String {
    value.replace(
        |c: char| c.is_control() || matches!(c, '\u{2028}' | '\u{2029}'),
        " ",
    )
}

pub(super) fn header(args: &Args, count: usize) {
    println!("TAP version 14");
    println!("# moq_interop_client v{}", env!("CARGO_PKG_VERSION"));
    // The path, query and fragment may contain credentials.
    let scheme = if args.relay.is_web_transport {
        "https"
    } else {
        "moqt"
    };
    println!(
        "# Relay: {scheme}://{}",
        one_line(args.relay.uri.authority())
    );
    if let [version] = args.draft {
        println!("# Draft: {}", version.alpn().replace("moqt-", "draft-"));
    } else {
        println!("# Draft: negotiated per session");
    }
    println!("1..{count}");
}

pub(super) fn bail_out(reason: &str) -> ExitCode {
    println!("Bail out! {}", one_line(reason));
    ExitCode::FAILURE
}

pub(super) fn unsupported(name: &str) -> ExitCode {
    // An arbitrary CLI argument must not introduce another TAP point or directive.
    let name = if name
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
    {
        name
    } else {
        "unknown-test"
    };
    println!("ok 1 - {name} # SKIP not implemented");
    ExitCode::from(127)
}

#[derive(Serialize)]
struct Diagnostics<'a> {
    #[serde(flatten)]
    fields: &'a BTreeMap<String, serde_json::Value>,
    duration_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    message: Option<String>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    sessions: BTreeMap<&'static str, SessionInfo>,
}

#[derive(Serialize)]
struct SessionInfo {
    quic_initial_destination_connection_id: String,
    #[serde(flatten)]
    negotiated: Option<Negotiated>,
}

#[derive(Serialize)]
struct Negotiated {
    moqt_version: &'static str,
    transport: &'static str,
    alpn: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    webtransport_protocol: Option<&'static str>,
}

pub(super) fn report(
    run: &Run<'_>,
    index: usize,
    test: Case,
    elapsed: Duration,
    outcome: &Result<()>,
) -> Result<()> {
    let mut sessions = BTreeMap::new();
    for attempt in &run.sessions {
        let Some(cid) = attempt.cid.get() else {
            continue;
        };
        let negotiated = attempt.session.as_ref().map(|session| {
            let version = session.version().alpn();
            let web = run.args.relay.is_web_transport;
            Negotiated {
                moqt_version: version,
                transport: if web { "webtransport-h3" } else { "quic" },
                alpn: if web { "h3" } else { version },
                webtransport_protocol: web.then_some(version),
            }
        });
        sessions.insert(
            attempt.role,
            SessionInfo {
                quic_initial_destination_connection_id: format!("{cid:032x}"),
                negotiated,
            },
        );
    }
    let yaml = serde_yaml_ng::to_string(&Diagnostics {
        fields: &run.media.fields,
        duration_ms: elapsed.as_millis() as u64,
        message: outcome
            .as_ref()
            .err()
            .map(|error| one_line(&format!("{error:#}"))),
        sessions,
    })?;
    run.media.print(&test.name(), outcome);
    let status = if outcome.is_ok() { "ok" } else { "not ok" };
    println!("{status} {index} - {}", test.name());
    println!("  ---");
    for line in yaml.lines() {
        println!("  {line}");
    }
    println!("  ...");
    Ok(())
}
