//! What the peer asks for, and our answers.

use std::fmt::Debug;
use std::ops::Deref;

use moqp::{
    Command, ControlMessage, Fetch, FetchOk, PublishNamespace, PublishNamespaceOk, PublishOk,
    PublishRequest, ReplyContext, RequestError, RequestErrorCode, RequestId, RequestMessage,
    RequestUpdate, RequestUpdateOk, SubscribeNamespace, SubscribeNamespaceOk, SubscribeOk,
    SubscribeRequest, SubscribeTracks, SubscribeTracksOk, TrackStatus, TrackStatusOk,
};

use super::handles::refusal;
use super::state::Handle;
use super::{
    FetchPublisher, NamespacePublishHandle, PublishedNamespace, SubscriptionHandle, TrackPublisher,
    TracksPublishHandle,
};
use crate::Error;

/// A request of the peer, from [`MoQTSession::next_request`](super::MoQTSession::next_request).
///
/// Each variant has an [`IncomingRequest`], with a method `accept` that returns the right handle.
/// Dropping it refuses the request.
#[derive(Debug)]
#[non_exhaustive]
#[must_use = "a request that is dropped is refused"]
pub enum Request {
    /// The peer wants to have a track.
    Subscribe(IncomingRequest<SubscribeRequest>),
    /// The peer offers a track.
    Publish(IncomingRequest<PublishRequest>),
    /// The peer wants to have objects that are already published.
    Fetch(IncomingRequest<Fetch>),
    /// The peer wants to know how far a track is.
    TrackStatus(IncomingRequest<TrackStatus>),
    /// The peer has tracks in a namespace.
    PublishNamespace(IncomingRequest<PublishNamespace>),
    /// The peer wants to know which namespaces there are.
    SubscribeNamespace(IncomingRequest<SubscribeNamespace>),
    /// The peer wants to be offered every track in some namespaces.
    SubscribeTracks(IncomingRequest<SubscribeTracks>),
}

impl Request {
    /// `None`: it was refused, because we do not know it.
    pub(super) fn new(
        handle: &Handle,
        request_id: RequestId,
        message: ControlMessage,
    ) -> Option<Self> {
        let error = refusal(&message);
        Some(match message {
            ControlMessage::Subscribe(message) => {
                Self::Subscribe(IncomingRequest::new(handle, request_id, message, error))
            }
            ControlMessage::Publish(message) => {
                Self::Publish(IncomingRequest::new(handle, request_id, message, error))
            }
            ControlMessage::Fetch(message) => {
                Self::Fetch(IncomingRequest::new(handle, request_id, message, error))
            }
            ControlMessage::TrackStatus(message) => {
                Self::TrackStatus(IncomingRequest::new(handle, request_id, message, error))
            }
            ControlMessage::PublishNamespace(message) => {
                Self::PublishNamespace(IncomingRequest::new(handle, request_id, message, error))
            }
            ControlMessage::SubscribeNamespace(message) => {
                Self::SubscribeNamespace(IncomingRequest::new(handle, request_id, message, error))
            }
            ControlMessage::SubscribeTracks(message) => {
                Self::SubscribeTracks(IncomingRequest::new(handle, request_id, message, error))
            }
            _ => {
                let command = Command::Control {
                    request_id,
                    message: ControlMessage::RequestError(error),
                };
                handle.handles(|handles, core| handles.drop_track(core, request_id, Some(command)));
                return None;
            }
        })
    }

    /// Refuses the request, whatever it is.
    pub fn reject(self, error: RequestError) -> Result<(), Error> {
        match self {
            Self::Subscribe(request) => request.reject(error),
            Self::Publish(request) => request.reject(error),
            Self::Fetch(request) => request.reject(error),
            Self::TrackStatus(request) => request.reject(error),
            Self::PublishNamespace(request) => request.reject(error),
            Self::SubscribeNamespace(request) => request.reject(error),
            Self::SubscribeTracks(request) => request.reject(error),
        }
    }
}

/// A message of the peer that waits for an answer.
///
/// It dereferences to the message itself. Answer it with `accept` or [`reject`](Self::reject).
/// Dropping it refuses it.
///
/// If the peer does not wait any more, answering is not an error. What `accept` returns has ended
/// already then.
#[derive(Debug)]
#[must_use = "a request that is dropped is refused"]
pub struct IncomingRequest<R: RequestMessage + Debug> {
    handle: Handle,
    request_id: RequestId,
    message: R,
    /// The answer, if there is no other.
    refusal: Option<RequestError>,
}

/// The message itself.
impl<R: RequestMessage + Debug> Deref for IncomingRequest<R> {
    type Target = R;

    fn deref(&self) -> &R {
        &self.message
    }
}

impl<R: RequestMessage + Debug> IncomingRequest<R> {
    fn new(handle: &Handle, request_id: RequestId, message: R, refusal: RequestError) -> Self {
        Self {
            handle: handle.clone(),
            request_id,
            message,
            refusal: Some(refusal),
        }
    }

    /// Returns the ID that this request has in the events of
    /// [`MoQTSession::next_event`](super::MoQTSession::next_event).
    pub fn request_id(&self) -> RequestId {
        self.request_id
    }

    /// Refuses the request, and tells the peer why.
    pub fn reject(mut self, error: RequestError) -> Result<(), Error> {
        let reply = ReplyContext::new(self.request_id, &self.message);
        self.answer(reply.error(error))?;
        self.forget();
        Ok(())
    }

    /// Nothing follows the answer.
    fn forget(&self) {
        self.handle
            .handles(|handles, core| handles.drop_track(core, self.request_id, None));
    }

    fn accept_with(&mut self, ok: R::Ok) -> Result<(), Error> {
        let reply = ReplyContext::new(self.request_id, &self.message);
        self.answer(reply.ok(ok))
    }

    fn answer(&mut self, command: Command) -> Result<(), Error> {
        let request_id = self.request_id;
        self.handle
            .handles(|handles, core| handles.answer(core, request_id, command))?;
        self.refusal = None; // Otherwise the answer was wrong, and the peer still waits.
        Ok(())
    }
}

impl IncomingRequest<SubscribeRequest> {
    /// Accepts the subscription, and returns the track to write the objects to.
    ///
    /// `ok` says what the subscriber should know of the track, like its Largest Object.
    pub fn accept(mut self, ok: SubscribeOk) -> Result<TrackPublisher, Error> {
        self.accept_with(ok)?;
        Ok(TrackPublisher::accepted(
            self.handle.clone(),
            self.request_id,
        ))
    }
}

impl IncomingRequest<PublishRequest> {
    /// Accepts the track, and returns it for reading.
    pub fn accept(mut self, ok: PublishOk) -> Result<SubscriptionHandle, Error> {
        self.accept_with(ok)?;
        Ok(SubscriptionHandle::new(
            self.handle.clone(),
            self.request_id,
        ))
    }
}

impl IncomingRequest<Fetch> {
    /// Accepts the FETCH, and returns the handle for its objects.
    ///
    /// `ok` says where the objects end, so that has to be known already. Otherwise, use
    /// [`accept_later`](Self::accept_later).
    pub fn accept(mut self, ok: FetchOk) -> Result<FetchPublisher, Error> {
        self.accept_with(ok)?;
        Ok(FetchPublisher::new(
            self.handle.clone(),
            self.request_id,
            true,
        ))
    }

    /// Accepts the FETCH with an answer that comes later, from
    /// [`FetchPublisher::fetch_ok`].
    ///
    /// Until then, each object needs a priority in its header, because the answer says which one
    /// the track has.
    pub fn accept_later(mut self) -> FetchPublisher {
        self.refusal = None;
        FetchPublisher::new(self.handle.clone(), self.request_id, false)
    }
}

impl IncomingRequest<TrackStatus> {
    /// Answers what we know of the track.
    pub fn accept(mut self, ok: TrackStatusOk) -> Result<(), Error> {
        self.accept_with(ok)?;
        self.forget();
        Ok(())
    }
}

impl IncomingRequest<PublishNamespace> {
    /// Accepts the namespace. The handle says when it is withdrawn.
    pub fn accept(mut self, ok: PublishNamespaceOk) -> Result<PublishedNamespace, Error> {
        self.accept_with(ok)?;
        let handle = self.handle.clone();
        Ok(PublishedNamespace::new(handle, self.request_id))
    }
}

impl IncomingRequest<SubscribeNamespace> {
    /// Accepts the request, and returns the handle for our reports.
    ///
    /// Report all namespaces that are there already, too.
    pub fn accept(mut self, ok: SubscribeNamespaceOk) -> Result<NamespacePublishHandle, Error> {
        self.accept_with(ok)?;
        let handle = self.handle.clone();
        Ok(NamespacePublishHandle::new(handle, self.request_id))
    }
}

impl IncomingRequest<SubscribeTracks> {
    /// Accepts the request.
    ///
    /// After this, offer each track with [`MoQTSession::publish`](super::MoQTSession::publish), as the parameters
    /// of the request say: they have the order of the groups, and whether the objects have to wait.
    pub fn accept(mut self, ok: SubscribeTracksOk) -> Result<TracksPublishHandle, Error> {
        self.accept_with(ok)?;
        let handle = self.handle.clone();
        Ok(TracksPublishHandle::new(handle, self.request_id))
    }
}

impl IncomingRequest<RequestUpdate> {
    pub(super) fn update(handle: &Handle, request_id: RequestId, update: RequestUpdate) -> Self {
        let code = RequestErrorCode::NOT_SUPPORTED;
        let error = RequestError::new(code, "the application does not take updates");
        Self::new(handle, request_id, update, error)
    }

    /// Accepts the update, which holds from now on.
    pub fn accept(mut self, ok: RequestUpdateOk) -> Result<(), Error> {
        self.accept_with(ok)
    }
}

impl<R: RequestMessage + Debug> Drop for IncomingRequest<R> {
    fn drop(&mut self) {
        if let Some(error) = self.refusal.take() {
            let request_id = self.request_id;
            let command = Command::Control {
                request_id,
                message: ControlMessage::RequestError(error),
            };
            self.handle
                .handles(|handles, core| handles.drop_track(core, request_id, Some(command)));
        }
    }
}
