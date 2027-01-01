//! PUBLISH_NAMESPACE (9.14), from both sides. Whoever has sent it withdraws it with a reset.

use super::MoQSession;
use super::bidi_stream_control::{TrackSettings, check_our_tokens};
use super::namespaces::check_published_namespace;
use crate::codec::MoQControlCodec;
use crate::framer::{Frame, FrameType};
use crate::{
    ControlMessage, Error, MoQStatsEvent, PublishNamespace, PublishNamespaceOk, RequestId, StreamId,
};

const KIND: FrameType = FrameType::PublishNamespace;

impl MoQSession {
    pub(super) fn publish_namespace(
        &mut self,
        request_id: RequestId,
        publish_namespace: PublishNamespace,
    ) -> Result<(), Error> {
        self.check_new_request(request_id)?;
        check_our_tokens(&publish_namespace.auth_tokens)?;
        let namespace = publish_namespace.track_namespace.clone();
        check_published_namespace(&namespace)?;
        let frame = Frame::PublishNamespace {
            request_id: self.next_request_id,
            publish_namespace,
        };
        let none = TrackSettings::without_data();
        self.send_namespace_request(request_id, KIND, namespace, none, frame)
    }

    pub(super) fn on_publish_namespace(
        &mut self,
        stream_id: StreamId,
        wire_id: u64,
        codec: MoQControlCodec,
        fin: bool,
        publish_namespace: PublishNamespace,
    ) {
        if self.check_peer_tokens(&publish_namespace.auth_tokens) {
            let namespace = publish_namespace.track_namespace.clone();
            let message = ControlMessage::PublishNamespace(publish_namespace);
            let none = TrackSettings::without_data();
            self.add_namespace_request(
                stream_id, wire_id, codec, fin, KIND, namespace, none, message,
            );
        }
    }

    pub(super) fn publish_namespace_ok(
        &mut self,
        request_id: RequestId,
        ok: PublishNamespaceOk,
    ) -> Result<(), Error> {
        let success = MoQStatsEvent::PublishNamespaceSuccess;
        self.accept_namespace_request(request_id, KIND, Frame::PublishNamespaceOk(ok), success)
    }

    pub(super) fn on_publish_namespace_ok(
        &mut self,
        request_id: RequestId,
        ok: PublishNamespaceOk,
    ) {
        if let Some(request) = self.requests.get(&request_id) {
            let latency = self.context.now().saturating_duration_since(request.since);
            self.stats(request_id, MoQStatsEvent::PublishNamespaceLatency(latency));
        }
        let success = MoQStatsEvent::PublishNamespaceSuccess;
        self.on_namespace_request_ok(request_id, ControlMessage::PublishNamespaceOk(ok), success);
    }
}
