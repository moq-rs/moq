//! What the rest of the crate knows about a transport: one connection
//! (`Connection`), the library behind it with all its connections
//! (`TransportAdapter`), and the loop between a connection and its session
//! (`exchange`).
//!
//! Only the modules in here know a QUIC library.

#[cfg(feature = "transport-quinn")]
pub mod quinn;

use std::error::Error as StdError;
use std::fmt::Debug;
use std::net::{IpAddr, SocketAddr};
use std::time::Instant;

use moqp::{Error, MoQSession, Timed, TransportAction, TransportInput, TransportType, Version};
use sansio::Protocol;

/// One UDP datagram, to or from the network.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Packet {
    /// Where it comes from, or goes to.
    pub remote: SocketAddr,
    /// Our own address, if it is known. A server with many addresses has to answer
    /// from the one that the client has used.
    pub local_ip: Option<IpAddr>,
    pub ecn: Option<EcnCodepoint>,
    pub contents: Vec<u8>,
}

impl Packet {
    pub fn new(remote: SocketAddr, contents: Vec<u8>) -> Self {
        Self {
            remote,
            local_ip: None,
            ecn: None,
            contents,
        }
    }
}

/// The ECN field of an IP header (RFC 3168), if it is set.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum EcnCodepoint {
    Ect0,
    Ect1,
    /// The network is congested.
    Ce,
}

/// A connection and its session. An ID is never used again.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[non_exhaustive]
pub struct SessionId(pub u64);

impl SessionId {
    pub const fn new(id: u64) -> Self {
        Self(id)
    }
}

/// What a connection tells the program that runs it.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum ConnectionEvent<T> {
    /// The handshake is through. Now `Connection::version` is known, and a
    /// session can begin.
    Connected,
    /// For `TransportAdapter::handle_event`.
    Adapter(T),
}

/// One connection of a transport, as a Sans-IO `Protocol`. Its upper side is the
/// boundary of the core, reversed. Below it are the packets: they come sorted, from
/// its `TransportAdapter`, and go straight to the network.
///
/// It has to
///
/// - carry out the actions in their order, and ignore those after `CloseSession`;
/// - throw away what it buffers for a stream on `ResetStream`;
/// - report `Written` for data streams, or they stop after a few KiB;
/// - report `SessionEnd` once if the connection dies, as the last input;
/// - return an `Err` only if the connection is lost. What concerns one stream is
///   a `TransportInput`.
///
/// `close` is for a connection that has no session. Otherwise the session closes it.
pub trait Connection:
    Debug
    + Protocol<
        Timed<<Self as Connection>::Input>,
        Timed<TransportAction>,
        (),
        Rout = Timed<TransportInput>,
        Wout = Timed<Packet>,
        Eout = ConnectionEvent<<Self as Connection>::ToAdapter>,
        Time = Instant,
        Error: StdError,
    >
{
    /// What comes from the adapter: a packet, or an answer.
    type Input: Debug;
    type ToAdapter: Debug;

    /// What the draft makes different for it.
    fn transport_type(&self) -> TransportType;

    /// The one that the two sides have agreed on. `None`: not yet, or none that we
    /// know.
    fn version(&self) -> Option<Version>;

    /// MOQT needs them (6.2). Known when the handshake is through.
    fn supports_datagrams(&self) -> bool;

    /// Why the connection was lost.
    fn error(&self) -> Option<&(dyn StdError + 'static)>;

    /// Nothing is left to do, not even to repeat the close.
    fn is_drained(&self) -> bool;
}

/// What the adapter makes of a packet.
#[derive(Debug)]
#[non_exhaustive]
pub enum AdapterEvent<A: TransportAdapter + ?Sized> {
    /// For the `handle_read` of this connection.
    Input(SessionId, <A::Connection as Connection>::Input),
    /// Somebody wants to connect. `accept` or `refuse` it.
    Incoming(A::Incoming),
}

/// Connects a transport library to the rest: all the connections that share a socket.
/// It opens and accepts them, and it knows which one a packet belongs to. Each
/// `Connection` belongs to whoever got it.
pub trait TransportAdapter: Debug {
    type Connection: Connection;
    /// A connection that is not accepted yet.
    type Incoming: Debug;
    type ConnectError: StdError + 'static;

    /// Begins a connection as a client. `server_name` is what the certificate must be
    /// for.
    fn connect(
        &mut self,
        now: Instant,
        remote: SocketAddr,
        server_name: &str,
    ) -> Result<(SessionId, Self::Connection), Self::ConnectError>;

    /// From the network.
    fn handle_read(&mut self, packet: Timed<Packet>) -> Option<AdapterEvent<Self>>;

    /// `None`: it has failed already.
    fn accept(
        &mut self,
        now: Instant,
        incoming: Self::Incoming,
    ) -> Option<(SessionId, Self::Connection)>;

    fn refuse(&mut self, now: Instant, incoming: Self::Incoming);

    /// From a connection. The answer is for its `handle_read`.
    fn handle_event(
        &mut self,
        session_id: SessionId,
        event: <Self::Connection as Connection>::ToAdapter,
    ) -> Option<<Self::Connection as Connection>::Input>;

    /// To the network: what belongs to no connection, for example a refusal.
    fn poll_write(&mut self) -> Option<Timed<Packet>>;

    /// Takes no new connections any more.
    fn close(&mut self);
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum ExchangeError<E> {
    /// A bug in the core: nothing that the peer does may cause it.
    #[error("the session refused an input: {0}")]
    Session(Error),
    /// The connection is lost. The session has been told.
    #[error("the connection is lost: {0}")]
    Transport(E),
}

/// Carries everything between a session and its connection until both are quiet.
/// Call it after every input, so that no message waits and its time is right.
/// `true`: something moved, so there may be new events, data or bytes to send.
pub fn exchange<C: Connection>(
    session: &mut MoQSession,
    connection: &mut C,
) -> Result<bool, ExchangeError<C::Error>> {
    let mut moved = false;
    loop {
        while let Some(action) = session.poll_write() {
            moved = true;
            let now = action.now;
            if let Err(error) = connection.handle_write(action) {
                let end = Timed::new(now, TransportInput::SessionEnd { code: None });
                session.handle_read(end).map_err(ExchangeError::Session)?;
                return Err(ExchangeError::Transport(error));
            }
        }
        // One at a time: the session may answer that it takes no more of a stream.
        let Some(input) = connection.poll_read() else {
            return Ok(moved);
        };
        moved = true;
        session.handle_read(input).map_err(ExchangeError::Session)?;
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;

    use moqp::{Event, MoQSettings, Role, Setup};

    use super::*;

    /// A transport that does what a test tells it.
    #[derive(Debug, Default)]
    struct Script {
        inputs: VecDeque<Timed<TransportInput>>,
        /// With the number of inputs that were left.
        actions: Vec<(usize, TransportAction)>,
        is_lost: bool,
    }

    #[derive(Debug, PartialEq, Eq, thiserror::Error)]
    #[error("the cable is cut")]
    struct CableIsCut;

    impl Protocol<Timed<TransportInput>, Timed<TransportAction>, ()> for Script {
        type Rout = Timed<TransportInput>;
        type Wout = Timed<Packet>;
        type Eout = ConnectionEvent<()>;
        type Error = CableIsCut;
        type Time = Instant;

        fn handle_read(&mut self, input: Timed<TransportInput>) -> Result<(), CableIsCut> {
            self.inputs.push_back(input);
            Ok(())
        }

        fn poll_read(&mut self) -> Option<Self::Rout> {
            self.inputs.pop_front()
        }

        fn handle_write(&mut self, action: Timed<TransportAction>) -> Result<(), CableIsCut> {
            if self.is_lost {
                return Err(CableIsCut);
            }
            self.actions.push((self.inputs.len(), action.message));
            Ok(())
        }

        fn poll_write(&mut self) -> Option<Timed<Packet>> {
            None
        }
    }

    impl Connection for Script {
        type Input = TransportInput;
        type ToAdapter = ();

        fn transport_type(&self) -> TransportType {
            TransportType::Quic
        }

        fn version(&self) -> Option<Version> {
            Some(Version::Draft22)
        }

        fn supports_datagrams(&self) -> bool {
            true
        }

        fn error(&self) -> Option<&(dyn StdError + 'static)> {
            None
        }

        fn is_drained(&self) -> bool {
            self.is_lost
        }
    }

    /// A layer on any connection, which only counts.
    #[derive(Debug)]
    struct Counter<A> {
        inner: A,
        actions: usize,
    }

    impl<A: Connection> Protocol<Timed<A::Input>, Timed<TransportAction>, ()> for Counter<A> {
        type Rout = Timed<TransportInput>;
        type Wout = Timed<Packet>;
        type Eout = ConnectionEvent<A::ToAdapter>;
        type Error = A::Error;
        type Time = Instant;

        fn handle_read(&mut self, input: Timed<A::Input>) -> Result<(), A::Error> {
            self.inner.handle_read(input)
        }

        fn poll_read(&mut self) -> Option<Self::Rout> {
            self.inner.poll_read()
        }

        fn handle_write(&mut self, action: Timed<TransportAction>) -> Result<(), A::Error> {
            self.actions += 1;
            self.inner.handle_write(action)
        }

        fn poll_write(&mut self) -> Option<Timed<Packet>> {
            self.inner.poll_write()
        }
    }

    impl<A: Connection> Connection for Counter<A> {
        type Input = A::Input;
        type ToAdapter = A::ToAdapter;

        fn transport_type(&self) -> TransportType {
            self.inner.transport_type()
        }

        fn version(&self) -> Option<Version> {
            self.inner.version()
        }

        fn supports_datagrams(&self) -> bool {
            self.inner.supports_datagrams()
        }

        fn error(&self) -> Option<&(dyn StdError + 'static)> {
            self.inner.error()
        }

        fn is_drained(&self) -> bool {
            self.inner.is_drained()
        }
    }

    fn input(input: TransportInput) -> Timed<TransportInput> {
        Timed::new(Instant::now(), input)
    }

    fn session() -> MoQSession {
        MoQSession::new(
            Instant::now(),
            Version::Draft22,
            Role::Client,
            TransportType::Quic,
            Setup::default(),
            MoQSettings::default(),
        )
        .unwrap()
    }

    #[test]
    fn a_layer_is_a_connection_too() {
        let inner = Script::default();
        let mut connection = Counter { inner, actions: 0 };
        let mut session = session();
        exchange(&mut session, &mut connection).unwrap();
        connection
            .handle_read(input(TransportInput::UniStreamCredit { additional: 3 }))
            .unwrap();
        connection
            .handle_read(input(TransportInput::MaxDatagramSize(Some(1200))))
            .unwrap();
        assert_eq!(exchange(&mut session, &mut connection), Ok(true));
        assert!(connection.actions > 0);
        assert_eq!(connection.inner.actions.len(), connection.actions);
        // The control stream did not wait for the second input.
        let (left, first) = &connection.inner.actions[0];
        assert!(matches!(first, TransportAction::CreateUniStream { .. }));
        assert_eq!(*left, 1);
        // Nothing is left to do.
        assert_eq!(exchange(&mut session, &mut connection), Ok(false));
    }

    #[test]
    fn the_session_learns_that_the_connection_is_lost() {
        let mut connection = Script {
            is_lost: true,
            ..Script::default()
        };
        connection
            .handle_read(input(TransportInput::UniStreamCredit { additional: 3 }))
            .unwrap();
        let mut session = session();
        let error = exchange(&mut session, &mut connection).unwrap_err();
        assert_eq!(error, ExchangeError::Transport(CableIsCut));
        let event = session.poll_event().unwrap().message;
        assert!(matches!(event, Event::Closed { by_peer: false, .. }));
    }
}
