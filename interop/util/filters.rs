use std::pin::pin;
use std::time::Duration;

use anyhow::{Result, ensure};
use moqt::proto::filter::{LocationFilter, RangeFilter};
use moqt::proto::message::{Fetch, SubscribeNamespace, SubscribeRequest, SubscribeTracks};
use moqt::proto::parameter::{FetchParameters, SubscribeParameters, SubscribeTracksParameters};
use moqt::proto::track::{FullTrackName, TrackNamespace};
use moqt::proto::{Error as ProtoError, Version};
use moqt::{Error, MoQTSession};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

use super::{Object, Receiver, RelayServer, fetch_all};

type Passes = Box<dyn Fn(&Object) -> bool + Send>;

/// Range Filters, and which objects they should select, said in another way.
pub struct Filtered {
    pub filters: Vec<RangeFilter>,
    passes: Passes,
}

impl Filtered {
    pub fn new(
        filters: Vec<RangeFilter>,
        passes: impl Fn(&Object) -> bool + Send + 'static,
    ) -> Self {
        Self {
            filters,
            passes: Box::new(passes),
        }
    }

    /// Those that pass.
    pub fn of(&self, objects: &[Object]) -> Vec<Object> {
        let passing = objects.iter().filter(|object| (self.passes)(object));
        passing.cloned().collect()
    }
}

/// A subscriber of ours at our relay, with these filters. When this returns, the relay knows of it,
/// so it may come before the publisher. It takes the track to its end.
pub async fn subscribe_filtered(
    relay: &RelayServer,
    name: FullTrackName,
    filters: Vec<RangeFilter>,
) -> Result<JoinHandle<Result<Vec<Object>>>> {
    let session = relay.connect_with(&[Version::Draft22]).await?;
    let request = SubscribeRequest::new(name).with_params(
        SubscribeParameters::default()
            .with_filter(LocationFilter::NextObject)
            .with_rendezvous_timeout(Duration::from_secs(20))
            .with_range_filters(filters),
    );
    let (is_there, wait) = oneshot::channel();
    let task = tokio::spawn(async move {
        let mut subscribe = pin!(session.subscribe(request));
        // The answer to a later request says that the relay has the first one.
        let any = TrackNamespace::new(["nobody has this"]);
        let answered = tokio::select! {
            biased;
            subscription = &mut subscribe => Some(subscription?),
            namespaces = session.subscribe_namespace(SubscribeNamespace::new(any)) => {
                drop(namespaces?);
                None
            }
        };
        let _ = is_there.send(());
        let subscription = match answered {
            Some(subscription) => subscription,
            None => subscribe.await?,
        };
        Ok(Receiver::new(subscription).rest().await?)
    });
    // If it has failed, the task says why.
    let _ = wait.await;
    Ok(task)
}

/// What a FETCH with these filters brings.
pub async fn fetch_filtered(
    session: &MoQTSession,
    name: FullTrackName,
    range: LocationFilter,
    filters: Vec<RangeFilter>,
) -> Result<Vec<Object>> {
    let request = Fetch::new(name).with_params(
        FetchParameters::default()
            .with_filter(range)
            .with_range_filters(filters),
    );
    fetch_all(&mut session.fetch(request)?).await
}

/// The peer has not said that it takes any, so nothing with a filter goes out.
pub async fn ensure_no_filters_go_to(session: &MoQTSession) -> Result<()> {
    fn check<T>(result: Result<T, Error>) -> Result<()> {
        let error = result.err();
        let is_refused = matches!(error, Some(Error::Api(ProtoError::NotSupported(_))));
        ensure!(is_refused, "{error:?}");
        Ok(())
    }
    ensure!(session.peer_setup().max_filter_ranges.is_none());
    let namespace = TrackNamespace::new(["moq-date"]);
    let name = FullTrackName::new(namespace.clone(), "date");
    let filters = vec![RangeFilter::object_id(0, std::iter::once(1..=2))?];
    let mut subscribe = SubscribeRequest::new(name.clone());
    subscribe.params.range_filters.clone_from(&filters);
    check(session.subscribe(subscribe).await)?;
    let mut fetch = Fetch::new(name);
    fetch.params.range_filters.clone_from(&filters);
    check(session.fetch(fetch))?;
    let tracks = SubscribeTracks::new(namespace)
        .with_params(SubscribeTracksParameters::default().with_range_filters(filters));
    check(session.subscribe_tracks(tracks).await)
}
