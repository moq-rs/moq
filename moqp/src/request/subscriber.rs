//! The trait for whoever can be offered tracks, and the way from a message to the traits.

use std::task::Poll;

use crate::message::{
    ControlMessage, PublishError, PublishNamespace, PublishNamespaceError, PublishNamespaceOk,
    PublishOk, PublishRequest, RequestError,
};
use crate::request::Publisher;
use crate::request::publisher::not_supported;
use crate::{Command, RequestId};

// `Pending`: the answer follows, as a `ControlMessage`.
/// The answer to a PUBLISH.
///
/// [`Poll::Pending`] means that the answer follows later, as a [`ControlMessage`].
pub type PublishResult = Result<Poll<PublishOk>, PublishError>;
/// The answer to a PUBLISH_NAMESPACE. For `Pending`, see [`PublishResult`].
pub type PublishNamespaceResult = Result<Poll<PublishNamespaceOk>, PublishNamespaceError>;

/// Whoever can be offered tracks and namespaces: an application, a relay, or a session, which
/// passes the offer on to its peer.
///
/// It is the counterpart of [`Publisher`], and its defaults work in the same way.
pub trait Subscriber {
    /// Returns who gets the requests that this subscriber does not serve itself. With `None`, which
    /// is the default, they are refused.
    fn downstream(&mut self) -> Option<&mut dyn Subscriber> {
        None
    }

    /// Offers a track. Its objects may follow before the answer, unless `forward` is off.
    fn publish(&mut self, request_id: RequestId, request: PublishRequest) -> PublishResult {
        match self.downstream() {
            Some(downstream) => downstream.publish(request_id, request),
            None => not_supported(),
        }
    }
    /// Says that there are tracks in a namespace.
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

/// Hands a request that has arrived to whoever serves it.
///
/// Returns the command that answers it, or `None` if the answer follows later.
///
/// # Errors
///
/// Returns the message itself if it is not a request: an answer, for example, or a message on a
/// request that is already open.
///
/// # Examples
///
/// ```
/// use moqp::message::ControlMessage;
/// use moqp::request::{Publisher, Subscriber, dispatch};
/// use moqp::{Command, RequestId};
///
/// fn on_message(
///     request_id: RequestId,
///     message: ControlMessage,
///     publisher: &mut impl Publisher,
///     subscriber: &mut impl Subscriber,
/// ) -> Option<Command> {
///     match dispatch(request_id, message, publisher, subscriber) {
///         Ok(answer) => answer,
///         Err(message) => {
///             println!("not a request: {message:?}");
///             None
///         }
///     }
/// }
/// ```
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
