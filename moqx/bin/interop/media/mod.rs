//! Media profiles have independent runner time budgets. Keep the control image small.
mod cmsf;
mod ts;

use super::{Case, Run, wait_for};
use anyhow::{Context, Result, bail, ensure};
use bytes::Bytes;
use clap::ValueEnum;
use moqt::proto::Version;
use moqt::proto::filter::LocationFilter;
use moqt::proto::message::{PublishNamespace, PublishRequest, RequestUpdateOk, SubscribeRequest};
use moqt::proto::object::{
    BeginSubgroupOptions, ObjectHeader, ObjectStatus, ReceivedItem, SubgroupIdFormat,
};
use moqt::proto::parameter::{FillParameters, GroupOrder, SubscribeParameters};
use moqt::proto::track::{FullTrackName, TrackNamespace};
use moqt::{MoQTSession, Request, RequestUpdates, SubscriptionHandle, TrackPublisher};
use serde_json::{Value, json};
use std::{collections::BTreeMap, env, fs, path::PathBuf, time::Duration};
use tokio::{
    process::Command,
    time::{Instant, sleep, sleep_until},
};

#[derive(Clone, Copy, PartialEq, Eq, ValueEnum)]
pub(super) enum Profile {
    Control,
    Cmsf,
    Ts,
    Player,
}

#[derive(Default)]
pub(super) struct Report {
    pub(super) fields: BTreeMap<String, Value>,
    checks: Vec<String>,
}
impl Report {
    fn set(&mut self, key: &str, value: impl Into<Value>) {
        self.fields.insert(key.into(), value.into());
    }
    fn pass(&mut self, name: &str) {
        self.checks
            .push(format!("ok {} - {name}", self.checks.len() + 1));
    }
    pub(super) fn print(&self, name: &str, outcome: &Result<()>) {
        if self.fields.is_empty() {
            return;
        }
        let failed = outcome.is_err() && !self.checks.iter().any(|s| s.starts_with("not ok"));
        let count = self.checks.len() + usize::from(failed);
        println!("# Subtest: {name}\n    1..{count}");
        for point in &self.checks {
            println!("    {point}");
        }
        if failed {
            println!(
                "    not ok {count} - {}",
                self.fields
                    .get("failed_check")
                    .and_then(Value::as_str)
                    .unwrap_or("delivery")
            );
        }
    }
}

impl Run<'_> {
    async fn end(&mut self, role: &str) -> Result<()> {
        let attempt = self
            .sessions
            .iter_mut()
            .find(|s| s.role == role)
            .context("missing session")?;
        let session = attempt.session.as_ref().context("missing SETUP")?;
        ensure!(!session.is_closed(), "{role} closed early");
        session.close().await;
        attempt.finished = true;
        Ok(())
    }
}

pub(super) async fn test(case: Case, run: &mut Run<'_>) -> Result<()> {
    let id =
        env::var("MEDIA_RUN_ID").unwrap_or_else(|_| format!("{:032x}", rand::random::<u128>()));
    ensure!(
        id.len() == 32 && id.bytes().all(|b| matches!(b,b'0'..=b'9' | b'a'..=b'f')),
        "MEDIA_RUN_ID must contain 32 lowercase hex digits"
    );
    run.media.set("run_id", id.clone());
    let dir =
        PathBuf::from(env::var_os("MEDIA_FIXTURE_DIR").unwrap_or_else(|| "/app/fixture".into()));
    if case.profile() == Profile::Player {
        return player(run, &id).await;
    }
    let ns = TrackNamespace::new(["moq-test".to_owned(), case.name(), id]);
    let publisher = run.connect("publisher").await?;
    let _announcement = wait_for(
        Duration::from_secs(5),
        "PUBLISH_NAMESPACE",
        publisher.publish_namespace(PublishNamespace::new(ns.clone())),
    )
    .await??;
    let source = Source { publisher, ns, dir };
    if case.profile() == Profile::Cmsf {
        Box::pin(cmsf::test(case, run, &source)).await
    } else {
        Box::pin(ts::test(case, run, &source)).await
    }
}

// This proposal specifically requires the runner's moqxr publisher and moqy player.
// Leave process supervision and the clean-exit/frame-count oracle to that adapter.
async fn player(run: &mut Run<'_>, id: &str) -> Result<()> {
    ensure!(
        run.args.draft.contains(&Version::Draft22),
        "player requires draft 22"
    );
    let mut url = run.args.relay.uri.to_string();
    if run.args.relay.is_web_transport {
        url = url.replacen("moqt://", "https://", 1);
    }
    let result = Command::new("python3")
        .arg(env::var_os("MOQXR_ADAPTER").unwrap_or_else(|| "/app/client.py".into()))
        .args(["--test", "publish-subscribe-media", "--verbose"])
        .env("SSL_CERT_FILE", &run.args.ca)
        .env("MOQ_MEDIA_NAMESPACE", format!("moq-test/interop/{id}"))
        .env("RELAY_URL", url)
        .env("MOQ_CLIENT_VERSION", "draft-22")
        .env(
            "TLS_DISABLE_VERIFY",
            if run.args.tls_disable_verify {
                "1"
            } else {
                "0"
            },
        )
        .kill_on_drop(true)
        .output()
        .await?;
    let tap = String::from_utf8_lossy(&result.stdout);
    // Only expose the numeric result. The adapter echoes the full relay URL.
    let frames = tap.lines().find_map(|line| {
        let (_, counts) = line.split_once("displayed ")?;
        counts
            .split_once(" frames, decoded ")?
            .0
            .parse::<u64>()
            .ok()
    });
    run.media.set("decoded_frames", frames);
    run.media.set("failed_check", "decode");
    ensure!(
        result.status.success()
            && frames.is_some_and(|n| n >= 2)
            && tap.lines().any(|l| l == "ok 1 - publish-subscribe-media"),
        "moqxr/moqy did not confirm clean playback of two frames ({})",
        result.status
    );
    run.media.fields.remove("failed_check");
    run.media.pass("decode");
    Ok(())
}

struct Source {
    publisher: MoQTSession,
    ns: TrackNamespace,
    dir: PathBuf,
}
impl Source {
    fn name(&self, name: &'static str) -> FullTrackName {
        FullTrackName::new(self.ns.clone(), name)
    }
    async fn publish(&self, name: &'static str) -> Result<Output> {
        let request = PublishRequest::new(self.name(name));
        Output::new(self.publisher.publish(request).await?)
    }
    async fn subscribe(&self, s: &MoQTSession, name: &'static str) -> Result<SubscriptionHandle> {
        let mut req = SubscribeRequest::new(self.name(name))
            .with_params(SubscribeParameters::default().with_group_order(GroupOrder::OldestFirst));
        if name == "catalog" && s.version() == Version::Draft22 {
            let fill = FillParameters::default().with_filter(LocationFilter::RelativeStart(1));
            req.params.fill = Some(fill);
        }
        Ok(s.subscribe(req).await?)
    }
}

struct Object {
    group: u64,
    id: u64,
    data: Bytes,
    at: Instant,
}
async fn next(sub: &mut SubscriptionHandle) -> Result<Option<Object>> {
    while let Some(item) = sub.next_object().await? {
        match item {
            ReceivedItem::Object(o) if o.header.status == ObjectStatus::Normal => {
                ensure!(o.header.subgroup == Some(0), "unexpected subgroup");
                return Ok(Some(Object {
                    group: o.header.group,
                    id: o.header.id,
                    data: o.payload,
                    at: Instant::now(),
                }));
            }
            ReceivedItem::TooLarge { .. } => bail!("oversized object"),
            _ => {}
        }
    }
    Ok(None)
}

fn header(group: u64, id: u64) -> ObjectHeader {
    ObjectHeader::new(group, id)
        .with_subgroup(0)
        .with_priority(128)
}

// A track that the relay can turn on and off.
struct Output {
    track: TrackPublisher,
    updates: RequestUpdates,
    forward: bool,
}
impl Output {
    fn new(mut track: TrackPublisher) -> Result<Self> {
        let ok = track.publish_ok();
        Ok(Self {
            forward: ok.and_then(|ok| ok.params.forward).unwrap_or(true),
            updates: track.take_updates()?,
            track,
        })
    }

    async fn update(&mut self) -> Result<()> {
        let request = self.updates.next().await?;
        let request = request.context("publisher track ended")?;
        self.forward = request.params.forward.unwrap_or(self.forward);
        request.accept(RequestUpdateOk::default())?;
        Ok(())
    }

    // Each group owns a stream. A pushed track may start with Forward=0, then
    // become wanted halfway through a group. Never send a suppressed prefix.
    async fn send_group(
        &mut self,
        group: u64,
        objects: impl Iterator<Item = (Instant, Bytes)>,
    ) -> Result<()> {
        let mut stream = None;
        for (i, (at, payload)) in objects.enumerate() {
            loop {
                tokio::select! {
                    r=self.update()=>r?,
                    _=sleep_until(at)=>break,
                }
            }
            if !self.forward {
                continue;
            }
            if stream.is_none() {
                let opts = BeginSubgroupOptions::default().with_begins_with_first_object(i == 0);
                stream = Some(
                    self.track
                        .begin_subgroup(group, SubgroupIdFormat::Zero, Some(128), opts)
                        .await?,
                );
            }
            stream
                .as_mut()
                .unwrap()
                .object(header(group, i as u64), payload)
                .await?;
        }
        if let Some(stream) = stream {
            stream.end_of_subgroup()?;
        }
        Ok(())
    }
}
