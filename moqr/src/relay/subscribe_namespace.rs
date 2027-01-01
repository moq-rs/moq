//! SUBSCRIBE_NAMESPACE: who wants to know which namespaces there are (7.4).

use moqp::{
    ControlMessage, RequestUpdateOk, RequestUpdateParameters, SubscribeNamespace,
    SubscribeNamespaceOk,
};

use super::peers::Request;
use super::{MoQRelay, RequestKey};

impl MoQRelay {
    pub(super) fn on_subscribe_namespace(&mut self, key: RequestKey, request: SubscribeNamespace) {
        let ok = ControlMessage::SubscribeNamespaceOk(SubscribeNamespaceOk::default());
        self.peers.answer(key, ok);
        self.peers.set_request(key, Request::SubscribeNamespace);
        let prefix = request.track_namespace_prefix;
        self.namespaces.subscribe(key, prefix);
        self.report_all(key);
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
            self.report_all(key);
        }
    }

    fn report_all(&mut self, key: RequestKey) {
        for message in self.namespaces.news_for(key) {
            self.peers.answer(key, message);
        }
    }
}
