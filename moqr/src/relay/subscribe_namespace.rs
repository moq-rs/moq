//! SUBSCRIBE_NAMESPACE: who wants to know which namespaces there are (7.4).

use moqp::Command;
use moqp::message::{ControlMessage, RequestUpdateOk, SubscribeNamespace, SubscribeNamespaceOk};
use moqp::parameter::RequestUpdateParameters;

use super::peers::Request;
use super::{MoQRelay, RequestKey, SessionMessage, control};

impl MoQRelay {
    pub(super) fn on_subscribe_namespace(&mut self, key: RequestKey, request: SubscribeNamespace) {
        let ok = ControlMessage::SubscribeNamespaceOk(SubscribeNamespaceOk::default());
        self.peers.answer(key, ok);
        self.peers.set_request(key, Request::SubscribeNamespace);
        let prefix = request.track_namespace_prefix;
        self.namespaces.subscribe(key, prefix);
        self.peers.set_news(key, self.namespaces.has_news(key));
    }

    pub(super) fn on_namespace_update(
        &mut self,
        update: RequestKey,
        key: RequestKey,
        params: RequestUpdateParameters,
    ) {
        let ok = ControlMessage::RequestUpdateOk(RequestUpdateOk::default());
        self.peers.answer(update, ok);
        if let Some(prefix) = params.track_namespace_prefix {
            self.namespaces.subscribe(key, prefix);
            self.peers.set_news(key, self.namespaces.has_news(key));
        }
    }

    /// What comes next for this subscriber, if there is something.
    pub(super) fn poll_news(&mut self, key: RequestKey) -> Option<SessionMessage<Command>> {
        let message = self.namespaces.poll_news(key);
        self.peers.set_news(key, self.namespaces.has_news(key));
        Some(SessionMessage::new(key.0, control(key.1, message?)))
    }
}
