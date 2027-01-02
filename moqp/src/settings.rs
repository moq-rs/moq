//! The limits and timeouts of a session.

use std::time::Duration;

use crate::setters::setters;

/// The limits and timeouts of a session.
///
/// The defaults fit most applications. A limit exists for everything that a peer could make grow.
///
/// # Memory
///
/// So much can wait in one session at most, whatever the peer does. `P` is the longest piece of
/// data that the transport hands over, a few KiB.
///
/// | For | At most | With the defaults |
/// | --- | --- | --- |
/// | The session | [`per_session_receive`](BufferingThresholds::per_session_receive) of data to be read, and one item more for each open stream | 16 MiB |
/// | | When the connection has ended: [`per_session_receive_at_end`](BufferingThresholds::per_session_receive_at_end) instead. The transport had it before | 128 MiB |
/// | | [`per_session_send`](BufferingThresholds::per_session_send) of data to be sent | 4 MiB |
/// | | Events that the application has to see: 1,024 or 1 MiB, and then one more for each request | 1 MiB |
/// | | Optional events: 1,024 or 1 MiB. The oldest ones are dropped | 1 MiB |
/// | | Datagrams of tracks that are not known yet: 1 MiB | 1 MiB |
/// | Each data stream of the peer | The beginning of an object: twice [`max_object_properties`](Self::max_object_properties) and `P` | 128 KiB and 2 `P` |
/// | Before the setup is complete | Streams that come too early, 100 at most. They take twice `per_session_receive` instead of once, and twice `P` for each | 32 MiB |
/// | Each request, also a new one that waits because the application is behind with its events | Messages that have to wait before they are read: twice 16 KiB and `P` | 32 KiB and 2 `P` |
/// | | The one message that is under way: twice 64 KiB and `P`, instead of the above | 128 KiB and 2 `P` |
/// | | Messages that the peer does not take: 256 KiB, and then one answer for each update that it has sent before | 256 KiB |
/// | Each SUBSCRIBE_NAMESPACE | [`max_namespace_bytes`](Self::max_namespace_bytes) of namespaces | 4 MiB |
///
/// The transport says how many streams the peer may open, and the application how many requests of
/// its own it makes. So a peer that only begins things can reach 1,024 times the values for a
/// stream and for a request, if the transport allows 1,024 of each. Against peers that you do not
/// trust, allow fewer, and make `max_object_properties` smaller: real properties need some hundred
/// bytes. [`Event::Buffered`](crate::Event::Buffered) reports how much of it is there.
///
/// # Examples
///
/// ```
/// use std::time::Duration;
///
/// use moqp::settings::{EventSettings, MoQSettings};
///
/// let settings = MoQSettings::default()
///     .with_setup_timeout(Duration::from_secs(10))
///     .with_events(EventSettings::default().with_stats(true));
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct MoQSettings {
    /// How much data may wait in the session.
    pub buffering_thresholds: BufferingThresholds,
    /// Which optional events the session reports.
    pub events: EventSettings,
    /// How long the SETUPs of both sides may take. The default is 5 seconds.
    pub setup_timeout: Duration,
    /// How long a draining session waits, after its last request, for the peer to receive
    /// everything. The default is 2 seconds.
    pub drain_flush_timeout: Duration,
    /// How long the peer may take to send a request, once it has opened the stream for it. The default
    /// is 30 seconds. After that, the stream is reset, and the session goes on.
    ///
    /// Otherwise a peer could keep all streams for requests open without ever asking for anything.
    ///
    /// The time begins when the setup is complete. It stops if more of the request comes while the
    /// application is behind with its events, because the session does not read it then. When the
    /// session reads it again, **the whole time begins anew,** however much had passed. So a request
    /// can take longer than this, and only an application that takes its events keeps the peer to
    /// it.
    pub request_timeout: Duration,
    /// How long data waits for the message that says which track it belongs to. The default is 2
    /// seconds.
    pub unknown_alias_timeout: Duration,
    /// How many streams with objects may stay open although the application does not take their
    /// data, because it has paused the subscription or has not answered the PUBLISH. The default is
    /// 256.
    ///
    /// They count for all requests together, because the peer may open only so many streams in all.
    /// This number has to be well below that one. If there are more, the oldest ones are given up,
    /// once they have waited for [`unread_stream_timeout`](Self::unread_stream_timeout).
    pub max_unread_streams: usize,
    /// How long a stream has to wait unread before it can be given up. The default is 2 seconds.
    /// See [`max_unread_streams`](Self::max_unread_streams).
    pub unread_stream_timeout: Duration,
    /// How long to wait for streams that are missing after a PUBLISH_DONE. The default is 2
    /// seconds.
    ///
    /// As long as data comes in, on any stream, the missing ones may be behind it, so only the time
    /// after that counts. If the track has a longer delivery timeout, that one applies.
    pub publish_done_stream_count_timeout: Duration,
    /// How long that wait may take in all, whatever comes in. The default is 30 seconds.
    pub max_publish_done_timeout: Duration,
    /// How long a joining FETCH of draft 18 waits for its subscription. The default is 2 seconds.
    pub joining_fetch_timeout: Duration,
    /// How many bytes the namespaces of one SUBSCRIBE_NAMESPACE may take, both those that the peer
    /// has reported and the reports that the peer has not read yet. The default is 4 MiB. If there
    /// are more, the request ends.
    pub max_namespace_bytes: usize,
    /// How many bytes the properties of one object may have, on a stream. The default is 64 KiB. If
    /// there are more, the session closes: the drafts set no limit, and have no other answer.
    ///
    /// They have to be complete before the object can go to the application. Until then, they wait
    /// beyond all other limits, on each open stream of the peer.
    pub max_object_properties: usize,
}

impl Default for MoQSettings {
    fn default() -> Self {
        Self {
            buffering_thresholds: BufferingThresholds::default(),
            events: EventSettings::default(),
            setup_timeout: Duration::from_secs(5),
            drain_flush_timeout: Duration::from_secs(2),
            request_timeout: Duration::from_secs(30),
            unknown_alias_timeout: Duration::from_secs(2),
            max_unread_streams: 256,
            unread_stream_timeout: Duration::from_secs(2),
            publish_done_stream_count_timeout: Duration::from_secs(2),
            max_publish_done_timeout: Duration::from_secs(30),
            joining_fetch_timeout: Duration::from_secs(2),
            max_namespace_bytes: 4 << 20,
            max_object_properties: 64 << 10,
        }
    }
}

/// How many bytes may wait in a session.
///
/// Control messages do not count, and never wait behind data.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct BufferingThresholds {
    /// For one stream: bytes that the application has written, and the transport has not accepted
    /// yet. The default is 64 KiB.
    ///
    /// The stream is blocked at half of it, and the rest is a hard limit. Only a single item that
    /// is larger than half of it can exceed the limit.
    pub per_stream_send: usize,
    /// The same for all streams together. The default is 4 MiB. The second half is for the most
    /// important streams.
    pub per_session_send: usize,
    /// For one stream: bytes that have arrived, and the application has not read yet. The default
    /// is 256 KiB. When it is reached, the transport stops reading the stream.
    ///
    /// Streams of requests stop at 16 KiB already, if their messages have to wait.
    pub per_stream_receive: usize,
    /// The same for one request, with all its streams and datagrams. The default is 256 KiB.
    ///
    /// When it is reached, the transport stops reading the streams of the request until half of it
    /// has been read. Datagrams get lost, because nobody can hold them back.
    pub per_request_receive: usize,
    /// The same for the whole session. The default is 16 MiB.
    ///
    /// A stream with nothing waiting may always read. So each open stream can add one piece of
    /// data to what the limits allow.
    ///
    /// Nobody can hold back a stream that has ended. If the session is full, and a quarter of the
    /// limit or more is from ended streams of requests that are paused or full, the older half of it
    /// is thrown away, for the request that has the most. Its application never sees those streams.
    ///
    /// At the end of the connection, [`per_session_receive_at_end`](Self::per_session_receive_at_end)
    /// counts instead.
    pub per_session_receive: usize,
    /// The same when the connection has ended. The default is 128 MiB. If `per_session_receive` is
    /// more, that counts.
    ///
    /// Nobody can hold back the peer any more then, and the peer may know already that everything has
    /// arrived. So the session takes the rest of the objects from the transport, also of streams
    /// that it has stopped reading. Beyond this limit, it gives up such streams. For the application,
    /// that is as if the peer had reset them, and it may never see those that it has read nothing of.
    ///
    /// The transport has that data in any case, as much as the receive window of the connection
    /// allows. That is 128 MiB with the settings of `moqt`, so nothing gets lost with both defaults. If
    /// you choose a larger window, make this larger as well.
    ///
    /// This is for objects of subscriptions and FETCHes alone. Messages that have to wait, and
    /// streams that come before the setup, keep to their own limits at the end, too, and the rest is
    /// thrown away.
    pub per_session_receive_at_end: usize,
}

impl Default for BufferingThresholds {
    fn default() -> Self {
        Self {
            per_stream_send: 64 << 10,
            per_session_send: 4 << 20,
            per_stream_receive: 256 << 10,
            per_request_receive: 256 << 10,
            per_session_receive: 16 << 20,
            per_session_receive_at_end: 128 << 20,
        }
    }
}

/// Which optional events a session reports. All of them are off by default.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct EventSettings {
    /// Reports [`Event::PublisherStats`](crate::Event::PublisherStats), [`Event::SubscriberStats`](crate::Event::SubscriberStats) and [`Event::Buffered`](crate::Event::Buffered).
    pub stats: bool,
    /// Reports [`Event::Delivered`](crate::Event::Delivered).
    pub delivery: bool,
    /// Reports [`Event::Frame`](crate::Event::Frame).
    pub frames: bool,
}

setters! {
    MoQSettings {
        with_buffering_thresholds(buffering_thresholds: BufferingThresholds),
        with_events(events: EventSettings),
        with_setup_timeout(setup_timeout: Duration),
        with_drain_flush_timeout(drain_flush_timeout: Duration),
        with_request_timeout(request_timeout: Duration),
        with_unknown_alias_timeout(unknown_alias_timeout: Duration),
        with_max_unread_streams(max_unread_streams: usize),
        with_unread_stream_timeout(unread_stream_timeout: Duration),
        with_publish_done_stream_count_timeout(publish_done_stream_count_timeout: Duration),
        with_max_publish_done_timeout(max_publish_done_timeout: Duration),
        with_joining_fetch_timeout(joining_fetch_timeout: Duration),
        with_max_namespace_bytes(max_namespace_bytes: usize),
        with_max_object_properties(max_object_properties: usize),
    }
    BufferingThresholds {
        with_per_stream_send(per_stream_send: usize),
        with_per_session_send(per_session_send: usize),
        with_per_stream_receive(per_stream_receive: usize),
        with_per_request_receive(per_request_receive: usize),
        with_per_session_receive(per_session_receive: usize),
        with_per_session_receive_at_end(per_session_receive_at_end: usize),
    }
    EventSettings {
        with_stats(stats: bool),
        with_delivery(delivery: bool),
        with_frames(frames: bool),
    }
}
