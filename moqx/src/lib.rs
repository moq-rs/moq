//! MoQ X Apps provides shared components for the command-line programs in
//! [`bin/`](https://github.com/moq-rs/moq/tree/master/moqx/bin).
//!
//! [`moqt`] provides async sessions and transports and re-exports protocol types
//! through [`moqt::proto`]. [`moqr`] routes subscriptions and caches objects.
//!
//! Use [`util::connect`] to open a session, [`chat::Chat`] to publish and
//! subscribe on multiple sessions, or [`relay::Relay`] to route between peers.
//!
//! # Subscribe to the date server
//!
//! Start `moq_date_server` with a localhost certificate and key, then trust that
//! certificate when connecting to the server. The client reads one object.
//!
//! ```no_run
//! use std::path::Path;
//! use moqt::proto::Version;
//! use moqt::proto::message::SubscribeRequest;
//! use moqt::proto::object::ReceivedItem;
//! use moqt::proto::track::{FullTrackName, TrackNamespace};
//! use moqx::util::{connect, parse_url};
//!
//! #[tokio::main]
//! async fn main() -> anyhow::Result<()> {
//!     let url = parse_url("moqt://localhost:9667")?;
//!     let session = connect(&url, Path::new("cert.pem"), Version::ALL).await?;
//!     let name = FullTrackName::new(TrackNamespace::new(["moq-date"]), "date");
//!     let mut track = session.subscribe(SubscribeRequest::new(name)).await?;
//!     while let Some(item) = track.next_object().await? {
//!         if let ReceivedItem::Object(object) = item {
//!             println!("{}", String::from_utf8_lossy(&object.payload));
//!             break;
//!         }
//!     }
//!     session.close().await;
//!     Ok(())
//! }
//! ```

pub mod chat;
pub mod forwarder;
pub mod relay;
pub mod util;
