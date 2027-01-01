//! The runner's session, subscription and namespace discovery scenarios.
use std::time::Duration;

use anyhow::{Result, bail, ensure};
use clap::ValueEnum;
use moqt::proto::{
    FullTrackName, PublishNamespace, RequestErrorCode, SubscribeNamespace, SubscribeOk,
    SubscribeRequest, TrackNamespace,
};
use moqt::{
    Error, MoQTSession, NamespaceEvent, PublishNamespaceHandle, Request, SubscribeNamespaceHandle,
    TrackPublisher,
};
use tokio::time::sleep;

use super::{
    Run, data,
    media::{self, Profile},
    wait_for,
};
use NamespaceEvent::{Namespace, NamespaceDone};

const RESPONSE: Duration = Duration::from_secs(2);

#[derive(Clone, Copy, ValueEnum)]
pub(super) enum Case {
    SetupOnly,
    AnnounceOnly,
    PublishNamespaceDone,
    SubscribeError,
    RendezvousTimeout,
    AnnounceSubscribe,
    SubscribeBeforeAnnounce,
    SubscribeNamespaceLifecycle,
    PublishNamespaceMultiPublisherRetention,
    DataSubgroupBasic,
    PublishSubscribeMedia,
    CmsfLiveJoin,
    CmsfLateJoinIdleCatalog,
    TsCarriageIntegrity,
    TsLateSubscriber,
    TsClockStep,
    TsMultiProgram,
    TsPublisherRestart,
}

impl Case {
    pub(super) fn profile(self) -> Profile {
        match self {
            Self::PublishSubscribeMedia => Profile::Player,
            Self::CmsfLiveJoin | Self::CmsfLateJoinIdleCatalog => Profile::Cmsf,
            Self::TsCarriageIntegrity
            | Self::TsLateSubscriber
            | Self::TsClockStep
            | Self::TsMultiProgram => Profile::Ts,
            Self::TsPublisherRestart => Profile::Restart,
            _ => Profile::Control,
        }
    }

    pub(super) fn name(self) -> String {
        self.to_possible_value().unwrap().get_name().to_owned()
    }

    pub(super) fn limit(self) -> Duration {
        Duration::from_millis(match self {
            Self::SetupOnly | Self::SubscribeError | Self::RendezvousTimeout => 2000,
            Self::AnnounceSubscribe => 3000,
            Self::SubscribeBeforeAnnounce => 3500,
            Self::SubscribeNamespaceLifecycle => 5000,
            Self::PublishNamespaceMultiPublisherRetention => 8000,
            Self::DataSubgroupBasic => 30000,
            Self::CmsfLiveJoin | Self::PublishSubscribeMedia => 35000,
            Self::CmsfLateJoinIdleCatalog => 115000,
            Self::TsPublisherRestart => 55000,
            Self::TsCarriageIntegrity
            | Self::TsLateSubscriber
            | Self::TsClockStep
            | Self::TsMultiProgram => 45000,
            Self::AnnounceOnly | Self::PublishNamespaceDone => 7000, // Allow SETUP before the two-second request deadline.
        })
    }

    pub(super) async fn run(self, run: &mut Run<'_>) -> Result<()> {
        // The original scenarios specify a fixed namespace. The discovery
        // and data-plane scenarios require a unique prefix per run.
        let prefix = match self {
            Self::SubscribeNamespaceLifecycle
            | Self::PublishNamespaceMultiPublisherRetention
            | Self::DataSubgroupBasic => TrackNamespace::new([
                "moq-test".to_owned(),
                self.name(),
                format!("{:032x}", rand::random::<u128>()),
            ]),
            _ => TrackNamespace::new(["moq-test", "interop"]),
        };
        match self {
            Self::SetupOnly => {
                run.connect("client").await?;
            }
            Self::AnnounceOnly | Self::PublishNamespaceDone => {
                let publisher = run.connect("publisher").await?;
                let handle = announce(&publisher, &prefix).await?;
                if matches!(self, Self::PublishNamespaceDone) {
                    handle.publish_namespace_done();
                }
            }
            Self::SubscribeError | Self::RendezvousTimeout => {
                let subscriber = run.connect("subscriber").await?;
                let rendezvous = matches!(self, Self::RendezvousTimeout);
                let name = if rendezvous {
                    "rendezvous"
                } else {
                    "namespace"
                };
                let mut req = subscription(TrackNamespace::new(["nonexistent", name]));
                if rendezvous {
                    req.params.rendezvous_timeout = Some(Duration::from_millis(500));
                }
                match wait_for(RESPONSE, "REQUEST_ERROR", subscriber.subscribe(req)).await? {
                    Err(Error::Request(e))
                        if !rendezvous || e.error_code == RequestErrorCode::TIMEOUT => {}
                    Err(e) => return Err(e.into()),
                    Ok(_) => bail!("relay accepted a nonexistent track"),
                }
            }
            Self::AnnounceSubscribe => {
                let publisher = run.connect("publisher").await?;
                let _published = announce(&publisher, &prefix).await?;
                let subscriber = run.connect("subscriber").await?;
                let req = subscription(prefix);
                let name = req.full_track_name.clone();
                let _pair = tokio::try_join!(accept(&publisher, &name), async {
                    Ok(wait_for(RESPONSE, "SUBSCRIBE_OK", subscriber.subscribe(req)).await??)
                })?;
            }
            Self::SubscribeBeforeAnnounce => subscribe_first(run, prefix).await?,
            Self::SubscribeNamespaceLifecycle => {
                let mut subscriber = watch(run, "subscriber", &prefix).await?;
                let publisher = run.connect("publisher").await?;
                let published = announce(&publisher, &prefix).await?;
                expect(&mut subscriber, Namespace(prefix.clone())).await?;
                published.publish_namespace_done();
                expect(&mut subscriber, NamespaceDone(prefix)).await?;
            }
            Self::PublishNamespaceMultiPublisherRetention => retention(run, prefix).await?,
            Self::DataSubgroupBasic => data::test(run, prefix).await?,
            // Do not reserve space for the largest media future in every control
            // scenario. Debug builds can overflow the Windows main thread stack.
            case => return Box::pin(media::test(case, run)).await,
        }
        Ok(())
    }
}

fn subscription(namespace: TrackNamespace) -> SubscribeRequest {
    SubscribeRequest::new(FullTrackName::new(namespace, "test-track"))
}

async fn announce(
    session: &MoQTSession,
    namespace: &TrackNamespace,
) -> Result<PublishNamespaceHandle> {
    let request = PublishNamespace::new(namespace.clone());
    Ok(wait_for(
        RESPONSE,
        "PUBLISH_NAMESPACE response",
        session.publish_namespace(request),
    )
    .await??)
}

async fn accept(session: &MoQTSession, name: &FullTrackName) -> Result<TrackPublisher> {
    let Some(Request::Subscribe(request)) =
        wait_for(RESPONSE, "upstream SUBSCRIBE", session.next_request()).await??
    else {
        bail!("expected an upstream SUBSCRIBE")
    };
    ensure!(
        &request.full_track_name == name,
        "upstream SUBSCRIBE changed the track name or namespace"
    );
    Ok(request.accept(SubscribeOk::default())?)
}

async fn subscribe_first(run: &mut Run<'_>, prefix: TrackNamespace) -> Result<()> {
    let subscriber = run.connect("subscriber").await?;
    let req = subscription(prefix.clone());
    let name = req.full_track_name.clone();
    let subscribe = wait_for(
        Duration::from_millis(3500),
        "SUBSCRIBE_OK or REQUEST_ERROR",
        subscriber.subscribe(req),
    );
    tokio::pin!(subscribe);
    // Always run the publisher, even if the relay immediately rejects SUBSCRIBE.
    let publish = async {
        sleep(Duration::from_millis(500)).await;
        let publisher = run.connect("publisher").await?;
        let handle = announce(&publisher, &prefix).await?;
        Ok::<_, anyhow::Error>((publisher, handle))
    };
    tokio::pin!(publish);
    let result = tokio::select! {
        result = &mut subscribe => {
            let _published = publish.await?;
            result
        }
        published = &mut publish => {
            let (publisher, _handle) = published?;
            tokio::select! {
                result = &mut subscribe => result,
                track = accept(&publisher, &name) => {
                    let _track = track?;
                    subscribe.await
                }
            }
        }
    };
    match result? {
        Ok(_) | Err(Error::Request(_)) => Ok(()),
        Err(e) => Err(e.into()),
    }
}

async fn watch(
    run: &mut Run<'_>,
    role: &'static str,
    prefix: &TrackNamespace,
) -> Result<SubscribeNamespaceHandle> {
    let session = run.connect(role).await?;
    let request = SubscribeNamespace::new(prefix.clone());
    Ok(wait_for(
        RESPONSE,
        "SUBSCRIBE_NAMESPACE response",
        session.subscribe_namespace(request),
    )
    .await??)
}

async fn expect(handle: &mut SubscribeNamespaceHandle, event: NamespaceEvent) -> Result<()> {
    let what = match event {
        Namespace(_) => "NAMESPACE",
        NamespaceDone(_) => "NAMESPACE_DONE",
        _ => "namespace event",
    };
    let next = wait_for(RESPONSE, what, handle.next()).await??;
    ensure!(
        next.as_ref() == Some(&event),
        "expected {event:?}, got {next:?}"
    );
    Ok(())
}

async fn retention(run: &mut Run<'_>, prefix: TrackNamespace) -> Result<()> {
    let shared = prefix.join(&TrackNamespace::new(["shared"]));
    let sync = prefix.join(&TrackNamespace::new(["sync"]));
    let mut observer = watch(run, "observer", &prefix).await?;
    let first = run.connect("publisher_1").await?;
    let retained = announce(&first, &shared).await?;
    expect(&mut observer, Namespace(shared.clone())).await?;

    let second = run.connect("publisher_2").await?;
    let duplicate = announce(&second, &shared).await?;
    let barrier = announce(&second, &sync).await?;
    // A relay may repeat the shared announcement for the second publisher.
    loop {
        match wait_for(RESPONSE, "synchronization NAMESPACE", observer.next()).await?? {
            Some(Namespace(n)) if n == shared => continue,
            Some(Namespace(n)) if n == sync => break,
            other => bail!("expected synchronization namespace, got {other:?}"),
        }
    }
    duplicate.publish_namespace_done();
    barrier.publish_namespace_done();
    expect(&mut observer, NamespaceDone(sync)).await?;

    let mut a = watch(run, "subscriber_1", &prefix).await?;
    let mut b = watch(run, "subscriber_2", &prefix).await?;
    expect(&mut a, Namespace(shared.clone())).await?;
    expect(&mut b, Namespace(shared.clone())).await?;
    retained.publish_namespace_done();
    expect(&mut a, NamespaceDone(shared.clone())).await?;
    expect(&mut b, NamespaceDone(shared)).await
}
