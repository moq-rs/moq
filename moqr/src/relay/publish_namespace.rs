//! PUBLISH_NAMESPACE, and which publisher gets the request for a track (4, 7.4).

use moqp::code::RequestErrorCode;
use moqp::message::{ControlMessage, PublishNamespace, PublishNamespaceOk};
use moqp::track::{FullTrackName, TrackNamespace};

use super::peers::Request;
use super::{MoQRelay, RequestKey, SessionId};

impl MoQRelay {
    pub(super) fn is_allowed(&self, namespace: &TrackNamespace) -> bool {
        namespace.starts_with(&self.settings.allowed_namespace_prefix)
    }

    pub(super) fn on_publish_namespace(&mut self, key: RequestKey, request: PublishNamespace) {
        let namespace = request.track_namespace;
        if !self.is_allowed(&namespace) {
            let reason = "this namespace may not be published here";
            let code = RequestErrorCode::UNAUTHORIZED;
            return self.peers.reject(key, code, reason);
        }
        let ok = ControlMessage::PublishNamespaceOk(PublishNamespaceOk::default());
        self.peers.answer(key, ok);
        let what = Request::PublishNamespace(namespace.clone());
        self.peers.set_request(key, what);
        self.namespaces.add_publisher(namespace.clone(), key);
        self.report_namespace(&namespace);
        self.on_new_publisher(&namespace);
    }

    pub(super) fn remove_namespace(&mut self, namespace: &TrackNamespace, key: RequestKey) {
        self.namespaces.remove_publisher(namespace, key);
        self.report_namespace(namespace);
    }

    /// It may have come or gone. Everybody hears of it who wants to.
    fn report_namespace(&mut self, namespace: &TrackNamespace) {
        for (key, has_news) in self.namespaces.check(namespace) {
            self.peers.set_news(key, has_news);
        }
    }

    /// Who may have this track, the best one first. A session is never asked for its own request.
    pub(super) fn publishers_of(&self, name: &FullTrackName, asks: SessionId) -> Vec<SessionId> {
        let mut publishers = self.namespaces.publishers_of(name);
        publishers.retain(|id| *id != asks && self.peers.is_usable(*id));
        publishers
    }
}
