//! How the peer changes a request that is open.

use std::future::poll_fn;
use std::sync::Arc;

use moqp::RequestId;
use moqp::message::RequestUpdate;

use super::IncomingRequest;
use super::state::{Handle, MoQTSessionRef};
use crate::Error;

/// The updates of one request, from the method `take_updates` of its handle.
///
/// It does not borrow the handle. So one task can wait for both, and another task can have it.
///
/// Each update wants an answer: [`accept`](IncomingRequest::accept) or
/// [`reject`](IncomingRequest::reject) it. Dropping it refuses it. The peer gets the answers in the
/// order of its updates.
///
/// # Nobody reads them
///
/// An update that nobody has read waits. The session has room for a number of events, and when that
/// is used up, a request with an unread update is not read any further. So whoever waits for the
/// answer to an update of their own has to read those of the peer as well. That can only happen
/// with a PUBLISH, where both sides may send them:
///
/// ```no_run
/// # use moqt::proto::parameter::RequestUpdateParameters;
/// # use moqt::{Error, SubscriptionHandle};
/// # async fn change(mut track: SubscriptionHandle) -> Result<(), Error> {
/// # let params = RequestUpdateParameters::default();
/// let mut updates = track.take_updates()?;
/// let mut answer = std::pin::pin!(track.request_update(params));
/// let ok = loop {
///     tokio::select! {
///         ok = &mut answer => break ok?,
///         Ok(Some(update)) = updates.next() => update.accept(Default::default())?,
///     }
/// };
/// # Ok(())
/// # }
/// ```
///
/// To drop the future of `request_update` does not help: the update is on its way, and its answer
/// still comes.
///
/// # Dropping it
///
/// Then the session refuses all updates with `NOT_SUPPORTED`, those that wait and those that follow.
/// **That can end the request,** depending on the draft and on what was requested. So keep this as
/// long as the handle, and only drop the future of [`next`](Self::next), as a `select!` does.
#[derive(Debug)]
#[must_use = "without it, all updates are refused"]
pub struct RequestUpdates {
    /// Not a `Handle`: this does not keep the session alive.
    inner: Arc<MoQTSessionRef>,
    request_id: RequestId,
}

impl RequestUpdates {
    pub(super) fn take(handle: &Handle, request_id: RequestId) -> Result<Self, Error> {
        handle.handles(|handles, _| handles.take_updates(request_id))?;
        let inner = handle.inner().clone();
        Ok(Self { inner, request_id })
    }

    /// Waits for the next one. Returns `None` when the request is over, or its handle is gone.
    ///
    /// If the future is dropped, nothing is lost.
    ///
    /// # Errors
    ///
    /// Why the session has ended.
    pub async fn next(&mut self) -> Result<Option<IncomingRequest<RequestUpdate>>, Error> {
        let request_id = self.request_id;
        let next = poll_fn(|cx| {
            self.inner
                .handles(|handles, core| handles.poll_update(core, request_id, cx))
        });
        let Some((update_id, update)) = next.await? else {
            return Ok(None);
        };
        let handle = Handle::new(self.inner.clone());
        Ok(Some(IncomingRequest::update(&handle, update_id, update)))
    }
}

/// From now on, the session refuses all updates.
impl Drop for RequestUpdates {
    fn drop(&mut self) {
        self.inner
            .handles(|handles, core| handles.drop_updates(core, self.request_id));
    }
}
