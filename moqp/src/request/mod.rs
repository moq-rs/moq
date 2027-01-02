//! Making requests, and answering them.
//!
//! A [`Publisher`] can be asked for tracks, and a [`Subscriber`] can be offered some. A session is both,
//! by [`MoQSession::at`](crate::MoQSession::at), and so can be an application or a relay: [`dispatch`]
//! hands it the requests of the peer. An answer that comes later goes through a [`ReplyContext`].
//!
//! The requests themselves are in [`message`](crate::message).

mod publisher;
mod reply_context;
mod subscriber;

pub use self::publisher::{
    FetchResult, Publisher, SubscribeNamespaceResult, SubscribeResult, SubscribeTracksResult,
    TrackStatusResult,
};
pub use self::reply_context::{ReplyContext, RequestMessage};
pub use self::subscriber::{PublishNamespaceResult, PublishResult, Subscriber, dispatch};
