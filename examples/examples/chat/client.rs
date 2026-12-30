//! Chats, as moxygen's `moqchatclient` does. Each line from the terminal goes to everybody
//! else in the chat, and `/leave` ends it.
//!
//! With `--connect-url` it uses a relay, or another one of these programs that has `--listen`.
//! There can be several, and both at once. So three can chat without a relay: the first one
//! listens, the second one connects to it and listens, and the third one connects to both.

#[path = "../util/mod.rs"]
mod util;

mod chat;

use std::net::SocketAddr;
use std::path::PathBuf;
use std::pin::pin;

use anyhow::{Context, Result, ensure};
use clap::Parser;
use moqt::proto::Version;
use moqt::transport::quic::quinn::{QuinnTransport, server_config, transport_config};
use moqt::{Config, Connection, MoQSession, Transport};
use tokio::sync::mpsc;
use tokio::task::JoinSet;

use chat::{Chat, ChatEvent, Person};

#[derive(Parser)]
struct Args {
    /// Somebody who listens, or a relay: moqt://host:port/path for QUIC, or https:// for
    /// WebTransport
    #[arg(long, value_delimiter = ',', value_parser = util::parse_url)]
    connect_url: Vec<util::Url>,
    /// Trust the certificates in this PEM file (with --connect-url)
    #[arg(long)]
    ca: Option<PathBuf>,
    /// Let others connect to this address
    #[arg(long)]
    listen: Option<SocketAddr>,
    /// Our certificate, as PEM (with --listen)
    #[arg(long)]
    cert: Option<PathBuf>,
    /// Our key, as PEM (with --listen)
    #[arg(long)]
    key: Option<PathBuf>,
    /// The chat to join
    #[arg(long)]
    chat_id: String,
    #[arg(long)]
    username: String,
    /// Somebody can be there with several devices
    #[arg(long, default_value = "12345")]
    device: String,
    /// Versions of the draft, the best one first
    #[arg(long, value_delimiter = ',', default_value = "22,18", value_parser = util::parse_versions)]
    versions: Vec<Version>,
}

async fn accept(chat: Chat, connection: Box<dyn Connection>) -> Result<()> {
    let session = MoQSession::accept(util::runtime()?, connection, Config::default()).await?;
    log::info!("connected with {:?}", session.version());
    Ok(chat.run(session).await?)
}

fn listen(args: &Args) -> Result<Option<QuinnTransport>> {
    let Some(address) = args.listen else {
        return Ok(None);
    };
    let cert = args.cert.as_ref().context("--cert is missing")?;
    let key = args.key.as_ref().context("--key is missing")?;
    let tls = util::server_tls(cert, key)?;
    let quic = server_config(tls, &args.versions, transport_config())?;
    let transport = QuinnTransport::server(util::runtime()?, address, quic)?;
    log::info!("listening on {}", transport.local_addr()?);
    Ok(Some(transport))
}

fn print(event: ChatEvent) {
    let name = |Person { user, device }| format!("{user} ({device})");
    match event {
        ChatEvent::Joined(person) => println!("* {} is here", name(person)),
        ChatEvent::Said(person, text) => println!("{}: {text}", person.user),
        ChatEvent::Left(person) => println!("* {} has left", name(person)),
    }
}

/// What the user types. In a thread of its own: with the one of `tokio`, the program would not end
/// before the next line.
fn lines() -> mpsc::Receiver<String> {
    let (sender, lines) = mpsc::channel(16);
    std::thread::spawn(move || {
        let mut lines = std::io::stdin().lines().map_while(Result::ok);
        while lines
            .next()
            .is_some_and(|line| sender.blocking_send(line).is_ok())
        {}
    });
    lines
}

/// What has happened before the last session ended.
fn print_rest(happened: &mut mpsc::Receiver<ChatEvent>) {
    while let Ok(event) = happened.try_recv() {
        print(event);
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    env_logger::init();
    let args = Args::parse();
    let has_peer = args.listen.is_some() || !args.connect_url.is_empty();
    ensure!(has_peer, "--connect-url or --listen is missing");
    let (events, mut happened) = mpsc::channel(64);
    let chat = Chat::new(&args.chat_id, &args.username, &args.device, events);

    let mut sessions = JoinSet::new();
    for url in &args.connect_url {
        let ca = args.ca.as_ref().context("--ca is missing")?;
        let session = util::connect(url, ca, &args.versions).await?;
        let chat = chat.clone();
        sessions.spawn(async move { Ok(chat.run(session).await?) });
    }
    let transport = listen(&args)?;
    let mut lines = lines();
    // A new one in each round would miss a signal between two rounds.
    let mut ctrl_c = pin!(tokio::signal::ctrl_c());
    loop {
        let next_connection = async {
            match &transport {
                Some(transport) => transport.accept().await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            line = lines.recv() => match line {
                Some(line) if line == "/leave" => break,
                Some(line) if line.is_empty() => {}
                Some(line) => {
                    if chat.listeners() == 0 {
                        println!("* nobody hears you");
                    }
                    chat.say(&line)?;
                }
                None => break,
            },
            Some(event) = happened.recv() => print(event),
            connection = next_connection => {
                let connection = connection.context("the socket has failed")?;
                sessions.spawn(accept(chat.clone(), connection));
            }
            Some(result) = sessions.join_next() => {
                log::info!("a session has ended: {result:?}");
                if sessions.is_empty() && transport.is_none() {
                    print_rest(&mut happened);
                    result?.context("the session has ended")?;
                    println!("* nobody is left");
                    return Ok(());
                }
            }
            _ = &mut ctrl_c => break,
        }
    }
    chat.leave()?;
    // Somebody may still say something.
    let ended = async { while sessions.join_next().await.is_some() {} };
    tokio::pin!(ended);
    loop {
        tokio::select! {
            () = &mut ended => break,
            Some(event) = happened.recv() => print(event),
        }
    }
    print_rest(&mut happened);
    Ok(())
}
