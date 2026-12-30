use moqp::{
    ControlMessage, FullTrackName, Goaway, PublishBlocked, RequestId, RequestUpdate,
    RequestUpdateOk, RequestUpdateParameters, ResetStreamErrorCode, SubscribeTracksOk,
};

use super::IncomingRequest;
use super::namespace_request::NamespaceRequest;
use super::reports::Report;
use super::state::Handle;
use crate::Error;

/// A request for every track in some namespaces. The tracks come from `MoQSession::next_request`,
/// and are requests of their own.
///
/// If it is dropped, the request is cancelled. The tracks that have come go on.
#[derive(Debug)]
#[must_use = "a request that is dropped is cancelled"]
pub struct SubscribeTracksHandle {
    request: NamespaceRequest,
    subscribe_tracks_ok: SubscribeTracksOk,
}

impl SubscribeTracksHandle {
    pub(super) fn new(handle: Handle, request_id: RequestId) -> Self {
        Self {
            request: NamespaceRequest::ours(handle, request_id),
            subscribe_tracks_ok: SubscribeTracksOk::default(),
        }
    }

    pub(super) async fn wait_for_ok(&mut self) -> Result<(), Error> {
        // The core gives no other answer.
        if let ControlMessage::SubscribeTracksOk(ok) = self.request.wait_for_ok().await? {
            self.subscribe_tracks_ok = ok;
        }
        Ok(())
    }

    pub fn subscribe_tracks_ok(&self) -> &SubscribeTracksOk {
        &self.subscribe_tracks_ok
    }

    /// As in the events of `MoQSession::next_event`.
    pub fn request_id(&self) -> RequestId {
        self.request.request_id
    }

    /// The next track that the publisher will not offer, although it matches. `subscribe` may
    /// still get it. `None`: the publisher offers no more tracks.
    ///
    /// Nobody has to call this. If too many of them wait, the oldest ones go.
    pub async fn next_blocked(&mut self) -> Result<Option<FullTrackName>, Error> {
        loop {
            return Ok(match self.request.next_report().await? {
                Some(Report::PublishBlocked(full_track_name)) => Some(full_track_name),
                Some(_) => continue, // The core lets none through.
                None => None,
            });
        }
    }

    /// Asks for another prefix, or changes something else for the tracks that are still to come.
    /// Returns when the publisher has agreed. If it does not, it also ends this.
    ///
    /// The request goes out at once. If the future is dropped, only its answer is lost.
    pub async fn request_update(
        &mut self,
        params: RequestUpdateParameters,
    ) -> Result<RequestUpdateOk, Error> {
        self.request.request_update(params).await
    }

    /// Asks the publisher to end this. See `SubscriptionHandle::goaway`.
    pub fn goaway(&mut self, goaway: Goaway) -> Result<(), Error> {
        self.request.goaway(goaway)
    }

    /// The same as dropping it, with a code for the publisher.
    pub fn unsubscribe_tracks(self, code: ResetStreamErrorCode) {
        self.request.cancel(code);
    }
}

/// The peer wants to have every track in some namespaces. Offer them with
/// `MoQSession::publish`.
///
/// If it is dropped, the peer learns that something has failed. `finish` ends it in good order.
/// In both cases, the tracks go on.
///
/// If the peer has cancelled the request, `Error::DeliveryCancelled` says so.
#[derive(Debug)]
#[must_use = "a request that is dropped ends"]
pub struct TracksPublishHandle {
    request: NamespaceRequest,
}

impl TracksPublishHandle {
    pub(super) fn new(handle: Handle, request_id: RequestId) -> Self {
        let request = NamespaceRequest::of_peer(handle, request_id);
        Self { request }
    }

    /// As in the events of `MoQSession::next_event`.
    pub fn request_id(&self) -> RequestId {
        self.request.request_id
    }

    /// We do not offer a track, although it matches. After this, it must not be offered for this
    /// request any more. PUBLISH_SKIPPED at draft 22.
    ///
    /// This does not wait. If the peer does not read, and too much waits for it, the request ends
    /// with TOO_FAR_BEHIND.
    pub fn publish_blocked(&mut self, full_track_name: &FullTrackName) -> Result<(), Error> {
        self.request
            .report(&full_track_name.track_namespace, |suffix| {
                let name = full_track_name.track_name.clone();
                ControlMessage::PublishBlocked(PublishBlocked::new(suffix, name))
            })
    }

    /// Waits until the subscriber has cancelled the request. `None`: with a FIN, as draft 18
    /// allows.
    pub async fn closed(&mut self) -> Result<Option<ResetStreamErrorCode>, Error> {
        self.request.closed().await
    }

    /// The next REQUEST_UPDATE of the subscriber. `None`: there will be no more.
    pub async fn next_update(&mut self) -> Result<Option<IncomingRequest<RequestUpdate>>, Error> {
        self.request.next_update().await
    }

    /// Asks the subscriber to end this. See `SubscriptionHandle::goaway`.
    pub fn goaway(&mut self, goaway: Goaway) -> Result<(), Error> {
        self.request.goaway(goaway)
    }

    /// There will be no more tracks.
    pub fn finish(self) -> Result<(), Error> {
        self.request.finish()
    }

    /// The same as dropping it, with a code for the subscriber.
    pub fn cancel(self, code: ResetStreamErrorCode) {
        self.request.cancel(code);
    }
}
