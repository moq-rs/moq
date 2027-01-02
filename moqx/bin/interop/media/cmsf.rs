//! Use the runner's manifest both for pacing and as an independent hash oracle.
use super::*;
use moqt::proto::Version;
use moqt::proto::filter::LocationFilter;
use moqt::proto::message::{Fetch, FetchOk, SubscribeOk};
use moqt::proto::object::ReceivedItem;
use moqt::proto::parameter::FetchParameters;
use moqt::proto::track::AbsoluteLocation;
use serde::Deserialize;
use sha2::{Digest, Sha256};

#[derive(Deserialize)]
struct Manifest {
    tracks: BTreeMap<String, Track>,
}
#[derive(Deserialize)]
struct Track {
    timescale: u64,
    init: Init,
    groups: Vec<Group>,
}
#[derive(Deserialize)]
struct Init {
    bytes: usize,
}
#[derive(Deserialize)]
struct Group {
    group: u64,
    objects: Vec<Fragment>,
}
#[derive(Deserialize)]
struct Fragment {
    object: u64,
    offset: usize,
    bytes: usize,
    tfdt: u64,
    samples: u64,
    sha256: String,
}

struct Media<'a> {
    spec: &'a Track,
    file: Bytes,
    output: Output,
}
impl<'a> Media<'a> {
    async fn open(source: &Source, name: &'static str, spec: &'a Track) -> Result<Self> {
        let file = Bytes::from(fs::read(source.dir.join(format!("{name}.mp4")))?);
        ensure!(
            spec.timescale > 0 && spec.groups.len() == 10 && spec.init.bytes <= file.len(),
            "bad CMSF track"
        );
        for (g, group) in spec.groups.iter().enumerate() {
            ensure!(
                group.group == g as u64 && !group.objects.is_empty(),
                "bad manifest group"
            );
            for (i, f) in group.objects.iter().enumerate() {
                ensure!(
                    f.object == i as u64 && f.offset.saturating_add(f.bytes) <= file.len(),
                    "bad manifest fragment"
                );
            }
        }
        let output = source.publish(name).await?;
        Ok(Self { spec, file, output })
    }
    async fn send(&mut self, t0: Instant, range: std::ops::Range<usize>) -> Result<()> {
        for g in &self.spec.groups[range] {
            let objects = g.objects.iter().map(|f| {
                (
                    t0 + Duration::from_secs_f64(f.tfdt as f64 / self.spec.timescale as f64),
                    self.file.slice(f.offset..f.offset + f.bytes),
                )
            });
            self.output.send_group(g.group, objects).await?;
        }
        Ok(())
    }
}

// One immutable snapshot. Serve it only on upstream demand, including a
// fresh subscription or FETCH following relay cache eviction.
async fn serve(source: &Source, catalog: Bytes) -> Result<()> {
    let mut held = Vec::new();
    let name = source.name("catalog");
    while let Some(req) = source.publisher.next_request().await? {
        match req {
            Request::Subscribe(r) if r.full_track_name == name => {
                let mut output = Output::new(r.accept(SubscribeOk::default())?)?;
                let object = (Instant::now(), catalog.clone());
                output.send_group(0, std::iter::once(object)).await?;
                held.push(output);
            }
            Request::Fetch(r) if r.full_track_name == name => {
                let mut fetch = r.accept(FetchOk::new(AbsoluteLocation::new(0, 0), false))?;
                let mut stream = fetch.begin_fetch().await?;
                stream.object(header(0, 0), catalog.clone()).await?;
                stream.end_of_fetch()?;
            }
            _ => bail!("unexpected upstream request"),
        }
    }
    bail!("publisher ended while serving catalog")
}

async fn viewer(
    run: &mut Run<'_>,
    source: &Source,
    role: &'static str,
    catalog: &Value,
) -> Result<(MoQTSession, SubscriptionHandle)> {
    run.media.set("failed_check", "catalog");
    log::debug!("connecting {role}");
    let session = run.connect(role).await?;
    let start = Instant::now();
    let sub = wait_for(Duration::from_secs(5), &format!("{role} catalog"), async {
        let mut sub = source.subscribe(&session, "catalog").await?;
        let (h, data) = if session.version() == Version::Draft18
            && sub.subscribe_ok().is_some_and(|ok| ok.largest.is_some())
        {
            let req = Fetch::new(source.name("catalog")).with_params(
                FetchParameters::default().with_filter(LocationFilter::AbsoluteRange {
                    start: AbsoluteLocation::new(0, 0),
                    end: AbsoluteLocation::new(0, 0),
                }),
            );
            let mut fetch = session.fetch(req)?;
            loop {
                if let ReceivedItem::Object(o) =
                    fetch.next_object().await?.context("empty catalog FETCH")?
                {
                    break (o.header, o.payload);
                }
            }
        } else {
            let o = next(&mut sub).await?.context("empty catalog")?;
            (header(o.group, o.id), o.data)
        };
        let parsed: Value = serde_json::from_slice(&data)?;
        ensure!(
            h.group == 0 && h.id == 0 && parsed == *catalog,
            "{role} catalog mismatch"
        );
        for name in ["video", "audio"] {
            ensure!(
                parsed["tracks"]
                    .as_array()
                    .context("catalog tracks")?
                    .iter()
                    .any(|t| t["name"] == name),
                "missing {name}"
            );
        }
        Ok::<_, anyhow::Error>(sub)
    })
    .await??;
    log::debug!("catalog {role}");
    let key = if role == "subscriber" {
        "catalog_ms".into()
    } else {
        format!("catalog_ms_{role}")
    };
    run.media.set(&key, start.elapsed().as_millis() as u64);
    run.media.fields.remove("failed_check");
    Ok((session, sub))
}

async fn collect(mut sub: SubscriptionHandle, spec: &Track) -> Result<Vec<Object>> {
    let mut objects = Vec::new();
    let mut last = 0;
    let max: usize = spec.groups.iter().map(|g| g.objects.len()).sum();
    while let Some(o) = next(&mut sub).await? {
        if o.group == 9 {
            last += 1;
        }
        ensure!(
            objects.len() < max && o.data.len() <= 1024 * 1024,
            "excess media"
        );
        objects.push(o);
        if last == spec.groups[9].objects.len() {
            break;
        }
    }
    Ok(objects)
}

pub(super) async fn test(case: Case, run: &mut Run<'_>, source: &Source) -> Result<()> {
    run.media.set("media_format", "cmsf");
    let manifest: Manifest = serde_json::from_slice(&fs::read(source.dir.join("manifest.json"))?)?;
    let bytes = Bytes::from(fs::read(source.dir.join("catalog.json"))?);
    let catalog = serde_json::from_slice(&bytes)?;
    let idle = matches!(case, Case::CmsfLateJoinIdleCatalog);
    let mut video = Media::open(
        source,
        "video",
        manifest.tracks.get("video").context("video")?,
    )
    .await?;
    let mut audio = Media::open(
        source,
        "audio",
        manifest.tracks.get("audio").context("audio")?,
    )
    .await?;
    let timeline = async {
        let t0 = Instant::now();
        let mut keeper = None;
        if idle {
            tokio::try_join!(video.send(t0, 0..1), audio.send(t0, 0..1))?;
            let _first = viewer(run, source, "subscriber_1", &catalog).await?;
            run.end("subscriber_1").await?;
            let (second, mut subscription) = viewer(run, source, "subscriber_2", &catalog).await?;
            let secs = env::var("MEDIA_IDLE_SECS")
                .unwrap_or_else(|_| "70".into())
                .parse::<u64>()?;
            let start = Instant::now();
            tokio::select! {
                _=sleep(Duration::from_secs(secs))=>{},
                result=next(&mut subscription)=>bail!("catalog interrupted after {:?} idle: {:?}",start.elapsed(),result.err()),
            }
            run.media.set("idle_ms", start.elapsed().as_millis() as u64);
            keeper = Some((second, subscription));
        }
        let role = if idle { "subscriber_3" } else { "subscriber" };
        let subscribe = async {
            if !idle {
                sleep_until(t0 + Duration::from_millis(1500)).await;
            }
            let (session, sub) = viewer(run, source, role, &catalog).await?;
            run.media.pass("catalog");
            let (v, a) = tokio::try_join!(
                source.subscribe(&session, "video"),
                source.subscribe(&session, "audio")
            )?;
            run.media
                .set("join_offset_ms", t0.elapsed().as_millis() as u64);
            Ok::<_, anyhow::Error>((sub, v, a))
        };
        let vs = video.spec;
        let aus = audio.spec;
        let receive = |v, a| async move { tokio::try_join!(collect(v, vs), collect(a, aus)) };
        let objects = if idle {
            tokio::pin!(subscribe);
            let (_sub, v, a) = loop {
                tokio::select! {
                    result=&mut subscribe=>break result?,
                    r=video.output.update()=>r?,
                    r=audio.output.update()=>r?,
                }
            };
            let resume = Instant::now();
            let (_, _, objects) = wait_for(Duration::from_secs(20), "resumed media", async {
                tokio::try_join!(
                    video.send(resume, 1..10),
                    audio.send(resume, 1..10),
                    receive(v, a)
                )
            })
            .await??;
            objects
        } else {
            let (_, _, objects) = wait_for(Duration::from_secs(20), "live media", async {
                tokio::try_join!(video.send(t0, 0..10), audio.send(t0, 0..10), async {
                    let (_sub, v, a) = subscribe.await?;
                    receive(v, a).await
                })
            })
            .await??;
            objects
        };
        run.end(role).await?;
        if keeper.is_some() {
            run.end("subscriber_2").await?;
        }
        Ok::<_, anyhow::Error>(objects)
    };
    let (v, a) = tokio::select! {
        r=serve(source,bytes)=>{r?;bail!("catalog service stopped")},
        r=timeline=>r?,
    };
    run.end("publisher").await?;
    verify(
        &mut run.media,
        [("video", &video, &v), ("audio", &audio, &a)],
        idle,
    )
    .await
}

async fn verify(
    report: &mut Report,
    tracks: [(&str, &Media<'_>, &[Object]); 2],
    idle: bool,
) -> Result<()> {
    let mut stats = json!({});
    let mut groups = 0;
    let mut bytes = 0;
    let mut count = 0;
    let mut first = Instant::now();
    let mut last = None;
    let mut lowest = 9;
    let dir = tempfile::tempdir()?;
    for (name, m, objects) in tracks {
        report.set("failed_check", "byte-identical");
        let mut by_group: BTreeMap<u64, Vec<&Object>> = BTreeMap::new();
        let mut opened = Vec::new();
        let mut size = 0;
        for o in objects {
            let g = o.group;
            let id = o.id;
            let expected = m
                .spec
                .groups
                .get(g as usize)
                .and_then(|g| g.objects.get(id as usize));
            if !expected.is_some_and(|f| format!("{:x}", Sha256::digest(&o.data)) == f.sha256) {
                report.set(
                    "first_mismatch",
                    format!("{name}/{g}/{id} unexpected payload or location"),
                );
                bail!("{name}/{g}/{id} differs from manifest")
            }
            let group = by_group.entry(g).or_default();
            if group.is_empty() {
                opened.push(g);
            }
            group.push(o);
            size += o.data.len();
            first = first.min(o.at);
            last = Some(last.unwrap_or(o.at).max(o.at));
        }
        report.set("failed_check", "ordering");
        let (&start, head) = by_group.first_key_value().context("no media received")?;
        lowest = lowest.min(start);
        ensure!(
            opened
                .iter()
                .copied()
                .filter(|g| *g != start)
                .eq(start + 1..=9),
            "out of order or missing {name} groups: {opened:?}"
        );
        ensure!(!idle || start <= 1, "missing resumed {name} groups");
        let mut file = m.file[..m.spec.init.bytes].to_vec();
        let mut frames = 0;
        let mut complete = 0;
        for (&g, objects) in &by_group {
            let spec = &m.spec.groups[g as usize].objects;
            let offset = objects[0].id;
            ensure!(
                offset == 0 || (g == start && g < 9 && (!idle || g == 0)),
                "incomplete {name} group {g}"
            );
            ensure!(
                objects.iter().map(|o| o.id).eq(offset..spec.len() as u64),
                "gap or duplicate in {name} group {g}"
            );
            if offset == 0 {
                complete += 1;
                for o in objects {
                    file.extend_from_slice(&o.data);
                    frames += spec[o.id as usize].samples;
                }
            }
        }
        report.set("failed_check", "decode");
        let path = dir.path().join(format!("{name}.mp4"));
        fs::write(&path, file)?;
        let out = Command::new("ffprobe")
            .args([
                "-v",
                "error",
                "-count_frames",
                "-show_entries",
                "stream=nb_read_frames",
                "-of",
                "csv=p=0",
            ])
            .arg(path)
            .kill_on_drop(true)
            .output()
            .await?;
        let decoded = std::str::from_utf8(&out.stdout)?.trim();
        ensure!(
            out.status.success() && out.stderr.is_empty() && decoded == frames.to_string(),
            "{name} decoded {decoded} of {frames} frames: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        stats[name] = json!({"groups":by_group.len(),"objects":objects.len(),"bytes":size,"first_group":start,"first_object":head[0].id,"last_group":9,"complete_groups":complete,"decoded_frames":frames,"expected_frames":frames});
        groups += by_group.len();
        bytes += size;
        count += objects.len();
    }
    report.set("tracks", stats);
    report.set("groups_received", groups);
    report.set("bytes_received", bytes);
    report.set("objects_received", count);
    report.set("first_group", lowest);
    report.set("last_group", 9);
    for name in ["byte-identical", "ordering", "decode"] {
        report.pass(name);
    }
    if !idle {
        let span = last.context("no objects")?.duration_since(first);
        report.set("media_span_ms", span.as_millis() as u64);
        report.set("failed_check", "live");
        ensure!(
            span >= Duration::from_secs(3),
            "media span below three seconds"
        );
        report.pass("live");
    }
    report.fields.remove("failed_check");
    Ok(())
}
