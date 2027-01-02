//! Publishes the time, as moxygen's `moqdateserver` does.
//!
//! Every minute is a group. Its first object is the date with the hour and the
//! minute, and then one object for each second follows.
//!
//! Without `--relay-url` it is a server, and everybody can subscribe. With it, it is
//! a client that publishes to a relay.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::pin::pin;
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context, Result, bail};
use bytes::Bytes;
use clap::{Parser, ValueEnum};
use moqt::proto::Version;
use moqt::proto::code::{RequestErrorCode, ResetStreamErrorCode};
use moqt::proto::filter::{LocationFilter, SubscribeRange, to_subscribe_range};
use moqt::proto::message::{
    PublishRequest, RequestError, RequestUpdate, RequestUpdateOk, SubscribeOk,
};
use moqt::proto::object::{BeginSubgroupOptions, ObjectHeader, ObjectStatus, SubgroupIdFormat};
use moqt::proto::track::{AbsoluteLocation, FullTrackName, TrackNamespace};
use moqt::transport::quic::quinn::{QuinnTransport, server_config, transport_config};
use moqt::{
    Config, Connection, Error, IncomingRequest, MoQTSession, Request, StreamPublisher,
    TrackPublisher, Transport,
};
use moqx::util;
use tokio::sync::watch;
use tokio::task::JoinSet;
use tokio::time::sleep_until;

const SECONDS: u64 = 60;

#[derive(Parser)]
struct Args {
    /// Publish to this relay: moqt://host:port/path for QUIC, or https:// for WebTransport
    #[arg(long, value_parser = util::parse_url)]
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

fn track_name(ns: &str) -> FullTrackName {
    FullTrackName::new(TrackNamespace::new([ns.to_owned()]), "date")
}

/// The track for one subscriber.
struct DatePublisher {
    track: TrackPublisher,
    mode: Mode,
    range: SubscribeRange,
    forward: bool,
    /// The last object.
    largest: AbsoluteLocation,
    /// Of this group.
    stream: Option<(u64, StreamPublisher)>,
}

impl DatePublisher {
    fn new(
        track: TrackPublisher,
        mode: Mode,
        largest: AbsoluteLocation,
        filter: Option<LocationFilter>,
        forward: Option<bool>,
    ) -> Self {
        // Without a filter, it begins with the next object.
        let filter = filter.unwrap_or(LocationFilter::NextObject);
        Self {
            track,
            mode,
            range: to_subscribe_range(filter, Some(largest)),
            forward: forward.unwrap_or(true),
            largest,
            stream: None,
        }
    }

    /// Until the subscriber has enough.
    async fn run(mut self) -> Result<(), Error> {
        let mut updates = self.track.take_updates()?;
        loop {
            tokio::select! {
                update = updates.next() => match update? {
                    Some(update) => self.on_update(update)?,
                    None => return Ok(()),
                },
                () = sleep_until(next_second().into()) => self.on_second(now_location()).await?,
            }
        }
    }

    fn on_update(&mut self, update: IncomingRequest<RequestUpdate>) -> Result<(), Error> {
        if let Some(filter) = update.params.filter {
            self.range = to_subscribe_range(filter, Some(self.largest));
        }
        self.forward = update.params.forward.unwrap_or(self.forward);
        log::info!("a subscription is updated, forward: {}", self.forward);
        let ok = RequestUpdateOk::default().with_largest(self.largest);
        update.accept(ok)
    }

    /// Publishes the seconds that have passed until now.
    async fn on_second(&mut self, now: AbsoluteLocation) -> Result<(), Error> {
        while self.largest < now {
            // The last object of a group only says that it has ended.
            self.largest = if self.largest.object > SECONDS {
                AbsoluteLocation::new(self.largest.group + 1, 0)
            } else {
                AbsoluteLocation::new(self.largest.group, self.largest.object + 1)
            };
            if self.forward && self.range.contains(self.largest) {
                match self.send_object(self.largest).await {
                    // Only this stream has ended early.
                    Err(Error::DeliveryCancelled(code)) => {
                        log::warn!("{:?} was not sent: {code:?}", self.largest);
                        self.stream = None;
                    }
                    result => result?,
                }
            } else if let Some((_, stream)) = self.stream.take() {
                // The subscriber does not want the rest.
                let _ = stream.reset(ResetStreamErrorCode::CANCELLED);
            }
        }
        Ok(())
    }

    async fn send_object(&mut self, location: AbsoluteLocation) -> Result<(), Error> {
        let is_last = location.object > SECONDS;
        let mut header = ObjectHeader::new(location.group, location.object);
        let payload = if is_last {
            header.status = ObjectStatus::EndOfGroup;
            Bytes::new()
        } else {
            payload(location)
        };
        let subgroup = match self.mode {
            Mode::Spg => 0,
            Mode::Spo => location.object,
            Mode::Datagram => return self.track.datagram(header, payload, is_last),
        };
        header.subgroup = Some(subgroup);
        let open = self.stream.take();
        let mut stream = match open.filter(|(group, _)| *group == location.group) {
            Some((_, stream)) => stream,
            None => {
                let options = BeginSubgroupOptions::default()
                    .with_begins_with_first_object(location.object == subgroup);
                let subgroup = SubgroupIdFormat::Present(subgroup);
                let begin = self
                    .track
                    .begin_subgroup(location.group, subgroup, None, options);
                begin.await?
            }
        };
        stream.object(header, payload).await?;
        if is_last || self.mode == Mode::Spo {
            return stream.end_of_subgroup();
        }
        self.stream = Some((location.group, stream));
        Ok(())
    }
}

async fn publish_to_relay(args: &Args, url: &util::Url) -> Result<()> {
    let ca = args.ca.as_ref().context("--ca is missing")?;
    let session = util::connect(url, ca, &args.versions).await?;
    let largest = now_location();
    let publish = PublishRequest::new(track_name(&args.ns)).with_largest(largest);
    let track = session.publish(publish).await?;
    let params = track.publish_ok().map(|ok| ok.params.clone());
    let params = params.unwrap_or_default();
    let publisher = DatePublisher::new(track, args.mode, largest, params.filter, params.forward);
    tokio::select! {
        result = publisher.run() => {
            result.context("the session has ended")?;
            bail!("the relay wants no more of the track, or the session has ended");
        }
        _ = tokio::signal::ctrl_c() => {
            session.close().await;
            Ok(())
        }
    }
}

/// One client. Each subscription has a task of its own.
async fn serve_session(
    connection: Box<dyn Connection>,
    ns: String,
    mode: Mode,
    mut stop: watch::Receiver<()>,
) -> Result<()> {
    let session = MoQTSession::accept(util::runtime()?, connection, Config::default()).await?;
    log::info!("a client with {:?}", session.version());
    loop {
        let request = tokio::select! {
            request = session.next_request() => request?,
            _ = stop.changed() => {
                session.close().await;
                return Ok(());
            }
        };
        match request {
            Some(Request::Subscribe(request)) if request.full_track_name == track_name(&ns) => {
                let largest = now_location();
                let (filter, forward) = (request.params.filter, request.params.forward);
                let ok = SubscribeOk::default().with_largest(largest);
                let track = request.accept(ok)?;
                let publisher = DatePublisher::new(track, mode, largest, filter, forward);
                tokio::spawn(async move {
                    let result = publisher.run().await;
                    log::info!("a subscription has ended: {result:?}");
                });
            }
            Some(request) => {
                let code = RequestErrorCode::DOES_NOT_EXIST;
                request.reject(RequestError::new(code, "no such track"))?;
            }
            None => return Ok(()),
        }
    }
}

async fn serve(args: &Args) -> Result<()> {
    let cert = args.cert.as_ref().context("--cert is missing")?;
    let key = args.key.as_ref().context("--key is missing")?;
    let tls = util::server_tls(cert, key)?;
    let quic = server_config(tls, &args.versions, transport_config())?;
    let transport = QuinnTransport::server(util::runtime()?, args.listen, quic)?;
    log::info!("listening on {}", transport.local_addr()?);
    let (stop, stopped) = watch::channel(());
    let mut sessions = JoinSet::new();
    // A new one in each round would miss a signal between two rounds.
    let mut ctrl_c = pin!(tokio::signal::ctrl_c());
    loop {
        tokio::select! {
            connection = transport.accept() => {
                let connection = connection.context("the socket has failed")?;
                let session = serve_session(connection, args.ns.clone(), args.mode, stopped.clone());
                sessions.spawn(session);
            }
            Some(result) = sessions.join_next() => log::info!("a session has ended: {result:?}"),
            _ = &mut ctrl_c => break,
        }
    }
    transport.close();
    stop.send_replace(());
    // Every client learns of the end.
    while sessions.join_next().await.is_some() {}
    Ok(())
}

#[tokio::main]
async fn main() -> Result<()> {
    env_logger::init();
    let args = Args::parse();
    match &args.relay_url {
        Some(uri) => publish_to_relay(&args, uri).await,
        None => serve(&args).await,
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use moqt::proto::message::SubscribeRequest;
    use moqt::proto::object::TrackItem;
    use moqt::transport::quic::quinn::client_config;
    use moqt::transport::quic::quinn::rustls::{
        self, RootCertStore, pki_types::PrivatePkcs8KeyDer,
    };
    use moqt::{Runtime, SubscriptionHandle};

    use super::*;

    /// Both sides of a subscription, over a real socket.
    async fn subscribed() -> (SubscriptionHandle, TrackPublisher) {
        let made = rcgen::generate_simple_self_signed(["127.0.0.1".to_owned()]).unwrap();
        let certificate = made.cert.der().clone();
        let key = PrivatePkcs8KeyDer::from(made.signing_key.serialize_der());
        let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
        let tls = rustls::ServerConfig::builder_with_provider(provider.clone())
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![certificate.clone()], key.into())
            .unwrap();
        let runtime: Arc<dyn Runtime> = util::runtime().unwrap();
        let local = "127.0.0.1:0".parse().unwrap();
        let quic = server_config(tls, Version::ALL, transport_config()).unwrap();
        let server = QuinnTransport::server(runtime.clone(), local, quic).unwrap();
        let mut roots = RootCertStore::empty();
        roots.add(certificate).unwrap();
        let tls = rustls::ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(roots)
            .with_no_client_auth();
        let quic = client_config(tls, Version::ALL, transport_config()).unwrap();
        let client = QuinnTransport::client(runtime.clone(), local, quic).unwrap();
        let address = server.local_addr().unwrap();
        let uri = format!("moqt://{address}");

        let accept = async {
            let connection = server.accept().await.unwrap();
            let session = MoQTSession::accept(runtime.clone(), connection, Config::default());
            let session = session.await.unwrap();
            let Some(Request::Subscribe(request)) = session.next_request().await.unwrap() else {
                panic!("not the subscription");
            };
            request.accept(SubscribeOk::default()).unwrap()
        };
        let subscribe = async {
            let (runtime, config) = (runtime.clone(), Config::default());
            let session = MoQTSession::connect(runtime, &client, address, &uri, config).await;
            let request = SubscribeRequest::new(track_name("test"));
            session.unwrap().subscribe(request).await.unwrap()
        };
        tokio::join!(subscribe, accept)
    }

    /// What one subscriber gets from the last second of a minute to the first one of
    /// the next, in the order of the objects. `|` is the end of a stream.
    async fn around_a_minute(mode: Mode, filter: LocationFilter) -> Vec<String> {
        let (mut subscription, track) = subscribed().await;
        let largest = AbsoluteLocation::new(10, 59);
        let mut publisher = DatePublisher::new(track, mode, largest, Some(filter), None);
        let end = AbsoluteLocation::new(11, 1);
        publisher.on_second(end).await.unwrap();
        assert_eq!(publisher.largest, end);
        if let Some((_, stream)) = publisher.stream.take() {
            stream.end_of_subgroup().unwrap();
        }
        let ended = moqt::proto::code::PublishDoneStatusCode::TRACK_ENDED;
        let done = moqt::proto::message::PublishDone::new(ended, "");
        publisher.track.publish_done(done).unwrap();

        let mut seen = std::collections::BTreeMap::new();
        let mut streams = std::collections::HashMap::new();
        while let Some(item) = subscription.next().await.unwrap() {
            let stream = item.data_stream_id();
            match item {
                TrackItem::BeginObject { header, .. } => {
                    let is_end = header.status != ObjectStatus::Normal;
                    let text = format!("{}/{} ", header.group, header.id);
                    let key = (header.group, header.id);
                    streams.insert(stream, key);
                    seen.insert(key, text + if is_end { "end" } else { "" });
                }
                TrackItem::ObjectPayload { payload, .. } => {
                    let text = std::str::from_utf8(&payload).unwrap();
                    seen.get_mut(&streams[&stream]).unwrap().push_str(text);
                }
                TrackItem::EndOfSubgroup { .. } => {
                    seen.get_mut(&streams[&stream]).unwrap().push('|');
                }
                TrackItem::Datagram {
                    header, payload, ..
                } => {
                    let text = std::str::from_utf8(&payload).unwrap();
                    let is_end = header.status != ObjectStatus::Normal;
                    let end = if is_end { "end" } else { "" };
                    let text = format!("{}/{} {text}{end}", header.group, header.id);
                    seen.insert((header.group, header.id), text);
                }
                _ => {}
            }
        }
        seen.into_values().collect()
    }

    fn minute() -> String {
        let text = payload(AbsoluteLocation::new(11, 0));
        let text = String::from_utf8(text.to_vec()).unwrap();
        // The time of day depends on where this runs.
        assert!(text.starts_with("19") && text.ends_with(':'), "{text}");
        format!("11/0 {text}")
    }

    #[tokio::test]
    async fn a_minute_is_a_group() {
        let next = LocationFilter::NextObject;
        let minute = minute();
        let spg = ["10/60 59", "10/61 end|", &minute, "11/1 0|"];
        assert_eq!(around_a_minute(Mode::Spg, next).await, spg);
        let ended = format!("{minute}|");
        let spo = ["10/60 59|", "10/61 end|", &ended, "11/1 0|"];
        assert_eq!(around_a_minute(Mode::Spo, next).await, spo);
        let datagrams = ["10/60 59", "10/61 end", &minute, "11/1 0"];
        assert_eq!(around_a_minute(Mode::Datagram, next).await, datagrams);
    }

    #[tokio::test]
    async fn a_subscriber_gets_only_what_it_wants() {
        let start = LocationFilter::AbsoluteStart(AbsoluteLocation::new(11, 0));
        let wanted = [minute(), "11/1 0|".to_owned()];
        assert_eq!(around_a_minute(Mode::Spg, start).await, wanted);
    }
}
