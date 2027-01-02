//! Reports about namespaces, for SUBSCRIBE_NAMESPACE.

use moqp::RequestId;
use moqp::code::ResetStreamErrorCode;
use moqp::message::{
    ControlMessage, Goaway, Namespace, NamespaceDone, RequestUpdateOk, SubscribeNamespaceOk,
};
use moqp::parameter::RequestUpdateParameters;
use moqp::track::TrackNamespace;

use super::namespace_request::NamespaceRequest;
use super::reports::Report;
use super::state::Handle;
use super::{RequestNotices, RequestUpdates};
use crate::Error;

/// What a publisher reports about a namespace. The name is always a whole one, with the prefix.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum NamespaceEvent {
    /// There is such a namespace. It may come again if the publisher says so again.
    Namespace(TrackNamespace),
    /// The namespace is gone. Subscriptions to its tracks go on.
    NamespaceDone(TrackNamespace),
}

/// The namespaces below a prefix, from
/// [`MoQTSession::subscribe_namespace`](super::MoQTSession::subscribe_namespace).
///
/// Dropping it cancels the request.
///
/// # Examples
///
/// ```no_run
/// use moqt::proto::message::SubscribeNamespace;
/// use moqt::proto::track::TrackNamespace;
/// use moqt::{Error, MoQTSession, NamespaceEvent};
///
/// async fn rooms(session: &MoQTSession) -> Result<(), Error> {
///     let prefix = TrackNamespace::new(["meeting"]);
///     let request = SubscribeNamespace::new(prefix);
///     let mut namespaces = session.subscribe_namespace(request).await?;
///     while let Some(event) = namespaces.next().await? {
///         match event {
///             NamespaceEvent::Namespace(namespace) => println!("{namespace:?} is there"),
///             NamespaceEvent::NamespaceDone(namespace) => println!("{namespace:?} is gone"),
///             _ => {}
///         }
///     }
///     Ok(())
/// }
/// ```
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

    /// Returns the answer of the publisher.
    pub fn subscribe_namespace_ok(&self) -> &SubscribeNamespaceOk {
        &self.subscribe_namespace_ok
    }

    /// Returns the ID that this request has in the events of
    /// [`MoQTSession::next_event`](super::MoQTSession::next_event).
    pub fn request_id(&self) -> RequestId {
        self.request.request_id
    }

    /// Waits for the next namespace that has come or gone. Returns `None` when the publisher has
    /// nothing more to report.
    ///
    /// All namespaces are gone after `None`, and after an error as well. There is no
    /// [`NamespaceDone`](NamespaceEvent::NamespaceDone) for each of them then.
    ///
    /// There is no need to hurry: a namespace that has come and gone in the meantime is left out.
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

    /// Asks for another prefix, or sends new tokens, and waits until the publisher has agreed. If
    /// it does not agree, it also ends this.
    ///
    /// Namespaces that do not have the new prefix are gone then, without a
    /// [`NamespaceDone`](NamespaceEvent::NamespaceDone).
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
    pub fn unsubscribe_namespace(self, code: ResetStreamErrorCode) {
        self.request.cancel(code);
    }
}

/// Our reports for a peer that wants to know which namespaces we have.
///
/// End it with [`finish`](Self::finish): dropping it tells the peer that something has failed.
///
/// [`Error::DeliveryCancelled`] means that the peer has cancelled the request.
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

    /// Returns the ID that this request has in the events of
    /// [`MoQTSession::next_event`](super::MoQTSession::next_event).
    pub fn request_id(&self) -> RequestId {
        self.request.request_id
    }

    /// Reports a namespace. It has to have the prefix that the peer asks for, and can be reported
    /// again only after [`namespace_done`](Self::namespace_done).
    ///
    /// This does not wait. If the peer does not read, and too much is waiting for it, the request
    /// ends with [`TOO_FAR_BEHIND`](ResetStreamErrorCode::TOO_FAR_BEHIND).
    pub fn namespace(&mut self, namespace: &TrackNamespace) -> Result<(), Error> {
        self.request.report(namespace, |suffix| {
            ControlMessage::Namespace(Namespace::new(suffix))
        })
    }

    /// Reports that a namespace is gone.
    pub fn namespace_done(&mut self, namespace: &TrackNamespace) -> Result<(), Error> {
        self.request.report(namespace, |suffix| {
            ControlMessage::NamespaceDone(NamespaceDone::new(suffix))
        })
    }

    /// Waits until the subscriber has cancelled the request. Returns its code, or `None` if it has
    /// ended the request normally, as draft 18 allows.
    pub async fn closed(&mut self) -> Result<Option<ResetStreamErrorCode>, Error> {
        self.request.closed().await
    }

    /// Returns what the subscriber wants to change.
    ///
    /// It may ask for another prefix. As soon as that is accepted, [`namespace`](Self::namespace)
    /// takes only namespaces that have it. Those that were reported before and have it stay
    /// reported.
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

    /// Says that there is nothing more to report, and that all namespaces are gone.
    pub fn finish(self) -> Result<(), Error> {
        self.request.finish()
    }

    /// Ends this with a code for the subscriber.
    pub fn cancel(self, code: ResetStreamErrorCode) {
        self.request.cancel(code);
    }
}
