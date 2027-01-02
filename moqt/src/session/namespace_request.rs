//! What all handles of requests about namespaces have in common.

use std::future::poll_fn;

use moqp::code::ResetStreamErrorCode;
use moqp::message::{ControlMessage, Goaway, RequestUpdateOk};
use moqp::parameter::RequestUpdateParameters;
use moqp::track::TrackNamespace;
use moqp::{Command, RequestId};

use super::reports::Report;
use super::state::Handle;
use super::subscription_handle::{answer, request_update};
use super::{RequestNotices, RequestUpdates};
use crate::Error;

/// What all handles of requests about namespaces have in common. If it is dropped, the request
/// ends with a reset.
#[derive(Debug)]
pub(super) struct NamespaceRequest {
    handle: Handle,
    pub(super) request_id: RequestId,
    dropped: ResetStreamErrorCode,
}

impl NamespaceRequest {
    pub(super) fn ours(handle: Handle, request_id: RequestId) -> Self {
        Self {
            handle,
            request_id,
            dropped: ResetStreamErrorCode::CANCELLED,
        }
    }

    pub(super) fn of_peer(handle: Handle, request_id: RequestId) -> Self {
        Self {
            handle,
            request_id,
            dropped: ResetStreamErrorCode::INTERNAL_ERROR,
        }
    }

    pub(super) async fn wait_for_ok(&self) -> Result<ControlMessage, Error> {
        answer(&self.handle, self.request_id).await
    }

    pub(super) async fn next_report(&self) -> Result<Option<Report>, Error> {
        let request_id = self.request_id;
        poll_fn(|cx| {
            self.handle
                .handles(|handles, core| handles.poll_report(core, request_id, cx))
        })
        .await
    }

    pub(super) async fn closed(&self) -> Result<Option<ResetStreamErrorCode>, Error> {
        let request_id = self.request_id;
        poll_fn(|cx| {
            self.handle
                .handles(|handles, core| handles.poll_ended(core, request_id, cx))
        })
        .await
    }

    pub(super) fn report(
        &self,
        namespace: &TrackNamespace,
        message: impl FnOnce(TrackNamespace) -> ControlMessage,
    ) -> Result<(), Error> {
        let request_id = self.request_id;
        self.handle
            .handles(|handles, core| handles.report_name(core, request_id, namespace, message))
    }

    pub(super) async fn request_update(
        &self,
        params: RequestUpdateParameters,
    ) -> Result<RequestUpdateOk, Error> {
        request_update(&self.handle, self.request_id, params).await
    }

    pub(super) fn take_notices(&self) -> Result<RequestNotices, Error> {
        RequestNotices::take(&self.handle, self.request_id)
    }

    pub(super) fn take_updates(&self) -> Result<RequestUpdates, Error> {
        RequestUpdates::take(&self.handle, self.request_id)
    }

    pub(super) fn goaway(&self, goaway: Goaway) -> Result<(), Error> {
        let request_id = self.request_id;
        self.handle
            .handles(|handles, core| handles.goaway(core, request_id, goaway))
    }

    /// It is no error if the peer was faster.
    pub(super) fn finish(self) -> Result<(), Error> {
        let request_id = self.request_id;
        let code = None;
        let finish = Command::Cancel { request_id, code };
        self.handle
            .handles(|handles, core| handles.answer(core, request_id, finish))
    }

    pub(super) fn cancel(mut self, code: ResetStreamErrorCode) {
        self.dropped = code;
    }
}

impl Drop for NamespaceRequest {
    fn drop(&mut self) {
        let request_id = self.request_id;
        let code = Some(self.dropped);
        let command = Command::Cancel { request_id, code };
        self.handle
            .handles(|handles, core| handles.drop_track(core, request_id, Some(command)));
    }
}
