//! Raw TS on one track. The oracle consumes arrival order separately from bytes.
use super::*;
use moqt::proto::code::PublishDoneStatusCode;
use moqt::proto::message::PublishDone;
use std::{cell::Cell, io::Write, path::Path};
use tokio::time::timeout_at;

const PACKET: usize = 188;
const CHUNK: usize = 32 * PACKET;
const SECOND: Duration = Duration::from_secs(1);

struct Fixture {
    data: Bytes,
    starts: Vec<usize>,
}
impl Fixture {
    fn parse(data: Bytes) -> Result<Self> {
        ensure!(data.len().is_multiple_of(PACKET), "partial TS packet");
        let mut starts = Vec::new();
        for (i, p) in data.as_chunks::<PACKET>().0.iter().enumerate() {
            ensure!(p[0] == 0x47, "sync lost at packet {i}");
            // Payload unit start + adaptation field random-access indicator
            // on the runner's program 1 video PID (0x100).
            if p[1] & 0x5f == 0x41 && p[2] == 0 && p[3] & 0x20 != 0 && p[4] > 0 && p[5] & 0x40 != 0
            {
                starts.push(i * PACKET);
            }
        }
        ensure!(starts.len() >= 10, "missing random access points");
        Ok(Self { data, starts })
    }
    // The runner fixture has a constant mux rate of 2 Mbit/s.
    fn time(offset: usize) -> Duration {
        Duration::from_secs_f64(offset as f64 / 250_000.0)
    }
    async fn send(
        &self,
        output: &mut Output,
        t0: Instant,
        opened: &Cell<u64>,
        enabled: bool,
    ) -> Result<()> {
        output.forward |= enabled;
        for i in 0..self.starts.len() {
            let start = self.starts[i];
            let end = self.starts.get(i + 1).copied().unwrap_or(self.data.len());
            let at = t0 + Self::time(start);
            while Instant::now() < at {
                tokio::select! {
                    r=output.update()=>r?,
                    _=sleep_until(at)=>break,
                }
            }
            opened.set(i as u64);
            let chunks = (start..end).step_by(CHUNK).map(|offset| {
                (
                    t0 + Self::time(offset),
                    self.data.slice(offset..end.min(offset + CHUNK)),
                )
            });
            output.send_group(i as u64, chunks).await?;
        }
        Ok(())
    }
}

pub(super) async fn test(case: Case, run: &mut Run<'_>, source: &Source) -> Result<()> {
    let late = matches!(case, Case::TsLateSubscriber);
    let args: &[&str] = if late { &["--late-join"] } else { &[] };
    run.media.set("media_format", "mpeg-ts");
    run.media
        .set("ts_packaging", "raw 188-byte packets, track ts, subgroup 0");
    let path = source.dir.join("fixture.ts");
    let fixture = Fixture::parse(fs::read(&path)?.into())?;
    let mut output = source.publish("ts").await?;
    let subscriber = run.connect("subscriber").await?;
    let opened = Cell::new(0);
    let mut initial = None;
    if !late {
        let subscribe = source.subscribe(&subscriber, "ts");
        tokio::pin!(subscribe);
        initial = Some(loop {
            tokio::select! {
                r=&mut subscribe=>break r?,
                r=output.update()=>r?,
            }
        });
        // The relay may have enabled the track before SUBSCRIBE_OK.
        ensure!(output.forward, "track still suppressed after subscription");
    }
    let t0 = Instant::now();
    let deadline = t0 + SECOND * 30;
    let mut join = None;
    let mut join_offset = 0;
    let receive = async {
        if late {
            sleep_until(t0 + Duration::from_millis(8500)).await;
            join_offset = t0.elapsed().as_millis() as u64;
            let g = opened.get();
            initial = Some(source.subscribe(&subscriber, "ts").await?);
            join = Some((g, opened.get()));
        }
        let mut sub = initial.context("missing TS subscription")?;
        let mut bytes = 0;
        let mut objects = Vec::new();
        let end = loop {
            match timeout_at(deadline, next(&mut sub)).await {
                Ok(Ok(Some(o))) => {
                    bytes += o.data.len();
                    ensure!(
                        bytes <= 16 * 1024 * 1024 && objects.len() < 100_000,
                        "excess TS data"
                    );
                    objects.push(o);
                }
                Ok(Ok(None)) => break "end".to_owned(),
                Ok(Err(e)) => break format!("error: {e}"),
                Err(_) => break "deadline".to_owned(),
            }
        };
        Ok::<_, anyhow::Error>((objects, bytes, end))
    };
    let send = async {
        fixture.send(&mut output, t0, &opened, !late).await?;
        sleep_until(t0 + SECOND * 20).await;
        let done = PublishDone::new(PublishDoneStatusCode::TRACK_ENDED, "");
        output.track.publish_done(done)?;
        Ok::<_, anyhow::Error>(())
    };
    let (_, (mut objects, bytes, end)) =
        timeout_at(deadline, async { tokio::try_join!(send, receive) })
            .await
            .context("TS delivery deadline")??;
    run.end("subscriber").await?;
    run.end("publisher").await?;
    let report = &mut run.media;
    report.set("track_end", end);
    report.set("join_offset_ms", join_offset);
    ensure!(!objects.is_empty(), "no TS objects delivered");
    let dir = tempfile::tempdir()?;
    let log = dir.path().join("objects.txt");
    let data = dir.path().join("received.ts");
    let mut arrival = std::io::BufWriter::new(fs::File::create(&log)?);
    for o in &objects {
        writeln!(arrival, "{} {} {}", o.group, o.id, o.data.len())?;
    }
    arrival.flush()?;
    objects.sort_by_key(|o| (o.group, o.id));
    let mut received = std::io::BufWriter::new(fs::File::create(&data)?);
    for o in &objects {
        received.write_all(&o.data)?;
    }
    received.flush()?;
    let first = objects[0].group;
    report.set("first_group", first);
    report.set("last_group", objects.last().unwrap().group);
    report.set("bytes_received", bytes);
    report.set("objects_received", objects.len());
    report.set(
        "groups_received",
        1 + objects
            .windows(2)
            .filter(|w| w[0].group != w[1].group)
            .count(),
    );
    let checked = oracle(report, &path, &log, &data, args).await;
    if let Some((g, ok)) = join {
        report.set("join_group", g);
        report.set("join_group_ok", ok);
        report.set("failed_check", "join-point");
        ensure!(
            (g..=ok + 1).contains(&first),
            "joined group {first}, expected {g} through {}",
            ok + 1
        );
        report.pass("join-point");
    }
    report.fields.remove("failed_check");
    checked
}

async fn oracle(
    report: &mut Report,
    path: &Path,
    log: &Path,
    data: &Path,
    args: &[&str],
) -> Result<()> {
    let checker = env::var_os("MEDIA_TS_CHECKER").unwrap_or_else(|| "/app/check-ts.py".into());
    let result = Command::new("python3")
        .arg(checker)
        .env("TSDUCK_NO_VERSION_CHECK", "1")
        .arg("--fixture")
        .arg(path)
        .arg("--received")
        .arg(data)
        .arg("--objects")
        .arg(log)
        .args(args)
        .kill_on_drop(true)
        .output()
        .await?;
    let output = std::str::from_utf8(&result.stdout)?;
    let mut reason = None;
    for line in output.lines() {
        if line.starts_with("ok ") || line.starts_with("not ok ") {
            report.checks.push(line.to_owned());
        } else if let Some((key, value)) = line.strip_prefix("# ").and_then(|s| s.split_once(": "))
        {
            if key == "message" {
                reason = Some(value);
            } else if key.starts_with("ts_") || key == "first_mismatch" {
                report.set(
                    key,
                    serde_json::from_str::<Value>(value).unwrap_or_else(|_| value.into()),
                );
            }
        } else if line.starts_with("Bail out!") {
            bail!("{line}")
        }
    }
    ensure!(
        result.status.success()
            && report
                .checks
                .iter()
                .any(|c| c.contains(" - byte-identical "))
            && !report.checks.iter().any(|c| c.starts_with("not ok")),
        "TS oracle: {} {}",
        reason.unwrap_or("check failed"),
        String::from_utf8_lossy(&result.stderr)
    );
    Ok(())
}
