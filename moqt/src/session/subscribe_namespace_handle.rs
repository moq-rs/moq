use moqp::{
    ControlMessage, Goaway, Namespace, NamespaceDone, RequestId, RequestUpdate, RequestUpdateOk,
    RequestUpdateParameters, ResetStreamErrorCode, SubscribeNamespaceOk, TrackNamespace,
};

use super::IncomingRequest;
use super::namespace_request::NamespaceRequest;
use super::reports::Report;
use super::state::Handle;
use crate::Error;

/// What a publisher says about a namespace. It is always the whole one, with the prefix.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum NamespaceEvent {
    /// There is one. It may come again, if the publisher says so again.
    Namespace(TrackNamespace),
    /// It is gone. Its subscriptions go on.
    NamespaceDone(TrackNamespace),
}

/// The namespaces with a prefix. If it is dropped, the request is cancelled.
#[derive(Debug)]
#[must_use = "a request that is dropped is cancelled"]
pub struct SubscribeNamespaceHandle {
    request: NamespaceRequest,
    subscribe_namespace_ok: SubscribeNamespaceOk,
}

impl SubscribeNamespaceHandle {
    pub(super) fn new(handle: Handle, request_id: RequestId) -> Self {
        Self {
            request: NamespaceRequest::ours(handle, request_id),
            subscribe_namespace_ok: SubscribeNamespaceOk::default(),
        }
    }

    pub(super) async fn wait_for_ok(&mut self) -> Result<(), Error> {
        // The core gives no other answer.
        if let ControlMessage::SubscribeNamespaceOk(ok) = self.request.wait_for_ok().await? {
            self.subscribe_namespace_ok = ok;
        }
        Ok(())
    }

    pub fn subscribe_namespace_ok(&self) -> &SubscribeNamespaceOk {
        &self.subscribe_namespace_ok
    }

    /// As in the events of `MoQSession::next_event`.
    pub fn request_id(&self) -> RequestId {
        self.request.request_id
    }

    /// The next namespace that has come or gone. `None`: the publisher has nothing more to
    /// report, and all namespaces are gone. They are gone after an error, too, and there is no
    /// `NamespaceDone` for each of them.
    ///
    /// Nobody has to hurry: one that has come and gone in the meantime is left out.
    pub async fn next(&mut self) -> Result<Option<NamespaceEvent>, Error> {
        loop {
            return Ok(match self.request.next_report().await? {
                Some(Report::Namespace(namespace)) => Some(NamespaceEvent::Namespace(namespace)),
                Some(Report::NamespaceDone(namespace)) => {
                    Some(NamespaceEvent::NamespaceDone(namespace))
                }
                Some(Report::PublishBlocked(_)) => continue, // The core lets none through.
                None => None,
            });
        }
    }

    /// Asks for another prefix, or sends new tokens. Returns when the publisher has agreed. If
    /// it does not, it also ends this.
    ///
    /// Namespaces that do not have the new prefix are gone then, without a `NamespaceDone`.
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
    pub fn unsubscribe_namespace(self, code: ResetStreamErrorCode) {
        self.request.cancel(code);
    }
}

/// The peer wants to know which namespaces we have. If it is dropped, the peer learns that
/// something has failed. `finish` ends it in good order.
///
/// If the peer has cancelled the request, `Error::DeliveryCancelled` says so.
#[derive(Debug)]
#[must_use = "a request that is dropped ends"]
pub struct NamespacePublishHandle {
    request: NamespaceRequest,
}

impl NamespacePublishHandle {
    pub(super) fn new(handle: Handle, request_id: RequestId) -> Self {
        let request = NamespaceRequest::of_peer(handle, request_id);
        Self { request }
    }

    /// As in the events of `MoQSession::next_event`.
    pub fn request_id(&self) -> RequestId {
        self.request.request_id
    }

    /// There is a namespace. It has to have the prefix that the peer asks for, and can only be
    /// reported again after `namespace_done`.
    ///
    /// This does not wait. If the peer does not read, and too much waits for it, the request ends
    /// with TOO_FAR_BEHIND.
    pub fn namespace(&mut self, namespace: &TrackNamespace) -> Result<(), Error> {
        self.request.report(namespace, |suffix| {
            ControlMessage::Namespace(Namespace::new(suffix))
        })
    }

    /// One that was reported is gone.
    pub fn namespace_done(&mut self, namespace: &TrackNamespace) -> Result<(), Error> {
        self.request.report(namespace, |suffix| {
            ControlMessage::NamespaceDone(NamespaceDone::new(suffix))
        })
    }

    /// Waits until the subscriber has cancelled the request. `None`: with a FIN, as draft 18
    /// allows.
    pub async fn closed(&mut self) -> Result<Option<ResetStreamErrorCode>, Error> {
        self.request.closed().await
    }

    /// The next REQUEST_UPDATE of the subscriber. `None`: there will be no more.
    ///
    /// It may ask for another prefix. As soon as that is accepted, `namespace` takes only
    /// namespaces that have it. Those that were reported before and have it stay reported.
    pub async fn next_update(&mut self) -> Result<Option<IncomingRequest<RequestUpdate>>, Error> {
        self.request.next_update().await
    }

    /// Asks the subscriber to end this. See `SubscriptionHandle::goaway`.
    pub fn goaway(&mut self, goaway: Goaway) -> Result<(), Error> {
        self.request.goaway(goaway)
    }

    /// There is nothing more to report, and all namespaces are gone.
    pub fn finish(self) -> Result<(), Error> {
        self.request.finish()
    }

    /// The same as dropping it, with a code for the subscriber.
    pub fn cancel(self, code: ResetStreamErrorCode) {
        self.request.cancel(code);
    }
}
