//! SUBSCRIBE_NAMESPACE, NAMESPACE and NAMESPACE_DONE (9.15 to 9.17), from both sides.

use super::bidi_stream_control::{Track, TrackSettings, check_our_tokens};
use super::namespaces::{Namespaces, check_published_namespace, join};
use super::request_stream::RequestStream;
use super::{MoQSession, api_error};
use crate::code::ResetStreamErrorCode;
use crate::framer::{Frame, FrameType};
use crate::message::{
    ControlMessage, Namespace, NamespaceDone, SubscribeNamespace, SubscribeNamespaceOk,
};
use crate::stats::MoQStatsEvent;
use crate::track::TrackNamespace;
use crate::{Error, Event, RequestId};

const KIND: FrameType = FrameType::SubscribeNamespace;
const TOO_LONG: &str = "with its prefix, the namespace is too long";

impl MoQSession {
    // --- We subscribe

    pub(super) fn subscribe_namespace(
        &mut self,
        request_id: RequestId,
        subscribe_namespace: SubscribeNamespace,
    ) -> Result<(), Error> {
        self.check_new_request(request_id)?;
        check_our_tokens(&subscribe_namespace.auth_tokens)?;
        let prefix = subscribe_namespace.track_namespace_prefix.clone();
        self.check_our_prefix(KIND, &prefix, None)?;
        let frame = Frame::SubscribeNamespace {
            request_id: self.requests.next_wire_id(),
            subscribe_namespace,
        };
        let none = TrackSettings::without_data();
        self.send_namespace_request(request_id, KIND, prefix, none, frame)
    }

    pub(super) fn on_subscribe_namespace_ok(
        &mut self,
        request_id: RequestId,
        ok: SubscribeNamespaceOk,
    ) {
        let success = MoQStatsEvent::SubscribeNamespaceSuccess;
        let ok = ControlMessage::SubscribeNamespaceOk(ok);
        self.on_namespace_request_ok(request_id, ok, success);
    }

    /// A namespace that is there already is no violation in the drafts, so the application gets
    /// it again.
    pub(super) fn on_namespace(&mut self, request_id: RequestId, namespace: Namespace) {
        let limit = self.context.settings().max_namespace_bytes;
        let Some((prefix, namespaces)) = self.namespaces(request_id) else {
            return;
        };
        let Some(full) = join(prefix, &namespace.track_namespace_suffix, &[]) else {
            return self.violation(TOO_LONG);
        };
        namespaces.insert(full);
        if namespaces.bytes() > limit {
            let code = ResetStreamErrorCode::EXCESSIVE_LOAD;
            self.emit_cancel(request_id, code);
            return self.abandon_request(request_id, code);
        }
        self.emit(Event::Control {
            request_id,
            message: ControlMessage::Namespace(namespace),
        });
    }

    pub(super) fn on_namespace_done(&mut self, request_id: RequestId, done: NamespaceDone) {
        let Some((prefix, namespaces)) = self.namespaces(request_id) else {
            return;
        };
        let full = prefix.join(&done.track_namespace_suffix);
        if !namespaces.remove(&full) {
            return self.violation("a NAMESPACE_DONE without its NAMESPACE");
        }
        self.emit(Event::Control {
            request_id,
            message: ControlMessage::NamespaceDone(done),
        });
    }

    fn namespaces(&mut self, request_id: RequestId) -> Option<(&TrackNamespace, &mut Namespaces)> {
        let request = self.requests.get_mut(request_id)?;
        match &mut request.track {
            Track::Namespaces(namespaces) => {
                Some((&request.full_track_name.track_namespace, namespaces))
            }
            _ => None,
        }
    }

    // --- The peer subscribes

    pub(super) fn on_subscribe_namespace(
        &mut self,
        stream: RequestStream,
        wire_id: u64,
        subscribe_namespace: SubscribeNamespace,
    ) {
        if !self.check_peer_tokens(&subscribe_namespace.auth_tokens) {
            return;
        }
        let prefix = subscribe_namespace.track_namespace_prefix.clone();
        if let Err(error) = self.check_peer_prefix(KIND, &prefix, None) {
            return self.reject_request(stream, KIND, error);
        }
        let message = ControlMessage::SubscribeNamespace(subscribe_namespace);
        let none = TrackSettings::without_data();
        self.add_namespace_request(stream, wire_id, KIND, prefix, none, message);
    }

    pub(super) fn subscribe_namespace_ok(
        &mut self,
        request_id: RequestId,
        ok: SubscribeNamespaceOk,
    ) -> Result<(), Error> {
        let success = MoQStatsEvent::SubscribeNamespaceSuccess;
        let frame = Frame::SubscribeNamespaceOk(ok);
        self.accept_namespace_request(request_id, KIND, frame, success)
    }

    /// Other implementations close the session if a namespace comes twice, so we do not send
    /// that.
    pub(super) fn namespace(
        &mut self,
        request_id: RequestId,
        namespace: Namespace,
    ) -> Result<(), Error> {
        let prefix = self.check_report(request_id, KIND)?;
        let full = join(prefix, &namespace.track_namespace_suffix, &[]);
        let full = full.ok_or(api_error(TOO_LONG))?;
        check_published_namespace(&full)?;
        let message = self.encode_on_request(request_id, Frame::Namespace(namespace))?;
        if let Some((_, namespaces)) = self.namespaces(request_id)
            && !namespaces.insert(full)
        {
            return Err(api_error("this namespace is reported already"));
        }
        self.queue_report(request_id, message);
        Ok(())
    }

    pub(super) fn namespace_done(
        &mut self,
        request_id: RequestId,
        done: NamespaceDone,
    ) -> Result<(), Error> {
        let prefix = self.check_report(request_id, KIND)?;
        let full = prefix.join(&done.track_namespace_suffix);
        let message = self.encode_on_request(request_id, Frame::NamespaceDone(done))?;
        if let Some((_, namespaces)) = self.namespaces(request_id)
            && !namespaces.remove(&full)
        {
            return Err(api_error("this namespace is not reported"));
        }
        self.queue_report(request_id, message);
        Ok(())
    }
}
