//! What the peer says about one request, apart from its data.

use std::future::poll_fn;
use std::sync::Arc;

use moqp::RequestId;
use moqp::message::{Goaway, PublishStateNotify};

use super::state::{Handle, MoQTSessionRef};
use crate::Error;

/// Something that the peer says about one request, from [`RequestNotices`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum RequestNotice {
    /// We should make this request again somewhere else, and drop the handle. There is at most one
    /// for each request.
    Goaway(Goaway),
    /// The publisher has changed our subscription.
    ///
    /// If more than one came since the last look, this is all of them together: each field has its
    /// newest value. Where a change that was replaced took effect is lost.
    PublishStateNotify(PublishStateNotify),
}

/// What the peer says about one request, from the method `take_notices` of its handle.
///
/// It does not borrow the handle. So one task can wait for both, and another task can have it. What
/// nobody reads takes no room: there is one GOAWAY at most, and changes of the state come together.
///
/// # Examples
///
/// A player that looks at everything in one place. [`RequestUpdates`](crate::RequestUpdates) are the
/// other thing that can come:
///
/// ```no_run
/// # use moqt::{Error, RequestNotice, SubscriptionHandle};
/// # async fn play(mut track: SubscriptionHandle) -> Result<(), Error> {
/// let mut notices = track.take_notices()?;
/// loop {
///     tokio::select! {
///         object = track.next_object() => match object? {
///             Some(object) => println!("{object:?}"),
///             None => return Ok(()),
///         },
///         Ok(Some(notice)) = notices.next() => match notice {
///             RequestNotice::Goaway(_) => return Ok(()), // Subscribe somewhere else.
///             notice => println!("{notice:?}"),
///         },
///     }
/// }
/// # }
/// ```
#[derive(Debug)]
#[must_use = "what the peer says from now on is thrown away"]
pub struct RequestNotices {
    /// Not a `Handle`: this does not keep the session alive.
    inner: Arc<MoQTSessionRef>,
    request_id: RequestId,
}

impl RequestNotices {
    pub(super) fn take(handle: &Handle, request_id: RequestId) -> Result<Self, Error> {
        handle.handles(|handles, _| handles.take_notices(request_id))?;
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
    pub async fn next(&mut self) -> Result<Option<RequestNotice>, Error> {
        let request_id = self.request_id;
        poll_fn(|cx| {
            self.inner
                .handles(|handles, core| handles.poll_notice(core, request_id, cx))
        })
        .await
    }
}

/// From now on, what the peer says is thrown away. The request goes on.
impl Drop for RequestNotices {
    fn drop(&mut self) {
        self.inner
            .handles(|handles, core| handles.drop_notices(core, self.request_id));
    }
}
