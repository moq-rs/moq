use std::task::Poll;

use crate::publisher::not_supported;
use crate::{
    Command, ControlMessage, PublishError, PublishNamespace, PublishNamespaceError,
    PublishNamespaceOk, PublishOk, PublishRequest, Publisher, RequestError, RequestId,
};

// `Pending`: the answer follows, as a `ControlMessage`.
pub type PublishResult = Result<Poll<PublishOk>, PublishError>;
pub type PublishNamespaceResult = Result<Poll<PublishNamespaceOk>, PublishNamespaceError>;

/// Whoever can be offered tracks and namespaces. For a filter, see `Publisher`.
pub trait Subscriber {
    /// Who gets the requests that this one does not serve itself. `None`: they are refused.
    fn downstream(&mut self) -> Option<&mut dyn Subscriber> {
        None
    }

    /// Data may follow at once, unless `forward` is off.
    fn publish(&mut self, request_id: RequestId, request: PublishRequest) -> PublishResult {
        match self.downstream() {
            Some(downstream) => downstream.publish(request_id, request),
            None => not_supported(),
        }
    }
    fn publish_namespace(
        &mut self,
        request_id: RequestId,
        request: PublishNamespace,
    ) -> PublishNamespaceResult {
        match self.downstream() {
            Some(downstream) => downstream.publish_namespace(request_id, request),
            None => not_supported(),
        }
    }
}

/// Hands an incoming request to whoever serves it. `Ok(None)`: the answer
/// follows. `Err`: the message was not a request, so here it is again.
#[allow(clippy::result_large_err)] // Not an error: the message goes back.
pub fn dispatch(
    request_id: RequestId,
    message: ControlMessage,
    publisher: &mut impl Publisher,
    subscriber: &mut impl Subscriber,
) -> Result<Option<Command>, ControlMessage> {
    fn answer<T: Into<ControlMessage>>(
        result: Result<Poll<T>, RequestError>,
    ) -> Option<ControlMessage> {
        match result {
            Ok(Poll::Ready(ok)) => Some(ok.into()),
            Ok(Poll::Pending) => None,
            Err(error) => Some(error.into()),
        }
    }
    let message = match message {
        ControlMessage::Subscribe(r) => answer(publisher.subscribe(request_id, r)),
        ControlMessage::Fetch(r) => answer(publisher.fetch(request_id, r)),
        ControlMessage::TrackStatus(r) => answer(publisher.track_status(request_id, r)),
        ControlMessage::SubscribeNamespace(r) => {
            answer(publisher.subscribe_namespace(request_id, r))
        }
        ControlMessage::SubscribeTracks(r) => answer(publisher.subscribe_tracks(request_id, r)),
        ControlMessage::Publish(r) => answer(subscriber.publish(request_id, r)),
        ControlMessage::PublishNamespace(r) => answer(subscriber.publish_namespace(request_id, r)),
        other => return Err(other),
    };
    Ok(message.map(|message| Command::Control {
        request_id,
        message,
    }))
}
