//! Publishes the time, as moxygen's `moqdateserver` does.
//!
//! Every minute is a group. Its first object is the date with the hour and the
//! minute, and then one object for each second follows.
//!
//! Without `--relay-url` it is a server, and everybody can subscribe. With it, it is
//! a client that publishes to a relay.

#[path = "../util/mod.rs"]
mod util;

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context, Result, bail};
use bytes::Bytes;
use clap::{Parser, ValueEnum};
use moqt::proto::{
    AbsoluteLocation, BeginSubgroupOptions, Command, ControlMessage, DataStreamId, Error, Event,
    FullTrackName, LocationFilter, MoQSettings, ObjectHeader, ObjectStatus, PublishRequest,
    RequestError, RequestErrorCode, RequestId, RequestUpdateOk, Setup, SubgroupIdFormat,
    SubscribeOk, SubscribeRange, Timed, TrackData, TrackItem, TrackNamespace, Version,
    to_subscribe_range,
};
use moqt::transport::quinn::{QuinnAdapter, server_config, transport_config};
use moqt::{Connection, MoQClient, MoQServer, SessionId, TransportAdapter, UdpHandle, UdpOutput};
use sansio::Protocol;
use tokio::time::sleep_until;

const SECONDS: u64 = 60;

#[derive(Parser)]
struct Args {
    /// Publish to this relay: moqt://host:port/path
    #[arg(long)]
    relay_url: Option<util::Url>,
    /// Trust the certificates in this PEM file (with --relay-url)
    #[arg(long)]
    ca: Option<PathBuf>,
    /// The certificate of the server, as PEM
    #[arg(long)]
    cert: Option<PathBuf>,
    /// The key of the server, as PEM
    #[arg(long)]
    key: Option<PathBuf>,
    /// Where the server listens
    #[arg(long, default_value = "[::]:9667")]
    listen: SocketAddr,
    #[arg(long, value_enum, default_value_t = Mode::Spg)]
    mode: Mode,
    /// Namespace of the track
    #[arg(long, default_value = "moq-date")]
    ns: String,
    /// Versions of the draft, the best one first
    #[arg(long, value_delimiter = ',', default_value = "22,18", value_parser = util::parse_versions)]
    versions: Vec<Version>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum Mode {
    /// Stream per group
    Spg,
    /// Stream per object
    Spo,
    Datagram,
}

/// What `MoQClient` and `MoQServer` have in common for a publisher.
trait Sessions {
    fn write(&mut self, session_id: SessionId, data: TrackData) -> Result<(), Error>;
    fn command(&mut self, session_id: SessionId, command: Command) -> Result<(), Error>;
}

impl<A: TransportAdapter> Sessions for MoQClient<A> {
    fn write(&mut self, _: SessionId, data: TrackData) -> Result<(), Error> {
        self.handle_write(Timed::new(Instant::now(), data))
    }

    fn command(&mut self, _: SessionId, command: Command) -> Result<(), Error> {
        self.handle_event(Timed::new(Instant::now(), command))
    }
}

impl<A: TransportAdapter> Sessions for MoQServer<A> {
    fn write(&mut self, session_id: SessionId, data: TrackData) -> Result<(), Error> {
        self.handle_write(Timed::new(Instant::now(), (session_id, data)))
    }

    fn command(&mut self, session_id: SessionId, command: Command) -> Result<(), Error> {
        self.handle_event(Timed::new(Instant::now(), (session_id, command)))
    }
}

struct Subscriber {
    range: SubscribeRange,
    forward: bool,
    /// The stream of this group is open.
    stream: Option<(u64, DataStreamId)>,
}

struct DatePublisher {
    track: FullTrackName,
    mode: Mode,
    subscribers: BTreeMap<(SessionId, RequestId), Subscriber>,
    /// The last object.
    largest: AbsoluteLocation,
    next_stream: u64,
}

/// The minute since 1970, and the object of this second. Object 0 is the minute
/// itself.
fn now_location() -> AbsoluteLocation {
    let seconds = SystemTime::UNIX_EPOCH
        .elapsed()
        .unwrap_or_default()
        .as_secs();
    AbsoluteLocation::new(seconds / SECONDS, seconds % SECONDS + 1)
}

/// When the next second begins.
fn next_second() -> Instant {
    let now = SystemTime::UNIX_EPOCH.elapsed().unwrap_or_default();
    Instant::now() + Duration::from_secs(1) - Duration::from_nanos(now.subsec_nanos().into())
}

fn payload(location: AbsoluteLocation) -> Bytes {
    if location.object > 0 {
        return Bytes::from((location.object - 1).to_string());
    }
    let seconds = i64::try_from(location.group * SECONDS).unwrap_or_default();
    let minute = chrono::DateTime::from_timestamp(seconds, 0).unwrap_or_default();
    let minute = minute.with_timezone(&chrono::Local);
    Bytes::from(minute.format("%Y-%m-%d %H:%M:").to_string())
}

impl DatePublisher {
    fn new(ns: &str, mode: Mode) -> Self {
        Self {
            track: FullTrackName::new(TrackNamespace::new([ns.to_owned()]), "date"),
            mode,
            subscribers: BTreeMap::new(),
            largest: now_location(),
            next_stream: 0,
        }
    }

    fn add(&mut self, key: (SessionId, RequestId), filter: Option<LocationFilter>, forward: bool) {
        // Without a filter, it begins with the next object.
        let filter = filter.unwrap_or(LocationFilter::NextObject);
        let subscriber = Subscriber {
            range: to_subscribe_range(filter, Some(self.largest)),
            forward,
            stream: None,
        };
        self.subscribers.insert(key, subscriber);
        log::info!("{key:?} subscribes, forward: {forward}");
    }

    fn on_event(
        &mut self,
        sessions: &mut impl Sessions,
        session_id: SessionId,
        event: Event,
    ) -> Result<()> {
        match event {
            Event::Control {
                request_id,
                message,
            } => {
                let key = (session_id, request_id);
                let answer = match message {
                    ControlMessage::Subscribe(subscribe) => {
                        if subscribe.full_track_name == self.track {
                            let params = subscribe.params;
                            self.add(key, params.filter, params.forward.unwrap_or(true));
                            let mut ok = SubscribeOk::default();
                            ok.largest = Some(self.largest);
                            ControlMessage::SubscribeOk(ok)
                        } else {
                            let code = RequestErrorCode::DOES_NOT_EXIST;
                            ControlMessage::RequestError(RequestError::new(code, "no such track"))
                        }
                    }
                    // Our PUBLISH was accepted.
                    ControlMessage::PublishOk(ok) => {
                        self.add(key, ok.params.filter, ok.params.forward.unwrap_or(true));
                        return Ok(());
                    }
                    ControlMessage::RequestUpdate(update) => {
                        let key = (session_id, update.existing_request_id);
                        if let Some(subscriber) = self.subscribers.get_mut(&key) {
                            let params = update.params;
                            if let Some(filter) = params.filter {
                                subscriber.range = to_subscribe_range(filter, Some(self.largest));
                            }
                            subscriber.forward = params.forward.unwrap_or(subscriber.forward);
                            log::info!("{key:?} is updated, forward: {}", subscriber.forward);
                        }
                        let mut ok = RequestUpdateOk::default();
                        ok.largest = Some(self.largest);
                        ControlMessage::RequestUpdateOk(ok)
                    }
                    ControlMessage::RequestError(error) => bail!("refused: {error:?}"),
                    other => {
                        log::warn!("not expected: {other:?}");
                        return Ok(());
                    }
                };
                let command = Command::Control {
                    request_id,
                    message: answer,
                };
                sessions.command(session_id, command)?;
            }
            Event::Cancel { request_id, code } => {
                log::info!("{:?} ends: {code:?}", (session_id, request_id));
                self.subscribers.remove(&(session_id, request_id));
            }
            Event::DeliveryCancelled {
                request_id,
                data_stream_id,
                ..
            } => {
                if let Some(subscriber) = self.subscribers.get_mut(&(session_id, request_id)) {
                    subscriber.stream.take_if(|(_, id)| *id == data_stream_id);
                }
            }
            Event::Closed { code, by_peer } => {
                log::info!("{session_id:?} is closed: {code:?}, by the peer: {by_peer}");
                self.subscribers.retain(|(id, _), _| *id != session_id);
            }
            other => log::debug!("{session_id:?}: {other:?}"),
        }
        Ok(())
    }

    /// Publishes the seconds that have passed until now.
    fn on_second(&mut self, sessions: &mut impl Sessions, now: AbsoluteLocation) {
        while self.largest < now {
            // The last object of a group only says that it has ended.
            self.largest = if self.largest.object > SECONDS {
                AbsoluteLocation::new(self.largest.group + 1, 0)
            } else {
                AbsoluteLocation::new(self.largest.group, self.largest.object + 1)
            };
            self.publish(sessions, self.largest);
        }
    }

    fn publish(&mut self, sessions: &mut impl Sessions, location: AbsoluteLocation) {
        for (&(session_id, request_id), subscriber) in &mut self.subscribers {
            let write = |item| sessions.write(session_id, TrackData::new(request_id, item));
            let next_stream = &mut self.next_stream;
            let result = if subscriber.forward && subscriber.range.contains(location) {
                send_object(self.mode, subscriber, location, next_stream, write)
            } else if let Some((_, data_stream_id)) = subscriber.stream.take() {
                // It does not want the rest.
                let code = moqt::proto::ResetStreamErrorCode::CANCELLED;
                let mut write = write;
                write(TrackItem::Reset {
                    data_stream_id,
                    code,
                })
            } else {
                Ok(())
            };
            if let Err(error) = result {
                log::warn!("{location:?} does not go to {session_id:?}: {error}");
            }
        }
    }
}

fn send_object(
    mode: Mode,
    subscriber: &mut Subscriber,
    location: AbsoluteLocation,
    next_stream: &mut u64,
    mut write: impl FnMut(TrackItem) -> Result<(), Error>,
) -> Result<(), Error> {
    let at = Instant::now();
    let is_last = location.object > SECONDS;
    let mut header = ObjectHeader::new(location.group, location.object);
    let payload = if is_last {
        header.status = ObjectStatus::EndOfGroup;
        Bytes::new()
    } else {
        payload(location)
    };
    if mode == Mode::Datagram {
        return write(TrackItem::Datagram {
            header,
            payload,
            last_in_group: is_last,
            at,
        });
    }

    let subgroup = match mode {
        Mode::Spo => location.object,
        _ => 0,
    };
    header.subgroup = Some(subgroup);
    let open = subscriber.stream;
    let data_stream_id = match open.filter(|(group, _)| *group == location.group) {
        Some((_, data_stream_id)) => data_stream_id,
        None => {
            let data_stream_id = DataStreamId::new(*next_stream);
            *next_stream += 1;
            let mut options = BeginSubgroupOptions::default();
            options.begins_with_first_object = location.object == subgroup;
            write(TrackItem::BeginSubgroup {
                data_stream_id,
                group: location.group,
                subgroup: SubgroupIdFormat::Present(subgroup),
                priority: None,
                options,
            })?;
            subscriber.stream = Some((location.group, data_stream_id));
            data_stream_id
        }
    };
    write(TrackItem::BeginObject {
        data_stream_id,
        header,
        length: payload.len() as u64,
        at,
    })?;
    if !payload.is_empty() {
        write(TrackItem::ObjectPayload {
            data_stream_id,
            payload,
        })?;
    }
    if is_last || mode == Mode::Spo {
        subscriber.stream = None;
        write(TrackItem::EndOfSubgroup { data_stream_id })?;
    }
    Ok(())
}

async fn publish_to_relay(args: &Args, url: &util::Url) -> Result<()> {
    let ca = args.ca.as_ref().context("--ca is missing")?;
    let mut handle = util::connect(url, ca, &args.versions).await?;
    let mut publisher = DatePublisher::new(&args.ns, args.mode);
    let session_id = SessionId::new(0);
    loop {
        tokio::select! {
            output = handle.next() => {
                let UdpOutput::Event(Timed { message: event, .. }) = output? else {
                    continue; // We subscribe to nothing.
                };
                if let Event::Setup(setup) = &event {
                    let version = handle.with(|client, _| client.connection().version());
                    log::info!("connected with {version:?}: {setup:?}");
                    let mut publish = PublishRequest::new(publisher.track.clone());
                    publish.largest = Some(publisher.largest);
                    let command = Command::Control {
                        request_id: RequestId::Local(0),
                        message: ControlMessage::Publish(publish),
                    };
                    handle.with(|client, _| client.command(session_id, command))?;
                }
                let is_closed = matches!(event, Event::Closed { .. });
                handle.with(|client, _| publisher.on_event(client, session_id, event))?;
                if is_closed {
                    let error = handle.with(|client, _| client.connection().error().cloned());
                    bail!("the session has ended: {error:?}");
                }
            }
            () = sleep_until(next_second().into()) => {
                handle.with(|sessions, _| publisher.on_second(sessions, now_location()));
            }
            _ = tokio::signal::ctrl_c() => {
                return Ok(handle.close().await?);
            }
        }
    }
}

async fn serve(args: &Args) -> Result<()> {
    let cert = args.cert.as_ref().context("--cert is missing")?;
    let key = args.key.as_ref().context("--key is missing")?;
    let quic = server_config(
        util::server_tls(cert, key)?,
        &args.versions,
        transport_config(),
    )?;
    let settings = MoQSettings::default();
    let now = Instant::now();
    let server = MoQServer::new(
        now,
        QuinnAdapter::server(now, quic),
        Setup::default(),
        settings,
    )?;
    let mut handle = UdpHandle::bind(util::runtime()?, args.listen, server)?;
    log::info!("listening on {}", handle.local_addr());
    let mut publisher = DatePublisher::new(&args.ns, args.mode);
    loop {
        tokio::select! {
            output = handle.next() => {
                let UdpOutput::Event(Timed { message: (session_id, event), .. }) = output? else {
                    continue;
                };
                handle.with(|server, _| publisher.on_event(server, session_id, event))?;
            }
            () = sleep_until(next_second().into()) => {
                handle.with(|sessions, _| publisher.on_second(sessions, now_location()));
            }
            _ = tokio::signal::ctrl_c() => {
                return Ok(handle.close().await?);
            }
        }
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    env_logger::init();
    let args = Args::parse();
    match &args.relay_url {
        Some(url) => publish_to_relay(&args, url).await,
        None => serve(&args).await,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct Recorder(Vec<TrackItem>);

    impl Sessions for Recorder {
        fn write(&mut self, _: SessionId, data: TrackData) -> Result<(), Error> {
            self.0.push(data.item);
            Ok(())
        }

        fn command(&mut self, _: SessionId, _: Command) -> Result<(), Error> {
            Ok(())
        }
    }

    /// What one subscriber gets from the last second of a minute to the first one of
    /// the next: objects with their text, and `|` at the end of a stream.
    fn around_a_minute(mode: Mode, filter: LocationFilter) -> Vec<String> {
        let mut publisher = DatePublisher::new("test", mode);
        publisher.largest = AbsoluteLocation::new(10, 59);
        let key = (SessionId::new(0), RequestId::Peer(0));
        publisher.add(key, Some(filter), true);
        let mut sessions = Recorder::default();
        publisher.on_second(&mut sessions, AbsoluteLocation::new(11, 1));
        assert_eq!(publisher.largest, AbsoluteLocation::new(11, 1));

        let mut seen = Vec::new();
        for item in sessions.0 {
            match item {
                TrackItem::BeginObject { header, .. } if header.status != ObjectStatus::Normal => {
                    seen.push(format!("{}/{} end", header.group, header.id));
                }
                TrackItem::BeginObject { header, .. } => {
                    seen.push(format!("{}/{} ", header.group, header.id));
                }
                TrackItem::ObjectPayload { payload, .. } => {
                    let text = String::from_utf8(payload.to_vec()).unwrap();
                    seen.last_mut().unwrap().push_str(&text);
                }
                TrackItem::EndOfSubgroup { .. } => seen.push("|".to_owned()),
                TrackItem::Datagram {
                    header,
                    payload,
                    last_in_group,
                    ..
                } => {
                    let text = String::from_utf8(payload.to_vec()).unwrap();
                    let end = if last_in_group { "end" } else { "" };
                    seen.push(format!("{}/{} {text}{end}", header.group, header.id));
                }
                _ => {}
            }
        }
        seen
    }

    fn minute() -> String {
        let text = payload(AbsoluteLocation::new(11, 0));
        let text = String::from_utf8(text.to_vec()).unwrap();
        // The time of day depends on where this runs.
        assert!(text.starts_with("19") && text.ends_with(':'), "{text}");
        format!("11/0 {text}")
    }

    #[test]
    fn a_minute_is_a_group() {
        let next = LocationFilter::NextObject;
        let minute = minute();
        let minute = minute.as_str();
        let spg = ["10/60 59", "10/61 end", "|", minute, "11/1 0"];
        assert_eq!(around_a_minute(Mode::Spg, next), spg);
        let spo = [
            "10/60 59",
            "|",
            "10/61 end",
            "|",
            minute,
            "|",
            "11/1 0",
            "|",
        ];
        assert_eq!(around_a_minute(Mode::Spo, next), spo);
        let datagrams = ["10/60 59", "10/61 end", minute, "11/1 0"];
        assert_eq!(around_a_minute(Mode::Datagram, next), datagrams);
    }

    #[test]
    fn a_subscriber_gets_only_what_it_wants() {
        let start = LocationFilter::AbsoluteStart(AbsoluteLocation::new(11, 0));
        let wanted = [minute(), "11/1 0".to_owned()];
        assert_eq!(around_a_minute(Mode::Spg, start), wanted);
    }
}
