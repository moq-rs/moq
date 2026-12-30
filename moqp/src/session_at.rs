use std::task::Poll;
use std::time::Instant;

use sansio::Protocol;

use crate::{
    Command, ControlMessage, Error, Fetch, FetchResult, MoQSession, PublishNamespace,
    PublishNamespaceResult, PublishRequest, PublishResult, Publisher, RequestError, RequestId,
    SubscribeNamespace, SubscribeNamespaceResult, SubscribeRequest, SubscribeResult,
    SubscribeTracks, SubscribeTracksResult, Subscriber, Timed, TrackConsumer, TrackData, TrackItem,
    TrackStatus, TrackStatusResult,
};

/// A session at one moment. It implements all three traits, so a session can stand wherever an
/// application or a filter can.
///
/// The answer to a request is always `Pending`: it follows as an event. An error means that the
/// request was not sent.
#[derive(Debug)]
pub struct SessionAt<'a> {
    session: &'a mut MoQSession,
    now: Instant,
}

impl MoQSession {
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
