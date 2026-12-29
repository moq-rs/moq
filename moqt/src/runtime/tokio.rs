//! The runtime `tokio`. The system calls for packets are those of `quinn-udp`, since
//! `tokio` knows neither ECN nor our own address, and reads one packet at a time.

use std::fmt;
use std::io::{self, IoSliceMut};
use std::net::SocketAddr;
use std::pin::Pin;
use std::task::{Context, Poll, ready};
use std::time::Instant;

use quinn_udp::{RecvMeta, Transmit, UdpSockRef, UdpSocketState};
use tokio::io::Interest;
use tokio::net::UdpSocket;
use tokio::time::{Sleep, sleep_until};

use super::{AsyncTimer, AsyncUdpSocket, EcnCodepoint, Packet, ResolveHost, Runtime};

/// Messages that one system call may read.
const MESSAGES: usize = if quinn_udp::BATCH_SIZE < 8 {
    quinn_udp::BATCH_SIZE
} else {
    8
};

/// More than any packet of ours has. The system may join several into one message.
const PACKET: usize = 1500;

const MAX_MESSAGE: usize = 65_535;

/// Everything has to happen inside of a `tokio` runtime that has I/O and time enabled,
/// or `tokio` panics.
#[derive(Debug, Clone, Copy, Default)]
#[non_exhaustive]
pub struct TokioRuntime;

impl TokioRuntime {
    pub const fn new() -> Self {
        Self
    }
}

impl Runtime for TokioRuntime {
    fn spawn(&self, task: Pin<Box<dyn Future<Output = ()> + Send>>) {
        tokio::spawn(task);
    }

    fn wrap_udp_socket(&self, socket: std::net::UdpSocket) -> io::Result<Box<dyn AsyncUdpSocket>> {
        socket.set_nonblocking(true)?;
        let socket = UdpSocket::from_std(socket)?;
        let state = UdpSocketState::new(UdpSockRef::from(&socket))?;
        let size = (state.gro_segments() * PACKET).clamp(2048, MAX_MESSAGE);
        Ok(Box::new(TokioUdpSocket {
            socket,
            state,
            buffer: vec![0; size * MESSAGES],
        }))
    }

    fn new_timer(&self, deadline: Instant) -> Box<dyn AsyncTimer> {
        Box::new(TokioTimer(Box::pin(sleep_until(deadline.into()))))
    }

    fn resolve_host(&self, host: &str, port: u16) -> ResolveHost {
        let host = host.to_owned();
        Box::pin(async move {
            let addresses = tokio::net::lookup_host((host.as_str(), port)).await?;
            Ok(addresses.collect())
        })
    }

    /// The same as `Instant::now`, unless a test has paused the clock of `tokio`.
    fn now(&self) -> Instant {
        tokio::time::Instant::now().into_std()
    }
}

struct TokioUdpSocket {
    socket: UdpSocket,
    state: UdpSocketState,
    /// `MESSAGES` parts of the same size.
    buffer: Vec<u8>,
}

impl fmt::Debug for TokioUdpSocket {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.socket.fmt(f)
    }
}

impl AsyncUdpSocket for TokioUdpSocket {
    fn poll_recv(
        &mut self,
        cx: &mut Context<'_>,
        packets: &mut Vec<Packet>,
    ) -> Poll<io::Result<()>> {
        let size = self.buffer.len() / MESSAGES;
        let mut meta = [RecvMeta::default(); MESSAGES];
        let count = loop {
            ready!(self.socket.poll_recv_ready(cx))?;
            let mut parts = self.buffer.chunks_exact_mut(size);
            let mut buffers: [_; MESSAGES] =
                std::array::from_fn(|_| IoSliceMut::new(parts.next().unwrap_or_default()));
            // `try_io` tells `tokio` that there is nothing more to read.
            let received = self.socket.try_io(Interest::READABLE, || {
                let socket = UdpSockRef::from(&self.socket);
                self.state.recv(socket, &mut buffers, &mut meta)
            });
            match received {
                Ok(count) => break count,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
                Err(error) => return Poll::Ready(Err(error)),
            }
        };
        for (meta, buffer) in meta[..count].iter().zip(self.buffer.chunks_exact(size)) {
            for contents in buffer[..meta.len].chunks(meta.stride.max(1)) {
                let mut packet = Packet::new(meta.addr, contents.to_vec());
                packet.local_ip = meta.dst_ip;
                packet.ecn = meta.ecn.map(|ecn| match ecn {
                    quinn_udp::EcnCodepoint::Ect0 => EcnCodepoint::Ect0,
                    quinn_udp::EcnCodepoint::Ect1 => EcnCodepoint::Ect1,
                    quinn_udp::EcnCodepoint::Ce => EcnCodepoint::Ce,
                });
                packets.push(packet);
            }
        }
        Poll::Ready(Ok(()))
    }

    fn poll_send(&mut self, cx: &mut Context<'_>, packet: &Packet) -> Poll<io::Result<()>> {
        let transmit = Transmit {
            destination: packet.remote,
            ecn: packet.ecn.map(|ecn| match ecn {
                EcnCodepoint::Ect0 => quinn_udp::EcnCodepoint::Ect0,
                EcnCodepoint::Ect1 => quinn_udp::EcnCodepoint::Ect1,
                EcnCodepoint::Ce => quinn_udp::EcnCodepoint::Ce,
            }),
            contents: &packet.contents,
            segment_size: None,
            src_ip: packet.local_ip,
        };
        loop {
            ready!(self.socket.poll_send_ready(cx))?;
            let sent = self.socket.try_io(Interest::WRITABLE, || {
                let socket = UdpSockRef::from(&self.socket);
                self.state.try_send(socket, &transmit)
            });
            match sent {
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
                result => return Poll::Ready(result),
            }
        }
    }

    fn local_addr(&self) -> io::Result<SocketAddr> {
        self.socket.local_addr()
    }
}

#[derive(Debug)]
struct TokioTimer(Pin<Box<Sleep>>);

impl AsyncTimer for TokioTimer {
    fn reset(&mut self, deadline: Instant) {
        self.0.as_mut().reset(deadline.into());
    }

    fn poll(&mut self, cx: &mut Context<'_>) -> Poll<()> {
        self.0.as_mut().poll(cx)
    }
}
