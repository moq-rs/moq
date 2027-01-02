//! How much memory an event or a command holds.
//!
//! This is what the peer has filled it with. A list of many short fields takes more than its bytes,
//! so each entry counts with its own size.

use bytes::Bytes;

use crate::filter::RangeFilter;
use crate::message::{ControlMessage, RequestError, Setup};
use crate::parameter::{
    AuthToken, FillParameters, RequestUpdateParameters, SubscribeParameters,
    SubscribeTracksParameters,
};
use crate::track::{FullTrackName, TrackNamespace};
use crate::{Command, Event};

pub(crate) fn event_bytes(event: &Event) -> usize {
    match event {
        Event::Setup(setup) => setup_bytes(setup),
        Event::Control { message, .. } => message_bytes(message),
        Event::Goaway(goaway) => goaway.new_session_uri.len(),
        Event::Frame { message, .. } => message.len(),
        Event::Cancel { .. }
        | Event::FlowControl { .. }
        | Event::DeliveryCancelled { .. }
        | Event::Delivered { .. }
        | Event::PublisherStats { .. }
        | Event::SubscriberStats { .. }
        | Event::Buffered { .. }
        | Event::Lost { .. }
        | Event::Closed { .. } => 0,
    }
}

impl Command {
    /// Returns how many bytes the command counts while it waits somewhere: itself, and the names,
    /// texts and tokens in it.
    ///
    /// # Examples
    ///
    /// ```
    /// use moqp::{Command, RequestId};
    ///
    /// let request_id = RequestId::Peer(0);
    /// let cancel = Command::Cancel { request_id, code: None };
    /// assert_eq!(cancel.buffered_size(), size_of::<Command>());
    /// ```
    pub fn buffered_size(&self) -> usize {
        // Without a wildcard: whoever adds a command has to think about its size.
        let more = match self {
            Self::Control { message, .. } => message_bytes(message),
            Self::Goaway(goaway) => goaway.new_session_uri.len(),
            Self::Close { reason, .. } => reason.len(),
            Self::Cancel { .. }
            | Self::SubgroupComplete { .. }
            | Self::FlowControl { .. }
            | Self::Drain => 0,
        };
        size_of::<Self>() + more
    }
}

fn message_bytes(message: &ControlMessage) -> usize {
    use ControlMessage as Message;
    match message {
        Message::Subscribe(subscribe) => {
            track_bytes(&subscribe.full_track_name) + subscribe_bytes(&subscribe.params)
        }
        Message::Publish(publish) => {
            track_bytes(&publish.full_track_name)
                + tokens_bytes(&publish.params.auth_tokens)
                + publish.extensions.len()
        }
        Message::Fetch(fetch) => {
            track_bytes(&fetch.full_track_name)
                + filters_bytes(&fetch.params.range_filters)
                + tokens_bytes(&fetch.params.auth_tokens)
        }
        Message::TrackStatus(status) => {
            track_bytes(&status.full_track_name) + tokens_bytes(&status.params.auth_tokens)
        }
        Message::PublishNamespace(publish) => {
            namespace_bytes(&publish.track_namespace) + tokens_bytes(&publish.auth_tokens)
        }
        Message::SubscribeNamespace(subscribe) => {
            namespace_bytes(&subscribe.track_namespace_prefix)
                + tokens_bytes(&subscribe.auth_tokens)
        }
        Message::SubscribeTracks(subscribe) => {
            namespace_bytes(&subscribe.track_namespace_prefix)
                + subscribe_tracks_bytes(&subscribe.params)
        }
        Message::RequestUpdate(update) => update_bytes(&update.params),
        Message::SubscribeOk(ok) => ok.extensions.len(),
        Message::FetchOk(ok) => ok.extensions.len(),
        Message::TrackStatusOk(ok) => ok.track_properties.len(),
        Message::RequestError(error) => error_bytes(error),
        Message::Namespace(namespace) => namespace_bytes(&namespace.track_namespace_suffix),
        Message::NamespaceDone(done) => namespace_bytes(&done.track_namespace_suffix),
        Message::PublishBlocked(blocked) => {
            namespace_bytes(&blocked.track_namespace_suffix) + blocked.track_name.len()
        }
        Message::Goaway(goaway) => goaway.new_session_uri.len(),
        Message::PublishOk(_)
        | Message::PublishNamespaceOk(_)
        | Message::SubscribeNamespaceOk(_)
        | Message::SubscribeTracksOk(_)
        | Message::RequestUpdateOk(_)
        | Message::PublishStateNotify(_) => 0,
    }
}

fn setup_bytes(setup: &Setup) -> usize {
    let texts = [&setup.path, &setup.authority, &setup.moqt_implementation];
    let texts = texts.into_iter().flatten().map(String::len);
    texts.sum::<usize>() + tokens_bytes(&setup.auth_tokens)
}

fn subscribe_bytes(params: &SubscribeParameters) -> usize {
    params.fill.as_ref().map_or(0, fill_bytes)
        + filters_bytes(&params.range_filters)
        + tokens_bytes(&params.auth_tokens)
}

fn subscribe_tracks_bytes(params: &SubscribeTracksParameters) -> usize {
    params.fill.as_ref().map_or(0, fill_bytes)
        + filters_bytes(&params.range_filters)
        + tokens_bytes(&params.auth_tokens)
}

fn update_bytes(params: &RequestUpdateParameters) -> usize {
    params.fill.as_ref().map_or(0, fill_bytes)
        + params
            .track_namespace_prefix
            .as_ref()
            .map_or(0, namespace_bytes)
        + filters_bytes(&params.range_filters)
        + tokens_bytes(&params.auth_tokens)
}

fn fill_bytes(fill: &FillParameters) -> usize {
    filters_bytes(&fill.range_filters)
}

fn error_bytes(error: &RequestError) -> usize {
    let redirect = error.redirect.as_ref().map_or(0, |redirect| {
        size_of_val(&**redirect)
            + redirect.connect_uri.len()
            + track_bytes(&redirect.full_track_name)
    });
    error.reason_phrase.len() + redirect
}

fn track_bytes(name: &FullTrackName) -> usize {
    namespace_bytes(&name.track_namespace) + name.track_name.len()
}

fn namespace_bytes(namespace: &TrackNamespace) -> usize {
    let fields = namespace.0.iter();
    fields.map(|field| size_of::<Bytes>() + field.len()).sum()
}

fn filters_bytes(filters: &[RangeFilter]) -> usize {
    let filters = filters.iter();
    filters
        .map(|filter| size_of::<RangeFilter>() + filter.value.len())
        .sum()
}

fn tokens_bytes(tokens: &[AuthToken]) -> usize {
    let value = |token: &AuthToken| match token {
        AuthToken::Register { token_value, .. } | AuthToken::UseValue { token_value, .. } => {
            token_value.len()
        }
        AuthToken::Delete { .. } | AuthToken::UseAlias { .. } => 0,
    };
    let tokens = tokens.iter();
    tokens
        .map(|token| size_of::<AuthToken>() + value(token))
        .sum()
}
