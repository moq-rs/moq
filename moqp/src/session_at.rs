//! A session as a [`Publisher`], a [`Subscriber`] and a [`TrackConsumer`].

use std::task::Poll;
use std::time::Instant;

use sansio::Protocol;

use crate::message::{
    ControlMessage, Fetch, PublishNamespace, PublishRequest, RequestError, SubscribeNamespace,
    SubscribeRequest, SubscribeTracks, TrackStatus,
};
use crate::object::{TrackConsumer, TrackItem};
use crate::request::{
    FetchResult, PublishNamespaceResult, PublishResult, Publisher, SubscribeNamespaceResult,
    SubscribeResult, SubscribeTracksResult, Subscriber, TrackStatusResult,
};
use crate::{Command, Error, MoQSession, RequestId, Timed, TrackData};

/// A session at one moment, from [`MoQSession::at`].
///
/// It implements [`Publisher`], [`Subscriber`] and [`TrackConsumer`], so a session can stand
/// wherever an application or a filter can. Its methods send the request or the data to the peer.
///
/// The answer to a request is always [`Poll::Pending`]: it follows as an [`Event`](crate::Event).
/// An error means that the request was not sent.
#[derive(Debug)]
pub struct SessionAt<'a> {
    session: &'a mut MoQSession,
    now: Instant,
}

impl MoQSession {
    /// Returns the session at this moment, with a method for each request and each kind of data.
    ///
    /// # Examples
    ///
    /// ```
    /// use std::time::Instant;
    ///
    /// use moqp::message::{RequestError, SubscribeRequest};
    /// use moqp::request::Publisher;
    /// use moqp::track::{FullTrackName, TrackNamespace};
    /// use moqp::{MoQSession, RequestId};
    ///
    /// fn subscribe(session: &mut MoQSession, now: Instant) -> Result<(), RequestError> {
    ///     let track = FullTrackName::new(TrackNamespace::new(["clock"]), "date");
    ///     let request = SubscribeRequest::new(track);
    ///     // The answer follows as an event for `RequestId::Local(0)`.
    ///     session.at(now).subscribe(RequestId::Local(0), request)?;
    ///     Ok(())
    /// }
    /// ```
    pub fn at(&mut self, now: Instant) -> SessionAt<'_> {
        SessionAt { session: self, now }
    }
}

impl SessionAt<'_> {
    fn request<T>(
        &mut self,
        request_id: RequestId,
        message: ControlMessage,
    ) -> Result<Poll<T>, RequestError> {
        let command = Command::Control {
            request_id,
            message,
        };
        self.session.handle_event(Timed::new(self.now, command))?;
        Ok(Poll::Pending)
    }
}

impl TrackConsumer for SessionAt<'_> {
    fn consume(&mut self, request_id: RequestId, item: TrackItem) -> Result<(), Error> {
        let data = TrackData::new(request_id, item);
        self.session.handle_write(Timed::new(self.now, data))
    }
}

impl Publisher for SessionAt<'_> {
    fn subscribe(&mut self, request_id: RequestId, request: SubscribeRequest) -> SubscribeResult {
        self.request(request_id, ControlMessage::Subscribe(request))
    }
    fn fetch(&mut self, request_id: RequestId, request: Fetch) -> FetchResult {
        self.request(request_id, ControlMessage::Fetch(request))
    }
    fn track_status(&mut self, request_id: RequestId, request: TrackStatus) -> TrackStatusResult {
        self.request(request_id, ControlMessage::TrackStatus(request))
    }
    fn subscribe_namespace(
        &mut self,
        request_id: RequestId,
        request: SubscribeNamespace,
    ) -> SubscribeNamespaceResult {
        self.request(request_id, ControlMessage::SubscribeNamespace(request))
    }
    fn subscribe_tracks(
        &mut self,
        request_id: RequestId,
        request: SubscribeTracks,
    ) -> SubscribeTracksResult {
        self.request(request_id, ControlMessage::SubscribeTracks(request))
    }
}

impl Subscriber for SessionAt<'_> {
    fn publish(&mut self, request_id: RequestId, request: PublishRequest) -> PublishResult {
        self.request(request_id, ControlMessage::Publish(request))
    }
    fn publish_namespace(
        &mut self,
        request_id: RequestId,
        request: PublishNamespace,
    ) -> PublishNamespaceResult {
        self.request(request_id, ControlMessage::PublishNamespace(request))
    }
}
