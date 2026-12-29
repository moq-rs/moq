use std::marker::PhantomData;

use crate::{
    Command, ControlMessage, Fetch, FetchOk, PublishNamespace, PublishNamespaceOk, PublishOk,
    PublishRequest, RequestError, RequestId, RequestUpdate, RequestUpdateOk, SubscribeNamespace,
    SubscribeNamespaceOk, SubscribeOk, SubscribeRequest, SubscribeTracks, SubscribeTracksOk,
    TrackStatus, TrackStatusOk,
};

/// A message that starts a request, with the only answer that fits it.
pub trait RequestMessage {
    type Ok: Into<ControlMessage>;
}

/// One pending answer. Answering consumes it, so there is no second answer, and
/// `R` admits only the right kind.
#[derive(Debug)]
#[must_use = "the peer waits for an answer"]
pub struct ReplyContext<R> {
    request_id: RequestId,
    request: PhantomData<fn(R)>,
}

impl<R: RequestMessage> ReplyContext<R> {
    /// Make one per request, when it arrives.
    pub fn new(request_id: RequestId, _: &R) -> Self {
        Self {
            request_id,
            request: PhantomData,
        }
    }

    pub fn request_id(&self) -> RequestId {
        self.request_id
    }

    pub fn ok(self, ok: R::Ok) -> Command {
        Command::Control {
            request_id: self.request_id,
            message: ok.into(),
        }
    }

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
