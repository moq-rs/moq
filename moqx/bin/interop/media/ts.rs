//! Raw TS on one track. The oracle consumes arrival order separately from bytes.
use super::*;
use std::{cell::Cell, io::Write, path::Path};
use tokio::{sync::watch, time::timeout_at};

const PACKET: usize = 188;
const CHUNK: usize = 32 * PACKET;
const SECOND: Duration = Duration::from_secs(1);

struct Fixture {
    data: Bytes,
    starts: Vec<usize>,
    rate: usize,
}
impl Fixture {
    fn parse(data: Bytes, multiplex: bool) -> Result<Self> {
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
        // The runner encodes CBR at 2 Mbit/s and doubles the packet rate for MPTS.
        let rate = if multiplex { 500000 } else { 250000 };
        Ok(Self { data, starts, rate })
    }
    fn time(&self, offset: usize) -> Duration {
        Duration::from_secs_f64(offset as f64 / self.rate as f64)
    }
    async fn send(
        &self,
        track: &mut TrackPublisher,
        t0: Instant,
        opened: &Cell<u64>,
        range: std::ops::Range<usize>,
        limit: usize,
        enabled: bool,
    ) -> Result<()> {
        let mut forward = enabled || forwarding(track);
        for i in range {
            let start = self.starts[i];
            let end = self
                .starts
                .get(i + 1)
                .copied()
                .unwrap_or(self.data.len())
                .min(limit);
            if start >= end {
                break;
            }
            let at = t0 + self.time(start);
            while Instant::now() < at {
                tokio::select! {
                    r=update(track,&mut forward)=>r?,
                    _=sleep_until(at)=>break,
                }
            }
            opened.set(i as u64);
            let chunks = (start..end).step_by(CHUNK).map(|offset| {
                (
                    t0 + self.time(offset),
                    self.data.slice(offset..end.min(offset + CHUNK)),
                )
            });
            send_group(track, &mut forward, i as u64, chunks).await?;
        }
        Ok(())
    }
}

#[derive(Default)]
struct Record {
    objects: Vec<Object>,
    ends: Vec<String>,
    bytes: usize,
    join: Option<(u64, u64)>,
}
impl Record {
    async fn receive(
        &mut self,
        source: &Source,
        subscriber: &MoQSession,
        mut sub: Option<SubscriptionHandle>,
        restart: bool,
        deadline: Instant,
        ready: watch::Sender<bool>,
    ) -> Result<()> {
        loop {
            if sub.is_none() {
                match timeout_at(deadline, source.subscribe(subscriber, "ts")).await {
                    Ok(Ok(s)) => sub = Some(s),
                    Ok(Err(e)) if restart => {
                        self.ends.push(format!("subscribe: {e}"));
                        ensure!(
                            !subscriber.with(|c, _| c.is_closed())?,
                            "subscriber session lost"
                        );
                        sleep(Duration::from_millis(50)).await;
                        continue;
                    }
                    Ok(Err(e)) => return Err(e),
                    Err(_) => {
                        self.ends.push("subscription deadline".into());
                        break;
                    }
                }
            }
            ready.send_replace(true);
            let mut current = sub.take().unwrap();
            let end = loop {
                match timeout_at(deadline, next(&mut current)).await {
                    Ok(Ok(Some(o))) => {
                        self.bytes += o.data.len();
                        ensure!(
                            self.bytes <= 16 * 1024 * 1024 && self.objects.len() < 100_000,
                            "excess TS data"
                        );
                        self.objects.push(o);
                    }
                    Ok(Ok(None)) => break "end".into(),
                    Ok(Err(e)) => break format!("error: {e}"),
                    Err(_) => break "deadline".into(),
                }
            };
            ready.send_replace(false);
            self.ends.push(end);
            if !restart || self.objects.iter().any(|o| o.group >= 9) || Instant::now() >= deadline {
                break;
            }
        }
        Ok(())
    }
}

pub(super) async fn test(case: Case, run: &mut Run<'_>, source: &Source) -> Result<()> {
    let late = matches!(case, Case::TsLateSubscriber);
    let restart = matches!(case, Case::TsPublisherRestart);
    let multi = matches!(case, Case::TsMultiProgram);
    let (file, args): (&str, &[&str]) = match case {
        Case::TsClockStep => ("fixture-step.ts", &["--expect-step"]),
        Case::TsMultiProgram => ("fixture-mpts.ts", &["--programs", "3"]),
        Case::TsPublisherRestart => ("fixture.ts", &["--restart-at", "8"]),
        Case::TsLateSubscriber => ("fixture.ts", &["--late-join"]),
        _ => ("fixture.ts", &[]),
    };
    run.media.set("media_format", "mpeg-ts");
    run.media
        .set("ts_packaging", "raw 188-byte packets, track ts, subgroup 0");
    let path = source.dir.join(file);
    let fixture = Fixture::parse(fs::read(&path)?.into(), multi)?;
    let mut track = source.publish("ts").await?;
    let subscriber = run.connect("subscriber").await?;
    let mut record = Record::default();
    let opened = Cell::new(0);
    let mut initial = None;
    if !late {
        let subscribe = source.subscribe(&subscriber, "ts");
        tokio::pin!(subscribe);
        let mut forward = forwarding(&track);
        initial = Some(loop {
            tokio::select! {
                r=&mut subscribe=>break r?,
                r=update(&mut track,&mut forward)=>r?,
            }
        });
        // The relay may have enabled the track before SUBSCRIBE_OK.
        ensure!(forward, "track still suppressed after subscription");
    }
    let t0 = Instant::now();
    let mut announcement = None;
    let mut namespaces = Vec::new();
    let mut join_offset = 0;
    let (ready, mut subscribed) = watch::channel(false);
    let receive = async {
        if late {
            sleep_until(t0 + Duration::from_millis(8500)).await;
            join_offset = t0.elapsed().as_millis() as u64;
            let g = opened.get();
            initial = Some(source.subscribe(&subscriber, "ts").await?);
            record.join = Some((g, opened.get()));
        }
        record
            .receive(
                source,
                &subscriber,
                initial,
                restart,
                t0 + SECOND * if restart { 40 } else { 30 },
                ready,
            )
            .await
    };
    let send = async {
        let mut start = 0;
        if restart {
            // Keep the track alive until the connection closes. Dropping it
            // first would send a clean end and test a different failure.
            fixture
                .send(
                    &mut track,
                    t0,
                    &opened,
                    0..fixture.starts.len(),
                    8 * fixture.rate / PACKET * PACKET,
                    true,
                )
                .await?;
            sleep_until(t0 + SECOND * 8).await;
            run.end("publisher").await?;
            sleep_until(t0 + SECOND * 9).await;
            let new = run.connect("publisher_2").await?;
            let at = Instant::now();
            announcement = Some((
                at,
                new.publish_namespace(PublishNamespace::new(source.ns.clone()))
                    .await?,
            ));
            track = new.publish(PublishRequest::new(source.name("ts"))).await?;
            start = fixture
                .starts
                .partition_point(|&offset| offset < 9 * fixture.rate);
            let mut forward = forwarding(&track);
            // A relay can request forwarding before the next downstream
            // SUBSCRIBE_OK. Releasing the RAP then can lose the group head.
            // The recovery clock still starts at PUBLISH_NAMESPACE.
            while !forward || !*subscribed.borrow_and_update() {
                tokio::select! {
                    changed=subscribed.changed()=>changed?,
                    r=update(&mut track,&mut forward)=>r?,
                    req=new.next_request()=>match req?{
                        Some(Request::PublishNamespace(n))=>{namespaces.push(n.accept(PublishNamespaceOk::default())?);}
                        Some(_)=>continue,
                        None=>bail!("restarted publisher session lost"),
                    }
                }
            }
        }
        fixture
            .send(
                &mut track,
                t0,
                &opened,
                start..fixture.starts.len(),
                fixture.data.len(),
                !late,
            )
            .await?;
        sleep_until(t0 + SECOND * 20).await;
        track.publish_done(PublishDone::new(PublishDoneStatusCode::TRACK_ENDED, ""))?;
        Ok::<_, anyhow::Error>(())
    };
    timeout_at(t0 + SECOND * if restart { 40 } else { 30 }, async {
        tokio::try_join!(send, receive)
    })
    .await
    .context("TS delivery deadline")??;
    run.end("subscriber").await?;
    run.end(if restart { "publisher_2" } else { "publisher" })
        .await?;
    let report = &mut run.media;
    report.set("track_end", record.ends.last().cloned());
    report.set("join_offset_ms", join_offset);
    if restart {
        report.set("subscriptions", record.ends.len());
        report.set("subscription_ends", json!(record.ends));
    }
    let mut objects = record.objects;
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
    report.set("bytes_received", record.bytes);
    report.set("objects_received", objects.len());
    report.set(
        "groups_received",
        1 + objects
            .windows(2)
            .filter(|w| w[0].group != w[1].group)
            .count(),
    );
    let checked = oracle(report, &path, &log, &data, args).await;
    if let Some((g, ok)) = record.join {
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
    if let Some((at, _)) = announcement {
        report.set("failed_check", "recovery");
        let recovered = objects
            .iter()
            .filter(|o| o.group >= 9)
            .map(|o| o.at)
            .min()
            .context("no restarted data")?;
        let delay = recovered.duration_since(at);
        report.set("recovery_ms", delay.as_millis() as u64);
        ensure!(delay <= SECOND * 5, "recovery exceeded five seconds");
        report.pass("recovery");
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
