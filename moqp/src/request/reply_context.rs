//! Answers that cannot go wrong: the right kind, and only one for each request.

use std::marker::PhantomData;

use crate::message::{
    ControlMessage, Fetch, FetchOk, PublishNamespace, PublishNamespaceOk, PublishOk,
    PublishRequest, RequestError, RequestUpdate, RequestUpdateOk, SubscribeNamespace,
    SubscribeNamespaceOk, SubscribeOk, SubscribeRequest, SubscribeTracks, SubscribeTracksOk,
    TrackStatus, TrackStatusOk,
};
use crate::{Command, RequestId};

/// A message that starts a request, with the only positive answer that fits it.
pub trait RequestMessage {
    /// The answer that accepts the request.
    type Ok: Into<ControlMessage>;
}

/// The answer that a request still waits for.
///
/// Answering consumes it, so there is no second answer, and `R` admits only the right kind.
///
/// # Examples
///
/// ```
/// use moqp::RequestId;
/// use moqp::code::RequestErrorCode;
/// use moqp::message::{RequestError, SubscribeOk, SubscribeRequest};
/// use moqp::request::ReplyContext;
/// # use moqp::Command;
///
/// fn on_subscribe(request_id: RequestId, request: &SubscribeRequest) -> Command {
///     let reply = ReplyContext::new(request_id, request);
///     if request.full_track_name.track_name == "date" {
///         reply.ok(SubscribeOk::default())
///     } else {
///         reply.error(RequestError::new(RequestErrorCode::DOES_NOT_EXIST, "no such track"))
///     }
/// }
/// ```
#[derive(Debug)]
#[must_use = "the peer waits for an answer"]
pub struct ReplyContext<R> {
    request_id: RequestId,
    request: PhantomData<fn(R)>,
}

impl<R: RequestMessage> ReplyContext<R> {
    /// Creates the context for a request that has just arrived. Make only one for each request.
    pub fn new(request_id: RequestId, _: &R) -> Self {
        Self {
            request_id,
            request: PhantomData,
        }
    }

    /// Returns the ID of the request.
    pub fn request_id(&self) -> RequestId {
        self.request_id
    }

    /// Accepts the request. The session has to get the command that this returns.
    pub fn ok(self, ok: R::Ok) -> Command {
        Command::Control {
            request_id: self.request_id,
            message: ok.into(),
        }
    }

    /// Refuses the request. The session has to get the command that this returns.
    pub fn error(self, error: RequestError) -> Command {
        Command::Control {
            request_id: self.request_id,
            message: error.into(),
        }
    }
}

macro_rules! request_messages {
    ($($request:ident => $ok:ident),* $(,)?) => {
        $(
            impl RequestMessage for $request {
                type Ok = $ok;
            }
            impl From<$ok> for ControlMessage {
                fn from(ok: $ok) -> Self {
                    ControlMessage::$ok(ok)
                }
            }
        )*
    };
}
request_messages! {
    SubscribeRequest => SubscribeOk,
    PublishRequest => PublishOk,
    Fetch => FetchOk,
    TrackStatus => TrackStatusOk,
    PublishNamespace => PublishNamespaceOk,
    SubscribeNamespace => SubscribeNamespaceOk,
    SubscribeTracks => SubscribeTracksOk,
    RequestUpdate => RequestUpdateOk,
}

impl From<RequestError> for ControlMessage {
    fn from(error: RequestError) -> Self {
        ControlMessage::RequestError(error)
    }
}
