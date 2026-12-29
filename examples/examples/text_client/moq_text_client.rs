//! Subscribes to a track and prints its objects, as moxygen's `moqtextclient` does.

#[path = "../util/mod.rs"]
mod util;

use std::collections::BTreeMap;
use std::io::Write;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use anyhow::{Result, bail};
use clap::Parser;
use moqt::proto::{
    AbsoluteLocation, Command, ControlMessage, DataStreamId, Event, FullTrackName, LocationFilter,
    RequestId, SubscribeRequest, Timed, TrackItem, TrackNamespace, Version,
};
use moqt::{Connection, UdpOutput};
use sansio::Protocol;

#[derive(Parser)]
struct Args {
    /// moqt://host:port/path
    #[arg(long)]
    connect_url: util::Url,
    /// Trust the certificates in this PEM file
    #[arg(long)]
    ca: PathBuf,
    #[arg(long, default_value = "moq-date")]
    track_namespace: String,
    #[arg(long, default_value = "/")]
    track_namespace_delimiter: String,
    #[arg(long, default_value = "date")]
    track_name: String,
    /// Start group, defaults to the next object
    #[arg(long)]
    sg: Option<u64>,
    /// Start object, defaults to 0
    #[arg(long, default_value_t = 0)]
    so: u64,
    /// In milliseconds
    #[arg(long)]
    delivery_timeout: Option<u64>,
    /// Stop after so many objects
    #[arg(long)]
    objects: Option<u64>,
    /// Versions of the draft
    #[arg(long, value_delimiter = ',', default_value = "22,18", value_parser = util::parse_versions)]
    versions: Vec<Version>,
}

impl Args {
    fn subscribe(&self) -> SubscribeRequest {
        let delimiter = self.track_namespace_delimiter.as_str();
        let fields = self.track_namespace.split(delimiter).map(str::to_owned);
        let name = FullTrackName::new(TrackNamespace::new(fields), self.track_name.clone());
        let mut subscribe = SubscribeRequest::new(name);
        let start = self.sg.map(|group| AbsoluteLocation::new(group, self.so));
        subscribe.params.filter = Some(match start {
            Some(start) => LocationFilter::AbsoluteStart(start),
            None => LocationFilter::NextObject,
        });
        let timeout = self.delivery_timeout.map(Duration::from_millis);
        subscribe.params.object_delivery_timeout = timeout;
        subscribe
    }
}

/// Puts the pieces of each object together.
#[derive(Default)]
struct TextReceiver {
    objects: BTreeMap<DataStreamId, (u64, Vec<u8>)>,
    received: u64,
}

impl TextReceiver {
    fn on_item(&mut self, item: TrackItem) -> Result<()> {
        match item {
            TrackItem::BeginObject {
                data_stream_id,
                header,
                length,
                ..
            } => {
                log::debug!("{header:?}");
                self.objects.insert(data_stream_id, (length, Vec::new()));
                if length == 0 {
                    self.print(format!("ObjectStatus={:?}", header.status).as_bytes())?;
                }
            }
            TrackItem::ObjectPayload {
                data_stream_id,
                payload,
            } => {
                if let Some((length, text)) = self.objects.get_mut(&data_stream_id) {
                    text.extend_from_slice(&payload);
                    if text.len() as u64 == *length {
                        let text = std::mem::take(text);
                        self.print(&text)?;
                    }
                }
            }
            TrackItem::Datagram {
                header, payload, ..
            } => {
                log::debug!("{header:?}");
                self.print(&payload)?;
            }
            TrackItem::EndOfSubgroup { data_stream_id }
            | TrackItem::Reset { data_stream_id, .. } => {
                self.objects.remove(&data_stream_id);
            }
            other => log::debug!("{other:?}"),
        }
        Ok(())
    }

    fn print(&mut self, text: &[u8]) -> Result<()> {
        self.received += 1;
        let mut out = std::io::stdout().lock();
        out.write_all(text)?;
        out.write_all(b"\n")?;
        out.flush()?;
        Ok(())
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    env_logger::init();
    let args = Args::parse();
    let mut driver = util::connect(&args.connect_url, &args.ca, &args.versions).await?;
    let mut receiver = TextReceiver::default();
    loop {
        let output = tokio::select! {
            output = driver.next() => output?,
            _ = tokio::signal::ctrl_c() => break,
        };
        match output {
            UdpOutput::Event(Timed { message: event, .. }) => match event {
                Event::Setup(setup) => {
                    let version = driver.protocol().connection().version();
                    log::info!("connected with {version:?}: {setup:?}");
                    let command = Command::Control {
                        request_id: RequestId::Local(0),
                        message: ControlMessage::Subscribe(args.subscribe()),
                    };
                    let command = Timed::new(Instant::now(), command);
                    driver.protocol_mut().handle_event(command)?;
                }
                Event::Control { message, .. } => match message {
                    ControlMessage::RequestError(error) => bail!("refused: {error:?}"),
                    message => log::info!("{message:?}"),
                },
                Event::Closed { code, by_peer } => {
                    let error = driver.protocol().connection().error();
                    bail!("the session has ended: {code:?}, by the peer: {by_peer}, {error:?}");
                }
                other => log::info!("{other:?}"),
            },
            UdpOutput::Data(Timed { message: data, .. }) => match data.item {
                TrackItem::PublishDone(done) => {
                    log::info!("{done:?}");
                    break;
                }
                item => receiver.on_item(item)?,
            },
            _ => {}
        }
        if args
            .objects
            .is_some_and(|objects| receiver.received >= objects)
        {
            break;
        }
    }
    driver.protocol_mut().close(Instant::now())?;
    driver.flush().await?;
    Ok(())
}
