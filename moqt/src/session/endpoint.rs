//! The methods of a session in the mode `Endpoint`. Each request returns a handle.

use moqp::code::ResetStreamErrorCode;
use moqp::message::{
    ControlMessage, Fetch, PublishNamespace, PublishRequest, SubscribeNamespace, SubscribeRequest,
    SubscribeTracks, TrackStatus, TrackStatusOk,
};
use moqp::{Command, Event, RequestId};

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
    /// [`fill`](moqp::parameter::SubscribeParameters::fill) in the parameters of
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
    /// What the peer says about a single request comes out of the method `take_notices` of its
    /// handle, for example [`SubscriptionHandle::take_notices`].
    ///
    /// # If nobody reads
    ///
    /// Nobody has to call this, and the session works without it.
    ///
    /// - [`Event::Goaway`] always waits for its reader. There is at most one.
    /// - Of the optional events, 1,024 or 1 MiB can wait. If there are more, the oldest ones are
    ///   thrown away, and the next event is [`Event::Lost`] with their number.
    ///
    /// Requests, updates, answers and objects are never among them: they do not come from here.
    ///
    /// # After [`Event::Lost`]
    ///
    /// The session itself has lost nothing. But whatever the application adds up from these events
    /// is no longer right:
    ///
    /// - Totals from [`Event::PublisherStats`] and [`Event::SubscriberStats`] are too low. Begin a new
    ///   period, or mark this one as incomplete.
    /// - An [`Event::Delivered`] may never come, so do not wait for a single one.
    /// - A log of [`Event::Frame`] has a hole.
    /// - [`Event::Buffered`] says how it is now, so the next one is as good as ever.
    ///
    /// If this happens again and again, read in a task of its own, or turn off the events that are not
    /// needed.
    pub async fn next_event(&self) -> Result<Option<Event>, Error> {
        self.handle
            .wait(&self.handle.signals.event_received, |state| {
                let (handles, core) = state.handles();
                handles.poll_event(core)
            })
            .await
    }
}
