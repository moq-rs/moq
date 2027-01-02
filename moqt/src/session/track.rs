//! What a request with a handle has to remember. Updates and data wait in the core.

use std::task::Waker;

use moqp::code::ResetStreamErrorCode;
use moqp::message::{ControlMessage, Goaway, PublishStateNotify};
use moqp::track::TrackNamespace;
use moqp::{MoQPublishError, RequestId};

use super::reports::Reports;
use super::request_notices::RequestNotice;
use super::wakes::Wakes;
use crate::Error;

/// Any request with a handle, on either side.
#[derive(Debug, Default)]
pub(super) struct Track {
    /// We fetch it. Then it ends with its only stream.
    pub(super) is_fetch: bool,
    /// The application has got the last item, or has sent the only stream of a FETCH.
    pub(super) is_done: bool,
    /// Waits for data, for reports or for the end.
    pub(super) reader: Option<Waker>,
    pub(super) updates: Receiver,
    pub(super) notices: Notices,

    /// The peer has ended the request.
    pub(super) cancelled: Option<ResetStreamErrorCode>,
    /// It has done so in good order, which only requests about namespaces have.
    pub(super) is_finished: bool,
    /// Of a SUBSCRIBE_NAMESPACE or a SUBSCRIBE_TRACKS of ours.
    pub(super) reports: Reports,
}

impl Track {
    /// For a request of ours. `None`: it is an update.
    pub(super) fn for_request(message: &ControlMessage) -> Option<Self> {
        let mut track = Self::default();
        match message {
            ControlMessage::Subscribe(_)
            | ControlMessage::Publish(_)
            | ControlMessage::PublishNamespace(_) => {}
            ControlMessage::Fetch(_) => track.is_fetch = true,
            ControlMessage::SubscribeNamespace(subscribe) => {
                track.reports = Reports::new(subscribe.track_namespace_prefix.clone());
            }
            ControlMessage::SubscribeTracks(subscribe) => {
                track.reports = Reports::new(subscribe.track_namespace_prefix.clone());
            }
            _ => return None,
        }
        Some(track)
    }

    /// Nothing more comes from the peer, and not just because the whole session is over.
    pub(super) fn has_ended(&self, is_session_over: bool) -> bool {
        let of_session = ResetStreamErrorCode::SESSION_CLOSED;
        let is_cancelled = |code| !is_session_over || code != of_session;
        self.is_done || self.cancelled.is_some_and(is_cancelled)
    }

    fn waiting(&mut self) -> [&mut Option<Waker>; 3] {
        let Self {
            reader,
            updates,
            notices,
            ..
        } = self;
        [reader, &mut updates.waker, &mut notices.receiver.waker]
    }

    pub(super) fn wake_all(&mut self, wakes: &mut Wakes) {
        for waker in self.waiting() {
            wakes.wake(waker);
        }
    }

    /// The handle goes, and with it everything that the two receivers could still get.
    pub(super) fn retire(mut self, wakes: &mut Wakes) {
        wakes.retire(self.reader.take());
        self.wake_all(wakes);
    }

    /// The application has got the last item.
    pub(super) fn set_done(&mut self, wakes: &mut Wakes) {
        self.is_done = true;
        wakes.wake(&mut self.updates.waker);
        wakes.wake(&mut self.notices.receiver.waker);
    }
}

/// `RequestUpdates` or `RequestNotices`, of which there is only one for each request.
#[derive(Debug, Default)]
pub(super) struct Receiver {
    state: ReceiverState,
    pub(super) waker: Option<Waker>,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum ReceiverState {
    #[default]
    WithHandle,
    Taken,
    Dropped,
}

impl Receiver {
    /// `taken`: what to say if somebody has it.
    pub(super) fn take(&mut self, taken: &'static str) -> Result<(), Error> {
        if self.state != ReceiverState::WithHandle {
            return Err(Error::Api(MoQPublishError::ApiError(taken).into()));
        }
        self.state = ReceiverState::Taken;
        Ok(())
    }

    pub(super) fn drop(&mut self, wakes: &mut Wakes) {
        self.state = ReceiverState::Dropped;
        wakes.retire(self.waker.take());
    }

    /// Nobody will ever look.
    pub(super) fn is_dropped(&self) -> bool {
        self.state == ReceiverState::Dropped
    }
}

/// What the peer says about one request, and nobody has looked at yet.
#[derive(Debug, Default)]
pub(super) struct Notices {
    pub(super) receiver: Receiver,
    goaway: Option<Goaway>,
    state: Option<PublishStateNotify>,
}

impl Notices {
    /// There is at most one GOAWAY. What a newer PUBLISH_STATE_NOTIFY does not mention has not
    /// changed.
    pub(super) fn push(&mut self, notice: RequestNotice, wakes: &mut Wakes) {
        if self.receiver.is_dropped() {
            return;
        }
        match notice {
            RequestNotice::Goaway(goaway) => self.goaway = Some(goaway),
            RequestNotice::PublishStateNotify(new) => {
                let state = self.state.get_or_insert_default();
                state.largest = new.largest.or(state.largest);
                state.forward = new.forward.or(state.forward);
                state.filter = new.filter.or(state.filter);
            }
        }
        wakes.wake(&mut self.receiver.waker);
    }

    pub(super) fn pop(&mut self) -> Option<RequestNotice> {
        let goaway = self.goaway.take().map(RequestNotice::Goaway);
        goaway.or_else(|| self.state.take().map(RequestNotice::PublishStateNotify))
    }

    pub(super) fn drop(&mut self, wakes: &mut Wakes) {
        self.receiver.drop(wakes);
        (self.goaway, self.state) = (None, None);
    }
}

/// One of our requests or updates that waits for its answer.
#[derive(Debug, Default)]
pub(super) struct Answer {
    pub(super) message: Option<ControlMessage>,
    pub(super) waker: Option<Waker>,
    /// Nobody waits any more, but it still comes.
    pub(super) is_abandoned: bool,
    /// If it is an update: the request.
    pub(super) updates: Option<RequestId>,
    /// The prefix of that one from the answer on.
    pub(super) new_prefix: Option<TrackNamespace>,
}
