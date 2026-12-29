use std::fmt::Debug;
use std::ops::Deref;

use moqp::{
    Command, ControlMessage, Fetch, FetchOk, PublishOk, PublishRequest, ReplyContext, RequestError,
    RequestErrorCode, RequestId, RequestMessage, RequestUpdate, RequestUpdateOk, SubscribeOk,
    SubscribeRequest, TrackStatus, TrackStatusOk,
};

use super::state::{Handle, refusal};
use super::{FetchPublisher, SubscriptionHandle, TrackPublisher};
use crate::Error;

/// A request of the peer.
#[derive(Debug)]
#[non_exhaustive]
#[must_use = "a request that is dropped is refused"]
pub enum Request {
    /// The peer wants to have a track.
    Subscribe(IncomingRequest<SubscribeRequest>),
    /// The peer offers a track.
    Publish(IncomingRequest<PublishRequest>),
    /// The peer wants to have objects that were published already.
    Fetch(IncomingRequest<Fetch>),
    /// The peer wants to know how far a track is.
    TrackStatus(IncomingRequest<TrackStatus>),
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
            _ => {
                let command = Command::Control {
                    request_id,
                    message: ControlMessage::RequestError(error),
                };
                handle.with(|state| state.drop_track(request_id, Some(command)));
                return None;
            }
        })
    }

    pub fn reject(self, error: RequestError) -> Result<(), Error> {
        match self {
            Self::Subscribe(request) => request.reject(error),
            Self::Publish(request) => request.reject(error),
            Self::Fetch(request) => request.reject(error),
            Self::TrackStatus(request) => request.reject(error),
        }
    }
}

/// A message of the peer that waits for an answer: `accept` or `reject`. If it is
/// dropped, it is rejected.
///
/// If the peer does not wait any more, answering is no error. What `accept` returns then
/// has ended already.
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

    /// As in the events of `MoQSession::next_event`.
    pub fn request_id(&self) -> RequestId {
        self.request_id
    }

    pub fn reject(mut self, error: RequestError) -> Result<(), Error> {
        let reply = ReplyContext::new(self.request_id, &self.message);
        self.answer(reply.error(error))?;
        self.forget();
        Ok(())
    }

    /// Nothing follows the answer.
    fn forget(&self) {
        self.handle
            .with(|state| state.drop_track(self.request_id, None));
    }

    fn accept_with(&mut self, ok: R::Ok) -> Result<(), Error> {
        let reply = ReplyContext::new(self.request_id, &self.message);
        self.answer(reply.ok(ok))
    }

    fn answer(&mut self, command: Command) -> Result<(), Error> {
        let request_id = self.request_id;
        self.handle
            .with(|state| state.answer(request_id, command))?;
        self.refusal = None; // Otherwise the answer was wrong, and the peer still waits.
        Ok(())
    }
}

impl IncomingRequest<SubscribeRequest> {
    pub fn accept(mut self, ok: SubscribeOk) -> Result<TrackPublisher, Error> {
        self.accept_with(ok)?;
        Ok(TrackPublisher::accepted(
            self.handle.clone(),
            self.request_id,
        ))
    }
}

impl IncomingRequest<PublishRequest> {
    pub fn accept(mut self, ok: PublishOk) -> Result<SubscriptionHandle, Error> {
        self.accept_with(ok)?;
        Ok(SubscriptionHandle::new(
            self.handle.clone(),
            self.request_id,
        ))
    }
}

impl IncomingRequest<Fetch> {
    /// `ok` says where the objects end, so we have to know that.
    pub fn accept(mut self, ok: FetchOk) -> Result<FetchPublisher, Error> {
        self.accept_with(ok)?;
        Ok(FetchPublisher::new(
            self.handle.clone(),
            self.request_id,
            true,
        ))
    }

    /// The objects can go out before the answer, which is `FetchPublisher::fetch_ok` then.
    /// Until it is there, each of them needs a priority in its header, because the answer says
    /// what the one of the track is.
    pub fn accept_later(mut self) -> FetchPublisher {
        self.refusal = None;
        FetchPublisher::new(self.handle.clone(), self.request_id, false)
    }
}

impl IncomingRequest<TrackStatus> {
    pub fn accept(mut self, ok: TrackStatusOk) -> Result<(), Error> {
        self.accept_with(ok)?;
        self.forget();
        Ok(())
    }
}

impl IncomingRequest<RequestUpdate> {
    pub(super) fn update(handle: &Handle, request_id: RequestId, update: RequestUpdate) -> Self {
        let code = RequestErrorCode::NOT_SUPPORTED;
        let error = RequestError::new(code, "the application does not take updates");
        Self::new(handle, request_id, update, error)
    }

    /// From now on, the update holds.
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
                .with(|state| state.drop_track(request_id, Some(command)));
        }
    }
}
