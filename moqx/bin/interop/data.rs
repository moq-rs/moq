//! data-subgroup-basic, revision 2.
use std::collections::HashSet;
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use bytes::Bytes;
use moqt::proto::code::PublishDoneStatusCode;
use moqt::proto::message::{PublishDone, PublishNamespace, SubscribeOk, SubscribeRequest};
use moqt::proto::object::{
    BeginSubgroupOptions, ObjectHeader, ObjectStatus, ReceivedItem, SubgroupIdFormat, TrackItem,
};
use moqt::proto::parameter::{GroupOrder, SubscribeParameters};
use moqt::proto::property;
use moqt::proto::property::{Properties, PropertyValue};
use moqt::proto::track::{FullTrackName, TrackNamespace};
use moqt::{MoQTSession, Request, SubscriptionHandle, TrackPublisher};
use tokio::time::sleep;

use super::{Run, wait_for};

const TUPLE: &str = "moq-test-00/0/0/0/2/4/5/64/32/2/1/1/0/-1/-1/0";
const PHASE: Duration = Duration::from_secs(5);

pub(super) async fn test(run: &mut Run<'_>, prefix: TrackNamespace) -> Result<()> {
    let publisher = run.connect("publisher").await?;
    let request = PublishNamespace::new(prefix.clone());
    let _published = wait_for(
        PHASE,
        "PUBLISH_NAMESPACE response",
        publisher.publish_namespace(request),
    )
    .await??;
    let subscriber = run.connect("subscriber").await?;
    let namespace = prefix.join(&TrackNamespace::new(TUPLE.split('/')));
    let req = SubscribeRequest::new(FullTrackName::new(namespace, "track"))
        .with_params(SubscribeParameters::default().with_group_order(GroupOrder::OldestFirst));
    let subscribe = async { Ok(subscriber.subscribe(req).await?) };
    let ((track, tuple), subscription) =
        wait_for(PHASE, "upstream and downstream SUBSCRIBE", async {
            tokio::try_join!(accept(&publisher, &prefix), subscribe)
        })
        .await??;
    wait_for(
        Duration::from_secs(10),
        "object delivery and PUBLISH_DONE",
        async { tokio::try_join!(send(track, tuple), receive(subscription)) },
    )
    .await??;
    Ok(())
}

async fn accept(
    publisher: &MoQTSession,
    prefix: &TrackNamespace,
) -> Result<(TrackPublisher, TrackNamespace)> {
    let Some(Request::Subscribe(request)) = publisher.next_request().await? else {
        bail!("expected a SUBSCRIBE for the data track")
    };
    let name = &request.full_track_name;
    ensure!(name.track_name == "track", "incorrect track name");
    let tuple = name
        .track_namespace
        .strip_prefix(prefix)
        .context("wrong routing prefix")?;
    // Validate every field before interpreting any peer-provided lengths or loop bounds.
    ensure!(
        tuple == TrackNamespace::new(TUPLE.split('/')),
        "incorrect MoQT Test tuple"
    );
    Ok((request.accept(SubscribeOk::default())?, tuple))
}

async fn send(mut track: TrackPublisher, tuple: TrackNamespace) -> Result<()> {
    let number = |i: usize| -> Result<u64> { Ok(std::str::from_utf8(&tuple.0[i])?.parse()?) };
    let last_group = number(4)?;
    let objects = number(6)?;
    let first = Bytes::from(vec![b't'; number(7)? as usize]);
    let rest = Bytes::from(vec![b't'; number(8)? as usize]);
    let interval = Duration::from_millis(number(9)?);
    for group in 0..=last_group {
        let options = BeginSubgroupOptions::default().with_begins_with_first_object(true);
        let mut stream = track
            .begin_subgroup(group, SubgroupIdFormat::Zero, Some(128), options)
            .await?;
        for id in 0..objects {
            if (group, id) != (0, 0) {
                sleep(interval).await;
            }
            let header = ObjectHeader::new(group, id)
                .with_subgroup(0)
                .with_priority(128);
            let payload = if id == 0 { &first } else { &rest };
            stream.object(header, payload.clone()).await?;
        }
        stream.end_of_subgroup()?;
    }
    // moqt counts the three streams and puts that count in PUBLISH_DONE.
    track.publish_done(PublishDone::new(PublishDoneStatusCode::TRACK_ENDED, ""))?;
    Ok(())
}

async fn receive(mut subscription: SubscriptionHandle) -> Result<()> {
    let ok = subscription
        .subscribe_ok()
        .context("missing SUBSCRIBE_OK")?;
    let mut priority = 128;
    for entry in Properties::new(ok.extensions.clone()) {
        if let (property::DEFAULT_PUBLISHER_PRIORITY, PropertyValue::Integer(value)) = entry? {
            priority = u8::try_from(value)?;
        }
    }
    let mut seen = HashSet::new();
    let mut ended = false;
    // next_object drains the streams counted by PUBLISH_DONE before returning None.
    while let Some(item) = subscription.next_object().await? {
        match item {
            ReceivedItem::Object(obj) => {
                let h = obj.header;
                if h.status != ObjectStatus::Normal {
                    continue;
                }
                let key = (h.group, h.id);
                ensure!(
                    h.group < 3 && h.id < 5 && h.subgroup == Some(0),
                    "unexpected object {h:?}"
                );
                ensure!(
                    h.priority.unwrap_or(priority) == 128,
                    "wrong priority for {key:?}"
                );
                ensure!(seen.insert(key), "duplicate object {key:?}");
                let size = if h.id == 0 { 64 } else { 32 };
                ensure!(
                    obj.payload.len() == size && obj.payload.iter().all(|&b| b == b't'),
                    "corrupt object {key:?}"
                );
            }
            ReceivedItem::Other(TrackItem::PublishDone(done)) => {
                ensure!(
                    done.status_code == PublishDoneStatusCode::TRACK_ENDED,
                    "unexpected PUBLISH_DONE {done:?}"
                );
                ended = true;
            }
            ReceivedItem::Other(
                TrackItem::BeginSubgroup { .. } | TrackItem::EndOfSubgroup { .. },
            ) => {}
            other => bail!("unexpected track item {other:?}"),
        }
    }
    ensure!(ended, "missing PUBLISH_DONE");
    ensure!(seen.len() == 15, "received {} of 15 objects", seen.len());
    Ok(())
}
