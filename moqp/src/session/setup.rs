//! SETUP in both directions (9.1).

use std::net::Ipv6Addr;

use super::range_filters::DEFAULT_MAX_FILTER_RANGES;
use super::{MoQSession, Role, TransportType, api_error};
use crate::error::ParseError;
use crate::timers::TimerId;
use crate::{
    AuthToken, Error, Event, SendPriority, SessionCloseErrorCode, Setup, StreamId, TransportAction,
};

const MOQT_IMPLEMENTATION: &str = concat!("moqp/", env!("CARGO_PKG_VERSION"));

/// REQUEST_UPDATEs on one request that may wait for an answer. A peer without a
/// limit from us could send any number.
pub(crate) const DEFAULT_MAX_REQUEST_UPDATES: u64 = 16;

/// Fills in what the application left out.
pub(super) fn check_our_setup(
    role: Role,
    transport_type: TransportType,
    mut setup: Setup,
) -> Result<Setup, Error> {
    if setup.path.is_some() || setup.authority.is_some() {
        if role != Role::Client || transport_type != TransportType::Quic {
            return Err(api_error(
                "PATH and AUTHORITY are only for a client over QUIC",
            ));
        }
        if !setup.path.as_deref().is_none_or(is_path) {
            return Err(api_error("PATH is not the path of a URI"));
        }
        if !setup.authority.as_deref().is_none_or(is_authority) {
            return Err(api_error("AUTHORITY is not the authority of a URI"));
        }
    }
    let by_value = |token: &AuthToken| matches!(token, AuthToken::UseValue { .. });
    if !setup.auth_tokens.iter().all(by_value) {
        return Err(api_error("tokens in SETUP have to be sent by value"));
    }
    // To send these would be a promise that we cannot keep.
    if setup.max_auth_token_cache_size.is_some_and(|size| size > 0) {
        return Err(Error::NotSupported("a cache for tokens is not built yet"));
    }
    match setup.max_request_updates {
        None => setup.max_request_updates = Some(DEFAULT_MAX_REQUEST_UPDATES),
        Some(0) => return Err(api_error("MAX_REQUEST_UPDATES of 0 would be no limit")),
        Some(_) => {}
    }
    setup
        .max_filter_ranges
        .get_or_insert(DEFAULT_MAX_FILTER_RANGES);
    match setup.moqt_implementation.as_deref() {
        None => setup.moqt_implementation = Some(MOQT_IMPLEMENTATION.into()),
        Some("") => setup.moqt_implementation = None,
        Some(_) => {}
    }
    Ok(setup)
}

/// What only the session can judge: the codec does not know who sent it.
fn check_peer_setup(
    peer: Role,
    transport_type: TransportType,
    mut setup: Setup,
) -> Result<Setup, ParseError> {
    use SessionCloseErrorCode as Code;
    let invalid = |code, reason| Err(ParseError::Invalid { code, reason });
    let allowed = peer == Role::Client && transport_type == TransportType::Quic;
    if let Some(authority) = &setup.authority {
        if !allowed {
            return invalid(Code::INVALID_AUTHORITY, "AUTHORITY is not allowed here");
        }
        if !is_authority(authority) {
            return invalid(Code::MALFORMED_AUTHORITY, "AUTHORITY is malformed");
        }
    }
    if let Some(path) = &setup.path {
        if !allowed {
            return invalid(Code::INVALID_PATH, "PATH is not allowed here");
        }
        if !is_path(path) {
            return invalid(Code::MALFORMED_PATH, "PATH is malformed");
        }
    }
    for token in &mut setup.auth_tokens {
        match token {
            AuthToken::UseValue { .. } => {}
            // We have no cache, so nothing fits. In SETUP that is no error.
            AuthToken::Register {
                token_type,
                token_value,
                ..
            } => {
                *token = AuthToken::UseValue {
                    token_type: *token_type,
                    token_value: std::mem::take(token_value),
                };
            }
            // Nothing can be registered before SETUP.
            AuthToken::Delete { .. } | AuthToken::UseAlias { .. } => {
                return Err(ParseError::violation("SETUP uses the alias of a token"));
            }
        }
    }
    Ok(setup)
}

impl MoQSession {
    /// As soon as there is credit, and before any other stream.
    pub(super) fn open_control_stream(&mut self) {
        if self.control_stream.is_some() || self.uni_credit == 0 {
            return;
        }
        self.uni_credit -= 1;
        let stream_id = StreamId::Local(self.next_stream_id);
        self.next_stream_id += 1;
        self.control_stream = Some(stream_id);
        self.act(TransportAction::CreateUniStream {
            stream_id,
            priority: SendPriority::Control,
        });
        for message in std::mem::take(&mut self.control_messages) {
            self.send_message(stream_id, message, false);
        }
        self.open_request_streams();
        self.check_setup_complete();
    }

    pub(super) fn on_setup(&mut self, setup: Setup) {
        if self.peer_setup_received {
            return self.violation("a second SETUP");
        }
        match check_peer_setup(
            self.context.role().peer(),
            self.context.transport_type(),
            setup,
        ) {
            Ok(setup) => {
                self.peer_setup_received = true;
                self.peer_max_request_updates = setup.max_request_updates.unwrap_or(0);
                self.peer_max_filter_ranges = setup.max_filter_ranges.unwrap_or(0);
                self.emit(Event::Setup(setup));
                self.check_setup_complete();
            }
            Err(error) => self.close_on(error),
        }
    }

    pub(super) fn is_setup_complete(&self) -> bool {
        self.peer_setup_received && self.control_stream.is_some()
    }

    fn check_setup_complete(&mut self) {
        if self.is_setup_complete() {
            self.output.cancel(TimerId::Setup);
            self.release_early_streams();
        }
    }
}

// RFC 3986, as far as we need it.

fn is_unreserved_or_sub_delim(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || b"-._~!$&'()*+,;=".contains(&byte)
}

/// Only such characters, those in `more`, and `%` with two hex digits.
fn is_uri_text(text: &str, more: &[u8]) -> bool {
    let mut bytes = text.bytes();
    while let Some(byte) = bytes.next() {
        let valid = if byte == b'%' {
            let mut is_hex = || bytes.next().is_some_and(|digit| digit.is_ascii_hexdigit());
            is_hex() && is_hex()
        } else {
            is_unreserved_or_sub_delim(byte) || more.contains(&byte)
        };
        if !valid {
            return false;
        }
    }
    true
}

/// `path-abempty [ "?" query ]` (3.3, 3.4).
pub(crate) fn is_path(text: &str) -> bool {
    let (path, query) = text.split_once('?').unwrap_or((text, ""));
    (path.is_empty() || path.starts_with('/'))
        && is_uri_text(path, b":@/")
        && is_uri_text(query, b":@/?")
}

/// `[ userinfo "@" ] host [ ":" port ]` (3.2). The host is never empty (6.1).
pub(crate) fn is_authority(text: &str) -> bool {
    let (user_info, host_port) = text.split_once('@').unwrap_or(("", text));
    let (host_is_valid, port) = match host_port.strip_prefix('[') {
        Some(literal) => {
            let Some((address, rest)) = literal.split_once(']') else {
                return false;
            };
            let port = match rest.strip_prefix(':') {
                Some(port) => port,
                None if rest.is_empty() => "",
                None => return false,
            };
            (is_ip_literal(address), port)
        }
        None => {
            let (host, port) = host_port.split_once(':').unwrap_or((host_port, ""));
            (!host.is_empty() && is_uri_text(host, b""), port)
        }
    };
    host_is_valid
        && is_uri_text(user_info, b":")
        && port.bytes().all(|digit| digit.is_ascii_digit())
}

fn is_ip_literal(address: &str) -> bool {
    let future = |address: &str| {
        let (version, rest) = address.strip_prefix(['v', 'V'])?.split_once('.')?;
        let valid = !version.is_empty()
            && version.bytes().all(|digit| digit.is_ascii_hexdigit())
            && !rest.is_empty()
            && rest
                .bytes()
                .all(|byte| is_unreserved_or_sub_delim(byte) || byte == b':');
        Some(valid)
    };
    address.parse::<Ipv6Addr>().is_ok() || future(address) == Some(true)
}
