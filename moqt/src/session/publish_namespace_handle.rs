use moqp::{
    ControlMessage, Goaway, PublishNamespaceOk, RequestId, RequestUpdate, RequestUpdateOk,
    RequestUpdateParameters, ResetStreamErrorCode,
};

use super::IncomingRequest;
use super::namespace_request::NamespaceRequest;
use super::state::Handle;
use crate::Error;

/// A namespace that we have told the peer about. If it is dropped, the namespace is withdrawn.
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

    pub fn publish_namespace_ok(&self) -> &PublishNamespaceOk {
        &self.publish_namespace_ok
    }

    /// As in the events of `MoQSession::next_event`.
    pub fn request_id(&self) -> RequestId {
        self.request.request_id
    }

    /// Waits until the subscriber does not want the namespace any more. `None`: it has ended this
    /// in good order.
    pub async fn closed(&mut self) -> Result<Option<ResetStreamErrorCode>, Error> {
        self.request.closed().await
    }

    /// Sends new tokens. Returns when the subscriber has agreed. If it does not, it also ends
    /// this.
    ///
    /// The request goes out at once. If the future is dropped, only its answer is lost.
    pub async fn request_update(
        &mut self,
        params: RequestUpdateParameters,
    ) -> Result<RequestUpdateOk, Error> {
        self.request.request_update(params).await
    }

    /// Asks the subscriber to end this. See `SubscriptionHandle::goaway`.
    pub fn goaway(&mut self, goaway: Goaway) -> Result<(), Error> {
        self.request.goaway(goaway)
    }

    /// The same as dropping it.
    pub fn publish_namespace_done(self) {}
}

/// A namespace that the peer has told us about, and that we have accepted. If it is dropped,
/// the peer learns that something has failed: use `finish` or `publish_namespace_cancel`.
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

    /// As in the events of `MoQSession::next_event`.
    pub fn request_id(&self) -> RequestId {
        self.request.request_id
    }

    /// Waits until the publisher has withdrawn the namespace. It does so with a code, mostly
    /// CANCELLED.
    pub async fn closed(&mut self) -> Result<Option<ResetStreamErrorCode>, Error> {
        self.request.closed().await
    }

    /// The next REQUEST_UPDATE of the publisher. `None`: there will be no more.
    pub async fn next_update(&mut self) -> Result<Option<IncomingRequest<RequestUpdate>>, Error> {
        self.request.next_update().await
    }

    /// Asks the publisher to end this. See `SubscriptionHandle::goaway`.
    pub fn goaway(&mut self, goaway: Goaway) -> Result<(), Error> {
        self.request.goaway(goaway)
    }

    /// We do not need the namespace any more.
    pub fn finish(self) -> Result<(), Error> {
        self.request.finish()
    }

    /// The same, with a code.
    pub fn publish_namespace_cancel(self, code: ResetStreamErrorCode) {
        self.request.cancel(code);
    }
}
