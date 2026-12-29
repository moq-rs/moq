//! One connection with its session: what `MoQClient` and `MoQServer` share.

use std::time::Instant;

use moqp::{
    Command, Error, Event, MoQSession, MoQSettings, Role, SessionCloseErrorCode, Setup, Timed,
    TrackData, TransportAction, TransportInput, TransportType, Version,
};
use sansio::Protocol;

use crate::transport::{
    Connection, ConnectionEvent, ExchangeError, Packet, SessionId, TransportAdapter, exchange,
};

type Input<A> = <<A as TransportAdapter>::Connection as Connection>::Input;

/// What a session begins with.
#[derive(Debug, Clone)]
pub(crate) struct SessionConfig {
    pub(crate) role: Role,
    pub(crate) setup: Setup,
    pub(crate) settings: MoQSettings,
}

impl SessionConfig {
    /// Finds out now whether a session can begin with it.
    pub(crate) fn check(&self, now: Instant) -> Result<(), Error> {
        let begin = self.begin(now, Version::ALL[0], TransportType::Quic);
        begin.map(drop)
    }

    fn begin(
        &self,
        now: Instant,
        version: Version,
        transport_type: TransportType,
    ) -> Result<MoQSession, Error> {
        let (setup, settings) = (self.setup.clone(), self.settings);
        MoQSession::new(now, version, self.role, transport_type, setup, settings)
    }
}

#[derive(Debug)]
pub(crate) struct SessionDriver<A: TransportAdapter> {
    now: Instant,
    session_id: SessionId,
    config: SessionConfig,
    connection: A::Connection,
    /// `None`: the handshake is not through, or has failed.
    session: Option<MoQSession>,
    /// The handshake has failed.
    failure: Option<Timed<Event>>,
    /// The application has got `Event::Closed`.
    pub(crate) is_closed: bool,
    /// The application has taken data, so there may be news for the transport.
    has_actions: bool,
}

impl<A: TransportAdapter> SessionDriver<A> {
    pub(crate) fn new(
        now: Instant,
        session_id: SessionId,
        connection: A::Connection,
        config: SessionConfig,
    ) -> Self {
        Self {
            now,
            session_id,
            config,
            connection,
            session: None,
            failure: None,
            is_closed: false,
            has_actions: false,
        }
    }

    pub(crate) fn connection(&self) -> &A::Connection {
        &self.connection
    }

    pub(crate) fn session(&self) -> Option<&MoQSession> {
        self.session.as_ref()
    }

    /// Carries everything between the adapter, the connection and the session.
    fn settle(&mut self, adapter: &mut A) -> Result<(), Error> {
        self.has_actions = false;
        loop {
            while let Some(event) = self.connection.poll_event() {
                match event {
                    ConnectionEvent::Connected => self.begin_session()?,
                    ConnectionEvent::Adapter(event) => {
                        if let Some(answer) = adapter.handle_event(self.session_id, event) {
                            let result = self.connection.handle_read(Timed::new(self.now, answer));
                            self.check(result)?;
                        }
                    }
                }
            }
            let moved = match &mut self.session {
                Some(session) => match exchange(session, &mut self.connection) {
                    Ok(moved) => moved,
                    Err(ExchangeError::Session(error)) => return Err(error),
                    // The session knows it already.
                    Err(ExchangeError::Transport(error)) => {
                        log::debug!("{error}");
                        false
                    }
                },
                None => {
                    self.check_failure();
                    false
                }
            };
            if !moved {
                return Ok(());
            }
        }
    }

    /// An error means that the connection is lost.
    fn check<T: std::error::Error>(&mut self, result: Result<(), T>) -> Result<(), Error> {
        let Err(error) = result else {
            return Ok(());
        };
        log::debug!("the connection is lost: {error}");
        match &mut self.session {
            Some(session) => {
                let end = TransportInput::SessionEnd { code: None };
                session.handle_read(Timed::new(self.now, end))
            }
            None => {
                self.fail(None);
                Ok(())
            }
        }
    }

    fn begin_session(&mut self) -> Result<(), Error> {
        if self.is_over() {
            return Ok(()); // It was lost or closed before.
        }
        let session = match self.connection.version() {
            _ if !self.connection.supports_datagrams() => {
                Err(Error::NotSupported("the peer does not support datagrams"))
            }
            Some(version) => {
                let transport_type = self.connection.transport_type();
                self.config.begin(self.now, version, transport_type)
            }
            None => Err(Error::NotSupported("the peer chose no version of MOQT")),
        };
        match session {
            Ok(session) => {
                self.session = Some(session);
                Ok(())
            }
            Err(error) => {
                log::warn!("no session on this connection: {error}");
                let code = SessionCloseErrorCode::PROTOCOL_VIOLATION;
                let event = Event::Closed {
                    code,
                    by_peer: false,
                };
                self.failure = Some(Timed::new(self.now, event));
                let close = TransportAction::CloseSession {
                    code,
                    reason: error.to_string(),
                };
                let result = self.connection.handle_write(Timed::new(self.now, close));
                self.check(result)
            }
        }
    }

    /// Without a session, only the end can come.
    fn check_failure(&mut self) {
        if self.connection.error().is_some() {
            while let Some(input) = self.connection.poll_read() {
                if let TransportInput::SessionEnd { code } = input.message {
                    self.fail(code);
                }
            }
        }
    }

    fn fail(&mut self, code: Option<SessionCloseErrorCode>) {
        if self.is_over() {
            return; // There is one end only.
        }
        let event = Event::Closed {
            code: code.unwrap_or(SessionCloseErrorCode::INTERNAL_ERROR),
            by_peer: code.is_some(),
        };
        self.failure = Some(Timed::new(self.now, event));
    }

    // --- Input

    pub(crate) fn handle_packet(
        &mut self,
        adapter: &mut A,
        input: Timed<Input<A>>,
    ) -> Result<(), Error> {
        self.now = self.now.max(input.now);
        let result = self.connection.handle_read(input);
        self.check(result)?;
        self.settle(adapter)
    }

    pub(crate) fn handle_write(
        &mut self,
        adapter: &mut A,
        data: Timed<TrackData>,
    ) -> Result<(), Error> {
        self.now = self.now.max(data.now);
        self.session_mut()?.handle_write(data)?;
        self.settle(adapter)
    }

    pub(crate) fn handle_event(
        &mut self,
        adapter: &mut A,
        command: Timed<Command>,
    ) -> Result<(), Error> {
        self.now = self.now.max(command.now);
        self.session_mut()?.handle_event(command)?;
        self.settle(adapter)
    }

    /// Without a session: the application has been told, or will be.
    fn is_over(&self) -> bool {
        self.failure.is_some() || self.is_closed
    }

    fn session_mut(&mut self) -> Result<&mut MoQSession, Error> {
        let is_over = self.is_over();
        self.session.as_mut().ok_or(if is_over {
            Error::Closed
        } else {
            Error::NotSupported("the session has not begun: wait for Event::Setup")
        })
    }

    pub(crate) fn handle_timeout(&mut self, adapter: &mut A, now: Instant) -> Result<(), Error> {
        self.now = self.now.max(now);
        let result = self.connection.handle_timeout(self.now);
        self.check(result)?;
        if let Some(session) = &mut self.session {
            session.handle_timeout(self.now)?;
        }
        self.settle(adapter)
    }

    pub(crate) fn close(&mut self, adapter: &mut A, now: Instant) -> Result<(), Error> {
        self.now = self.now.max(now);
        if let Some(session) = &mut self.session {
            session.close(self.now)?;
        } else if !self.is_over() {
            let event = Event::Closed {
                code: SessionCloseErrorCode::NO_ERROR,
                by_peer: false,
            };
            self.failure = Some(Timed::new(self.now, event));
            let result = self.connection.close(self.now);
            self.check(result)?;
        }
        self.settle(adapter)
    }

    // --- Output

    pub(crate) fn poll_packet(&mut self, adapter: &mut A) -> Result<Option<Timed<Packet>>, Error> {
        if self.has_actions {
            self.settle(adapter)?;
        }
        Ok(self.connection.poll_write())
    }

    pub(crate) fn poll_read(&mut self) -> Option<Timed<TrackData>> {
        let data = self.session.as_mut()?.poll_read()?;
        self.has_actions = true;
        Some(data)
    }

    pub(crate) fn poll_event(&mut self) -> Option<Timed<Event>> {
        let event = match &mut self.session {
            Some(session) => session.poll_event(),
            None => self.failure.take(),
        }?;
        self.is_closed |= matches!(event.message, Event::Closed { .. });
        Some(event)
    }

    pub(crate) fn poll_timeout(&mut self) -> Option<Instant> {
        let session = self.session.as_mut().and_then(|s| s.poll_timeout());
        session
            .into_iter()
            .chain(self.connection.poll_timeout())
            .min()
    }

    /// The peer does not need us any more, not even to repeat the close.
    pub(crate) fn is_drained(&self) -> bool {
        self.connection.is_drained()
    }
}
