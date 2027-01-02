//! Requests for every track below a prefix, with SUBSCRIBE_TRACKS.

use moqp::RequestId;
use moqp::code::ResetStreamErrorCode;
use moqp::message::{ControlMessage, Goaway, PublishBlocked, RequestUpdateOk, SubscribeTracksOk};
use moqp::parameter::RequestUpdateParameters;
use moqp::track::FullTrackName;

use super::namespace_request::NamespaceRequest;
use super::reports::Report;
use super::state::Handle;
use super::{RequestNotices, RequestUpdates};
use crate::Error;

/// A request for every track below a prefix, from
/// [`MoQTSession::subscribe_tracks`](super::MoQTSession::subscribe_tracks).
///
/// Dropping it cancels the request. The tracks that have come go on.
///
/// The tracks are requests of their own, and come out of
/// [`MoQTSession::next_request`](super::MoQTSession::next_request).
///
/// # Examples
///
/// ```no_run
/// use moqt::proto::message::{PublishOk, SubscribeTracks};
/// use moqt::proto::track::TrackNamespace;
/// use moqt::{Error, MoQTSession, Request};
///
/// async fn everything(session: &MoQTSession) -> Result<(), Error> {
///     let request = SubscribeTracks::new(TrackNamespace::new(["meeting"]));
///     let _tracks = session.subscribe_tracks(request).await?;
///     while let Some(request) = session.next_request().await? {
///         if let Request::Publish(offer) = request {
///             println!("a new track: {:?}", offer.full_track_name);
///             let subscription = offer.accept(PublishOk::default())?;
///             // A real client reads each of them in a task of its own.
///             # drop(subscription);
///         }
///     }
///     Ok(())
/// }
/// ```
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

    /// Returns the answer of the publisher.
    pub fn subscribe_tracks_ok(&self) -> &SubscribeTracksOk {
        &self.subscribe_tracks_ok
    }

    /// Returns the ID that this request has in the events of
    /// [`MoQTSession::next_event`](super::MoQTSession::next_event).
    pub fn request_id(&self) -> RequestId {
        self.request.request_id
    }

    /// Waits for the next track that the publisher will not offer, although it matches. Returns
    /// `None` when the publisher offers no more tracks.
    ///
    /// [`MoQTSession::subscribe`](super::MoQTSession::subscribe) may still get such a track. Nobody
    /// has to call this: if too many of them wait, the oldest ones are thrown away.
    pub async fn next_blocked(&mut self) -> Result<Option<FullTrackName>, Error> {
        loop {
            return Ok(match self.request.next_report().await? {
                Some(Report::PublishBlocked(full_track_name)) => Some(full_track_name),
                Some(_) => continue, // The core lets none through.
                None => None,
            });
        }
    }

    /// Asks for another prefix, or changes something else for the tracks that are still to come,
    /// and waits until the publisher has agreed. If it does not agree, it also ends this.
    ///
    /// The request goes out at once. If the future is dropped, only the answer is lost.
    pub async fn request_update(
        &mut self,
        params: RequestUpdateParameters,
    ) -> Result<RequestUpdateOk, Error> {
        self.request.request_update(params).await
    }

    /// Returns where the peer says something about this request itself, for example that it should
    /// be made again somewhere else.
    ///
    /// # Errors
    ///
    /// [`Error::Api`] if it was taken before.
    pub fn take_notices(&mut self) -> Result<RequestNotices, Error> {
        self.request.take_notices()
    }

    /// Asks the publisher to end this, as
    /// [`SubscriptionHandle::goaway`](super::SubscriptionHandle::goaway) does for a subscription.
    pub fn goaway(&mut self, goaway: Goaway) -> Result<(), Error> {
        self.request.goaway(goaway)
    }

    /// Cancels the request with a code for the publisher. Dropping the handle does the same with
    /// [`CANCELLED`](ResetStreamErrorCode::CANCELLED).
    pub fn unsubscribe_tracks(self, code: ResetStreamErrorCode) {
        self.request.cancel(code);
    }
}

/// A peer that wants to have every track below a prefix.
///
/// Offer each of them with [`MoQTSession::publish`](super::MoQTSession::publish). End this with
/// [`finish`](Self::finish): dropping it tells the peer that something has failed. In both cases,
/// the tracks go on.
///
/// [`Error::DeliveryCancelled`] means that the peer has cancelled the request.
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

    /// Returns the ID that this request has in the events of
    /// [`MoQTSession::next_event`](super::MoQTSession::next_event).
    pub fn request_id(&self) -> RequestId {
        self.request.request_id
    }

    /// Says that we do not offer a track, although it matches. After this, it must not be offered
    /// for this request any more.
    ///
    /// This does not wait. If the peer does not read, and too much is waiting for it, the request
    /// ends with [`TOO_FAR_BEHIND`](ResetStreamErrorCode::TOO_FAR_BEHIND).
    pub fn publish_blocked(&mut self, full_track_name: &FullTrackName) -> Result<(), Error> {
        self.request
            .report(&full_track_name.track_namespace, |suffix| {
                let name = full_track_name.track_name.clone();
                ControlMessage::PublishBlocked(PublishBlocked::new(suffix, name))
            })
    }

    /// Waits until the subscriber has cancelled the request. Returns its code, or `None` if it has
    /// ended the request normally, as draft 18 allows.
    pub async fn closed(&mut self) -> Result<Option<ResetStreamErrorCode>, Error> {
        self.request.closed().await
    }

    /// Returns what the subscriber wants to change.
    ///
    /// Somebody has to read them: an update that waits can hold up everything else on this request.
    ///
    /// # Errors
    ///
    /// [`Error::Api`] if it was taken before.
    pub fn take_updates(&mut self) -> Result<RequestUpdates, Error> {
        self.request.take_updates()
    }

    /// Returns where the peer says something about this request itself, for example that it should
    /// be made again somewhere else.
    ///
    /// # Errors
    ///
    /// [`Error::Api`] if it was taken before.
    pub fn take_notices(&mut self) -> Result<RequestNotices, Error> {
        self.request.take_notices()
    }

    /// Asks the subscriber to end this, as
    /// [`SubscriptionHandle::goaway`](super::SubscriptionHandle::goaway) does for a subscription.
    pub fn goaway(&mut self, goaway: Goaway) -> Result<(), Error> {
        self.request.goaway(goaway)
    }

    /// Says that there will be no more tracks.
    pub fn finish(self) -> Result<(), Error> {
        self.request.finish()
    }

    /// Ends this with a code for the subscriber.
    pub fn cancel(self, code: ResetStreamErrorCode) {
        self.request.cancel(code);
    }
}
