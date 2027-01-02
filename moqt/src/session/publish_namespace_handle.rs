//! Namespaces that one side has told the other about, with PUBLISH_NAMESPACE.

use moqp::RequestId;
use moqp::code::ResetStreamErrorCode;
use moqp::message::{ControlMessage, Goaway, PublishNamespaceOk, RequestUpdateOk};
use moqp::parameter::RequestUpdateParameters;

use super::namespace_request::NamespaceRequest;
use super::state::Handle;
use super::{RequestNotices, RequestUpdates};
use crate::Error;

/// A namespace that we have told the peer about, from
/// [`MoQTSession::publish_namespace`](super::MoQTSession::publish_namespace).
///
/// Dropping it withdraws the namespace.
///
/// # Examples
///
/// ```no_run
/// use moqt::proto::message::PublishNamespace;
/// use moqt::proto::track::TrackNamespace;
/// use moqt::{Error, MoQTSession};
///
/// async fn announce(session: &MoQTSession) -> Result<(), Error> {
///     let namespace = PublishNamespace::new(TrackNamespace::new(["clock"]));
///     let mut namespace = session.publish_namespace(namespace).await?;
///     // Subscribers now come as requests, until the peer does not want the namespace any more.
///     namespace.closed().await?;
///     Ok(())
/// }
/// ```
#[derive(Debug)]
#[must_use = "a namespace that is dropped is withdrawn"]
pub struct PublishNamespaceHandle {
    request: NamespaceRequest,
    publish_namespace_ok: PublishNamespaceOk,
}

impl PublishNamespaceHandle {
    pub(super) fn new(handle: Handle, request_id: RequestId) -> Self {
        Self {
            request: NamespaceRequest::ours(handle, request_id),
            publish_namespace_ok: PublishNamespaceOk::default(),
        }
    }

    pub(super) async fn wait_for_ok(&mut self) -> Result<(), Error> {
        // The core gives no other answer.
        if let ControlMessage::PublishNamespaceOk(ok) = self.request.wait_for_ok().await? {
            self.publish_namespace_ok = ok;
        }
        Ok(())
    }

    /// Returns the answer of the subscriber.
    pub fn publish_namespace_ok(&self) -> &PublishNamespaceOk {
        &self.publish_namespace_ok
    }

    /// Returns the ID that this request has in the events of
    /// [`MoQTSession::next_event`](super::MoQTSession::next_event).
    pub fn request_id(&self) -> RequestId {
        self.request.request_id
    }

    /// Waits until the subscriber does not want the namespace any more. Returns its code, or `None`
    /// if it has ended this in good order.
    pub async fn closed(&mut self) -> Result<Option<ResetStreamErrorCode>, Error> {
        self.request.closed().await
    }

    /// Sends new tokens, and waits until the subscriber has agreed. If it does not agree, it also
    /// ends this.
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

    /// Asks the subscriber to end this, as
    /// [`SubscriptionHandle::goaway`](super::SubscriptionHandle::goaway) does for a subscription.
    pub fn goaway(&mut self, goaway: Goaway) -> Result<(), Error> {
        self.request.goaway(goaway)
    }

    /// Withdraws the namespace, as dropping the handle does.
    pub fn publish_namespace_done(self) {}
}

/// A namespace that the peer has told us about, and that we have accepted.
///
/// End it with [`finish`](Self::finish) or
/// [`publish_namespace_cancel`](Self::publish_namespace_cancel): dropping it tells the peer that
/// something has failed.
#[derive(Debug)]
#[must_use = "a namespace that is dropped is refused after all"]
pub struct PublishedNamespace {
    request: NamespaceRequest,
}

impl PublishedNamespace {
    pub(super) fn new(handle: Handle, request_id: RequestId) -> Self {
        let request = NamespaceRequest::of_peer(handle, request_id);
        Self { request }
    }

    /// Returns the ID that this request has in the events of
    /// [`MoQTSession::next_event`](super::MoQTSession::next_event).
    pub fn request_id(&self) -> RequestId {
        self.request.request_id
    }

    /// Waits until the publisher has withdrawn the namespace. Returns its code, which is mostly
    /// [`CANCELLED`](ResetStreamErrorCode::CANCELLED).
    pub async fn closed(&mut self) -> Result<Option<ResetStreamErrorCode>, Error> {
        self.request.closed().await
    }

    /// Returns what the publisher wants to change.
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

    /// Asks the publisher to end this, as
    /// [`SubscriptionHandle::goaway`](super::SubscriptionHandle::goaway) does for a subscription.
    pub fn goaway(&mut self, goaway: Goaway) -> Result<(), Error> {
        self.request.goaway(goaway)
    }

    /// Says that we do not need the namespace any more.
    pub fn finish(self) -> Result<(), Error> {
        self.request.finish()
    }

    /// Ends this with a code for the publisher.
    pub fn publish_namespace_cancel(self, code: ResetStreamErrorCode) {
        self.request.cancel(code);
    }
}
