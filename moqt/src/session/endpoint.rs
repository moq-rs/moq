//! The methods of a session in the mode `Endpoint`. Each request returns a handle.

use std::time::Instant;

use moqp::{
    Command, ControlMessage, Event, Fetch, PublishNamespace, PublishRequest, RequestId,
    ResetStreamErrorCode, SubscribeNamespace, SubscribeRequest, SubscribeTracks, TrackStatus,
    TrackStatusOk,
};

use super::state::Handle;
use super::{
    FetchHandle, MoQTSession, PublishNamespaceHandle, Request, SubscribeNamespaceHandle,
    SubscribeTracksHandle, SubscriptionHandle, TrackPublisher, subscription_handle,
};
use crate::Error;
use crate::mode::Endpoint;

impl Clone for MoQTSession<Endpoint> {
    fn clone(&self) -> Self {
        self.handle.handles(|handles, _| handles.add_session());
        Self {
            handle: self.handle.clone(),
            setup: self.setup.clone(),
            version: self.version,
            mode: self.mode,
        }
    }
}

/// A session with a handle for each request.
impl MoQTSession<Endpoint> {
    /// Asks for the objects of a track, and waits until the publisher has accepted.
    ///
    /// # Errors
    ///
    /// [`Error::Request`] if the publisher refuses.
    pub async fn subscribe(&self, request: SubscribeRequest) -> Result<SubscriptionHandle, Error> {
        let message = ControlMessage::Subscribe(request);
        let request_id = self
            .handle
            .handles(|handles, core| handles.request(core, message))?;
        let mut subscription = SubscriptionHandle::new(self.handle.clone(), request_id);
        subscription.wait_for_ok().await?;
        Ok(subscription)
    }

    /// Offers a track, and waits until the subscriber has accepted.
    ///
    /// # Errors
    ///
    /// [`Error::Request`] if the subscriber refuses.
    pub async fn publish(&self, request: PublishRequest) -> Result<TrackPublisher, Error> {
        let message = ControlMessage::Publish(request);
        let request_id = self
            .handle
            .handles(|handles, core| handles.request(core, message))?;
        let mut publisher = TrackPublisher::new(self.handle.clone(), request_id);
        publisher.wait_for_ok().await?;
        Ok(publisher)
    }

    /// Asks for objects that are already published.
    ///
    /// This does not wait for the publisher: [`FetchHandle::fetch_ok`] does, and
    /// [`FetchHandle::next`] returns the objects.
    ///
    /// To get the objects from before a new subscription, set
    /// [`fill`](moqp::SubscribeParameters::fill) in the parameters of
    /// [`subscribe`](Self::subscribe) instead. That leaves no gap between the past and the present.
    pub fn fetch(&self, fetch: Fetch) -> Result<FetchHandle, Error> {
        let message = ControlMessage::Fetch(fetch);
        let request_id = self
            .handle
            .handles(|handles, core| handles.request(core, message))?;
        Ok(FetchHandle::new(self.handle.clone(), request_id))
    }

    /// Asks what the publisher knows of a track, without subscribing.
    ///
    /// # Errors
    ///
    /// [`Error::Request`] if the publisher refuses, for example because it does not have the track.
    pub async fn track_status(&self, track_status: TrackStatus) -> Result<TrackStatusOk, Error> {
        struct Waiting<'a>(&'a Handle, RequestId);
        impl Drop for Waiting<'_> {
            fn drop(&mut self) {
                let request_id = self.1;
                let code = Some(ResetStreamErrorCode::CANCELLED);
                let cancel = Command::Cancel { request_id, code };
                self.0
                    .handles(|handles, core| handles.drop_track(core, request_id, Some(cancel)));
            }
        }
        let message = ControlMessage::TrackStatus(track_status);
        let request_id = self
            .handle
            .handles(|handles, core| handles.request(core, message))?;
        let _waiting = Waiting(&self.handle, request_id);
        match subscription_handle::answer(&self.handle, request_id).await? {
            ControlMessage::TrackStatusOk(ok) => Ok(ok),
            _ => Ok(TrackStatusOk::default()), // The core gives no other answer.
        }
    }

    /// Tells the peer that we have tracks in a namespace, and waits until it has accepted.
    ///
    /// # Errors
    ///
    /// [`Error::Request`] if the peer refuses.
    pub async fn publish_namespace(
        &self,
        publish_namespace: PublishNamespace,
    ) -> Result<PublishNamespaceHandle, Error> {
        let message = ControlMessage::PublishNamespace(publish_namespace);
        let request_id = self
            .handle
            .handles(|handles, core| handles.request(core, message))?;
        let mut namespace = PublishNamespaceHandle::new(self.handle.clone(), request_id);
        namespace.wait_for_ok().await?;
        Ok(namespace)
    }

    /// Asks which namespaces there are below a prefix, now and later, and waits until the publisher
    /// has accepted.
    ///
    /// The prefix must not overlap with that of another such request that is open.
    ///
    /// # Errors
    ///
    /// [`Error::Request`] if the publisher refuses.
    pub async fn subscribe_namespace(
        &self,
        subscribe_namespace: SubscribeNamespace,
    ) -> Result<SubscribeNamespaceHandle, Error> {
        let message = ControlMessage::SubscribeNamespace(subscribe_namespace);
        let request_id = self
            .handle
            .handles(|handles, core| handles.request(core, message))?;
        let mut subscription = SubscribeNamespaceHandle::new(self.handle.clone(), request_id);
        subscription.wait_for_ok().await?;
        Ok(subscription)
    }

    /// Asks for every track below a prefix, now and later, and waits until the publisher has
    /// accepted.
    ///
    /// Each track comes as a [`Request::Publish`] out of [`next_request`](Self::next_request),
    /// maybe even before this returns. The prefix must not overlap with that of another such
    /// request that is open.
    ///
    /// # Errors
    ///
    /// [`Error::Request`] if the publisher refuses.
    pub async fn subscribe_tracks(
        &self,
        subscribe_tracks: SubscribeTracks,
    ) -> Result<SubscribeTracksHandle, Error> {
        let message = ControlMessage::SubscribeTracks(subscribe_tracks);
        let request_id = self
            .handle
            .handles(|handles, core| handles.request(core, message))?;
        let mut subscription = SubscribeTracksHandle::new(self.handle.clone(), request_id);
        subscription.wait_for_ok().await?;
        Ok(subscription)
    }

    /// Waits for the next request of the peer. Returns `None` when the session has ended without an
    /// error.
    ///
    /// An application that serves nothing need not call this. The requests then wait without an
    /// answer.
    pub async fn next_request(&self) -> Result<Option<Request>, Error> {
        loop {
            let next = self
                .handle
                .wait(&self.handle.signals.request_received, |state| {
                    let (handles, core) = state.handles();
                    handles.poll_request(core)
                })
                .await?;
            let Some((request_id, message)) = next else {
                return Ok(None);
            };
            if let Some(request) = Request::new(&self.handle, request_id, message) {
                return Ok(Some(request));
            }
        }
    }

    /// Waits for the next event that concerns the whole session. Returns `None` when the session
    /// has ended without an error.
    ///
    /// These are [`Event::Goaway`] and the optional events that [`Config::settings`](crate::Config::settings)
    /// turns on.
    ///
    /// Two messages about a single request come here as well, so that whoever reads a track does
    /// not have to stop for them. They are an [`Event::Control`] with the `request_id` of the
    /// handle:
    ///
    /// - `PublishStateNotify`: a publisher has changed our subscription.
    /// - `Goaway`: we should make this request again somewhere else, and drop the handle.
    ///
    /// Nobody has to call this. If too many optional events wait, the oldest ones are thrown away,
    /// and [`Event::Lost`] counts them.
    pub async fn next_event(&self) -> Result<Option<Event>, Error> {
        self.handle
            .wait(&self.handle.signals.event_received, |state| {
                let (handles, core) = state.handles();
                handles.poll_event(core)
            })
            .await
    }

    /// Does something with the session of the core, at the time that it gets as well. It
    /// is for what has no method here.
    ///
    /// A request that is made there needs a `RequestId::Local` below 2^63, and its events
    /// come from `next_event`. Its data has nowhere to go, so a subscription that is made
    /// there is cancelled when the first data comes. Do not poll the core: what comes out
    /// then is missing here. Nothing else happens in this session meanwhile, so do not
    /// wait in there, and do not use a handle of this session.
    pub fn with<T>(
        &self,
        action: impl FnOnce(&mut moqp::MoQSession, Instant) -> T,
    ) -> Result<T, Error> {
        self.handle
            .with(|state| state.call(|core, now| Ok(action(core, now))))
    }
}
