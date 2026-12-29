//! The UDP loop, on `tokio`: the only place that does I/O.

use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::time::Instant;

use moqp::Timed;
use sansio::Protocol;
use tokio::io::Interest;
use tokio::net::UdpSocket;
use tokio::time::timeout_at;

use crate::transport::Packet;

/// The largest UDP datagram.
const MAX_PACKET: usize = 65_535;

/// So many packets are read or written before it is the turn of the others.
const BATCH: usize = 64;

/// What the application has to look at.
#[derive(Debug)]
#[non_exhaustive]
pub enum UdpOutput<R, E> {
    /// Data plane: from `poll_read`.
    Data(R),
    /// Control plane: from `poll_event`.
    Event(E),
}

/// Runs a `MoQClient` or a `MoQServer` on a socket.
///
/// Call `next` again and again. In between, use `protocol_mut` for the data and the
/// commands of the application: the following `next` sends what comes of them. While
/// nobody calls `next`, nothing happens, and in the end the connection is lost.
///
/// It is simple: one packet for each system call, no ECN, and no path MTU discovery,
/// so packets have 1200 bytes. Those who need more use a loop of their own.
#[derive(Debug)]
pub struct UdpDriver<P> {
    protocol: P,
    socket: UdpSocket,
    /// The socket did not take it yet.
    unsent: Option<Packet>,
    buffer: Vec<u8>,
}

impl<P> UdpDriver<P> {
    pub fn new(socket: UdpSocket, protocol: P) -> Self {
        Self {
            protocol,
            socket,
            unsent: None,
            buffer: vec![0; MAX_PACKET],
        }
    }

    /// With a socket on any free port, to talk to `remote`.
    pub async fn connect_to(remote: SocketAddr, protocol: P) -> io::Result<Self> {
        let any: IpAddr = match remote {
            SocketAddr::V4(_) => Ipv4Addr::UNSPECIFIED.into(),
            SocketAddr::V6(_) => Ipv6Addr::UNSPECIFIED.into(),
        };
        let socket = UdpSocket::bind((any, 0)).await?;
        Ok(Self::new(socket, protocol))
    }

    pub fn protocol(&self) -> &P {
        &self.protocol
    }

    pub fn protocol_mut(&mut self) -> &mut P {
        &mut self.protocol
    }

    pub fn socket(&self) -> &UdpSocket {
        &self.socket
    }

    /// Waits for the next thing that the application has to look at. If the future is
    /// dropped before, nothing is lost.
    ///
    /// An error comes from the socket, and going on makes no sense.
    pub async fn next<W, E>(&mut self) -> io::Result<UdpOutput<P::Rout, P::Eout>>
    where
        P: Protocol<Timed<Packet>, W, E, Wout = Timed<Packet>, Time = Instant>,
    {
        loop {
            let is_through = self.send()?;
            if let Some(event) = self.protocol.poll_event() {
                return Ok(UdpOutput::Event(event));
            }
            if let Some(data) = self.protocol.poll_read() {
                return Ok(UdpOutput::Data(data));
            }

            let mut interest = Interest::READABLE;
            if !is_through {
                interest |= Interest::WRITABLE;
            }
            let ready = self.socket.ready(interest);
            let ready = match self.protocol.poll_timeout() {
                Some(deadline) => timeout_at(deadline.into(), ready).await,
                None => Ok(ready.await),
            };
            if let Ok(ready) = ready
                && ready?.is_readable()
            {
                self.receive()?;
            }
            let now = Instant::now();
            if self.protocol.poll_timeout().is_some_and(|at| at <= now)
                && self.protocol.handle_timeout(now).is_err()
            {
                log::error!("a timeout was refused");
            }
        }
    }

    /// Sends what there is to send now, for example the end of the connection before
    /// the program ends.
    pub async fn flush<W, E>(&mut self) -> io::Result<()>
    where
        P: Protocol<Timed<Packet>, W, E, Wout = Timed<Packet>, Time = Instant>,
    {
        while !self.send()? {
            self.socket.writable().await?;
        }
        Ok(())
    }

    /// `false`: there is more.
    fn send<W, E>(&mut self) -> io::Result<bool>
    where
        P: Protocol<Timed<Packet>, W, E, Wout = Timed<Packet>, Time = Instant>,
    {
        for _ in 0..BATCH {
            let packet = self.unsent.take();
            let Some(packet) = packet.or_else(|| self.protocol.poll_write().map(|p| p.message))
            else {
                return Ok(true);
            };
            match self.socket.try_send_to(&packet.contents, packet.remote) {
                Ok(_) => {}
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    self.unsent = Some(packet);
                    return Ok(false);
                }
                // It is as if the network had lost it. The peer may be gone, or the
                // buffers are full.
                Err(error) => log::debug!("a packet was not sent: {error}"),
            }
        }
        Ok(false)
    }

    fn receive<W, E>(&mut self) -> io::Result<()>
    where
        P: Protocol<Timed<Packet>, W, E, Wout = Timed<Packet>, Time = Instant>,
    {
        let now = Instant::now();
        for _ in 0..BATCH {
            let (len, remote) = match self.socket.try_recv_from(&mut self.buffer) {
                Ok(received) => received,
                Err(error) => match error.kind() {
                    io::ErrorKind::WouldBlock => return Ok(()),
                    // Somebody has no socket there. Anybody can say that, so QUIC has
                    // to find out itself.
                    io::ErrorKind::ConnectionReset
                    | io::ErrorKind::ConnectionRefused
                    | io::ErrorKind::HostUnreachable
                    | io::ErrorKind::NetworkUnreachable
                    | io::ErrorKind::Interrupted => continue,
                    _ => return Err(error),
                },
            };
            let packet = Packet::new(remote, self.buffer[..len].to_vec());
            if self.protocol.handle_read(Timed::new(now, packet)).is_err() {
                log::error!("a packet was refused");
            }
        }
        Ok(())
    }
}
