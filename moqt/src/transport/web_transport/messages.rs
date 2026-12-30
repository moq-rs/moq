//! What HTTP/3 (RFC 9114) and WebTransport say to begin and to end a session, as bytes.
//!
//! WebTransport is still a draft, and its versions have other settings and names. We say all of
//! them, and take each of them.

use bytes::{Buf, BufMut};

use super::{qpack, varint};

/// The types of frames.
pub(super) mod frame {
    pub(in super::super) const DATA: u64 = 0x00;
    pub(in super::super) const HEADERS: u64 = 0x01;
    pub(in super::super) const SETTINGS: u64 = 0x04;
    /// Not really one: it begins a stream of a session with two directions.
    pub(in super::super) const WEB_TRANSPORT: u64 = 0x41;
}

/// The types of streams with one direction.
pub(super) mod stream {
    pub(in super::super) const CONTROL: u64 = 0x00;
    pub(in super::super) const QPACK_ENCODER: u64 = 0x02;
    pub(in super::super) const QPACK_DECODER: u64 = 0x03;
    pub(in super::super) const WEB_TRANSPORT: u64 = 0x54;
}

/// The capsule that ends a session.
pub(super) const CLOSE_SESSION: u64 = 0x2843;

/// Types that mean nothing. Some peers send them, so that everybody learns to skip what they
/// do not know (RFC 9114, 7.2.8).
pub(super) fn is_reserved(kind: u64) -> bool {
    kind >= 0x21 && (kind - 0x21) % 0x1f == 0
}

/// A frame or a capsule.
fn write_part(buffer: &mut Vec<u8>, kind: u64, content: &[u8]) {
    varint::write(buffer, kind);
    varint::write(buffer, content.len() as u64);
    buffer.extend_from_slice(content);
}

// --- Settings

mod setting {
    pub(super) const MAX_FIELD_SECTION_SIZE: u64 = 0x06;
    pub(super) const ENABLE_CONNECT_PROTOCOL: u64 = 0x08;
    pub(super) const H3_DATAGRAM: u64 = 0x33;
    /// Before RFC 9297.
    pub(super) const H3_DATAGRAM_OLD: u64 = 0xff_d277;
    /// From draft 15 on.
    pub(super) const WT_ENABLED: u64 = 0x2c7c_f000;
    /// Draft 14, and those from 7 on.
    pub(super) const WT_MAX_SESSIONS: u64 = 0x14e9_cd29;
    pub(super) const WT_MAX_SESSIONS_OLD: u64 = 0xc671_706a;
    /// Before that.
    pub(super) const ENABLE_WEB_TRANSPORT: u64 = 0x2b60_3742;
    pub(super) const MAX_SESSIONS: u64 = 0x2b60_3743;
}

/// The begin of our control stream.
pub(super) fn control_stream() -> Vec<u8> {
    let settings = [
        (setting::MAX_FIELD_SECTION_SIZE, qpack::MAX_SECTION as u64),
        (setting::ENABLE_CONNECT_PROTOCOL, 1),
        (setting::H3_DATAGRAM, 1),
        (setting::H3_DATAGRAM_OLD, 1),
        // One session on each connection.
        (setting::WT_ENABLED, 1),
        (setting::WT_MAX_SESSIONS, 1),
        (setting::WT_MAX_SESSIONS_OLD, 1),
        (setting::ENABLE_WEB_TRANSPORT, 1),
        (setting::MAX_SESSIONS, 1),
    ];
    let mut content = Vec::new();
    for (id, value) in settings {
        varint::write(&mut content, id);
        varint::write(&mut content, value);
    }
    let mut data = Vec::new();
    varint::write(&mut data, stream::CONTROL);
    write_part(&mut data, frame::SETTINGS, &content);
    data
}

/// What we want to know of those of the peer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct PeerSettings {
    /// We can have a session.
    pub(super) has_web_transport: bool,
    /// Draft 15 or later. It has another name in the request.
    pub(super) is_new: bool,
}

impl PeerSettings {
    /// `bytes`: what is in the frame.
    pub(super) fn decode(mut bytes: &[u8]) -> Result<Self, &'static str> {
        let mut settings: Vec<(u64, u64)> = Vec::new();
        while !bytes.is_empty() {
            let id = varint::read(&mut bytes);
            let setting = id.and_then(|id| Some((id, varint::read(&mut bytes)?)));
            let (id, value) = setting.ok_or("a setting has no value")?;
            if (0x02..=0x05).contains(&id) {
                return Err("a setting of HTTP/2"); // RFC 9114, 7.2.4.1.
            }
            let is_switch = matches!(
                id,
                setting::ENABLE_CONNECT_PROTOCOL | setting::H3_DATAGRAM | setting::WT_ENABLED
            );
            if is_switch && value > 1 {
                return Err("a setting is neither on nor off");
            }
            settings.push((id, value));
        }
        // They are few, or the peer wastes its own time: 64 KB at most.
        settings.sort_unstable();
        if settings.windows(2).any(|pair| pair[0].0 == pair[1].0) {
            return Err("a setting is there twice");
        }
        let get = |id| {
            let index = settings.binary_search_by_key(&id, |setting| setting.0);
            index.ok().map(|index| settings[index].1)
        };
        let datagrams = get(setting::H3_DATAGRAM).or(get(setting::H3_DATAGRAM_OLD));
        let is_new = get(setting::WT_ENABLED) == Some(1);
        let max_sessions = get(setting::WT_MAX_SESSIONS).or(get(setting::WT_MAX_SESSIONS_OLD));
        let has_sessions = match max_sessions {
            _ if is_new => true,
            Some(max_sessions) => max_sessions > 0,
            // Only a server says how many.
            None => {
                get(setting::ENABLE_WEB_TRANSPORT) == Some(1)
                    && get(setting::MAX_SESSIONS) != Some(0)
            }
        };
        Ok(Self {
            has_web_transport: datagrams == Some(1) && has_sessions,
            is_new,
        })
    }
}

// --- Headers

/// Why headers cannot be read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum HeaderError {
    /// Nobody can say what they are.
    Compression(qpack::Error),
    /// They are not what they should be.
    Malformed(&'static str),
}

struct Headers(Vec<qpack::Field>);

impl Headers {
    /// `pseudo`: those with a colon that may be there.
    fn decode(bytes: &[u8], pseudo: &[&str]) -> Result<Self, HeaderError> {
        let fields = qpack::decode(bytes).map_err(HeaderError::Compression)?;
        let mut is_first = true;
        for (index, (name, value)) in fields.iter().enumerate() {
            // RFC 9114, 4.2, 4.3 and 10.3.
            if !is_name(name.strip_prefix(b":").unwrap_or(name)) {
                return Err(HeaderError::Malformed("a header has a wrong name"));
            }
            if value.iter().any(|byte| b"\0\r\n".contains(byte)) {
                return Err(HeaderError::Malformed("a header has a wrong value"));
            }
            if !name.starts_with(b":") {
                is_first = false;
            } else if !is_first
                || !pseudo.iter().any(|known| known.as_bytes() == name)
                || fields[..index].iter().any(|(other, _)| other == name)
            {
                return Err(HeaderError::Malformed("a pseudo-header at the wrong place"));
            }
        }
        Ok(Self(fields))
    }

    fn all<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a str> {
        let fields = self
            .0
            .iter()
            .filter(move |field| field.0 == name.as_bytes());
        fields.filter_map(|(_, value)| std::str::from_utf8(value).ok())
    }

    fn get<'a>(&'a self, name: &'a str) -> Option<&'a str> {
        self.all(name).next()
    }
}

/// The letters of a token (RFC 9110, 5.6.2), but no large ones. A header about the connection
/// itself belongs to older versions of HTTP.
fn is_name(name: &[u8]) -> bool {
    let is_letter =
        |byte: &u8| matches!(byte, b'a'..=b'z' | b'0'..=b'9') || b"!#$%&'*+-.^_`|~".contains(byte);
    let of_connection = [
        &b"connection"[..],
        b"keep-alive",
        b"proxy-connection",
        b"transfer-encoding",
        b"upgrade",
    ];
    !name.is_empty() && name.iter().all(is_letter) && !of_connection.contains(&name)
}

const PROTOCOLS: &str = "wt-available-protocols";
const PROTOCOL: &str = "wt-protocol";

/// Asks for a session: an extended CONNECT (RFC 9220).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Request {
    /// The host and the port, as in the URI.
    pub(super) authority: String,
    /// It begins with `/`, and has the query too.
    pub(super) path: String,
    /// What it offers to speak in the session.
    pub(super) protocols: Vec<String>,
}

impl Request {
    /// The frame.
    pub(super) fn encode(&self, peer: PeerSettings) -> Vec<u8> {
        let protocol = if peer.is_new {
            "webtransport-h3"
        } else {
            "webtransport"
        };
        let protocols: Vec<_> = self.protocols.iter().map(|name| quoted(name)).collect();
        let protocols = protocols.join(", ");
        let mut fields = vec![
            (":method", "CONNECT"),
            (":scheme", "https"),
            (":authority", &self.authority),
            (":path", &self.path),
            (":protocol", protocol),
        ];
        if !protocols.is_empty() {
            fields.push((PROTOCOLS, &protocols));
        }
        headers(&fields)
    }

    /// `bytes`: what is in the frame.
    pub(super) fn decode(bytes: &[u8]) -> Result<Self, HeaderError> {
        let pseudo = [":method", ":scheme", ":authority", ":path", ":protocol"];
        let headers = Headers::decode(bytes, &pseudo)?;
        let protocol = headers.get(":protocol");
        if headers.get(":method") != Some("CONNECT")
            || !matches!(protocol, Some("webtransport" | "webtransport-h3"))
        {
            return Err(HeaderError::Malformed("it is not for WebTransport"));
        }
        let uri = (headers.get(":authority"), headers.get(":path"));
        let (Some("https"), (Some(authority), Some(path))) = (headers.get(":scheme"), uri) else {
            return Err(HeaderError::Malformed("it has no https URI"));
        };
        if !is_uri(authority, path) {
            return Err(HeaderError::Malformed("its URI is wrong"));
        }
        let protocols: Vec<_> = headers.all(PROTOCOLS).collect();
        Ok(Self {
            authority: authority.to_owned(),
            path: path.to_owned(),
            protocols: read_strings(&protocols.join(",")).unwrap_or_default(),
        })
    }
}

/// Whether both are what they say. Letters that should be escaped are taken if they do no harm:
/// browsers leave some as they are. The parts of the authority are not looked at.
pub(super) fn is_uri(authority: &str, path: &str) -> bool {
    let is_visible = |text: &str| {
        text.bytes()
            .all(|byte| byte.is_ascii_graphic() && byte != b'#')
    };
    !authority.is_empty()
        && !authority.contains(['/', '\\', '?', '@'])
        && path.starts_with('/')
        && is_visible(authority)
        && is_visible(path)
}

/// The answer of the server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Response {
    /// The one of HTTP. 200 is a session.
    pub(super) status: u16,
    /// What it wants to speak.
    pub(super) protocol: Option<String>,
}

impl Response {
    /// The frame.
    pub(super) fn encode(&self) -> Vec<u8> {
        let status = self.status.to_string();
        let protocol = self.protocol.as_deref().map(quoted);
        // The second one is for old clients: they want to see it.
        let mut fields = vec![
            (":status", &status[..]),
            ("sec-webtransport-http3-draft", "draft02"),
        ];
        if let Some(protocol) = &protocol {
            fields.push((PROTOCOL, protocol));
        }
        headers(&fields)
    }

    /// `bytes`: what is in the frame.
    pub(super) fn decode(bytes: &[u8]) -> Result<Self, HeaderError> {
        let headers = Headers::decode(bytes, &[":status"])?;
        let status = headers
            .get(":status")
            .filter(|status| status.len() == 3 && status.bytes().all(|byte| byte.is_ascii_digit()));
        let status = status.and_then(|status| status.parse().ok());
        let mut protocols = headers.all(PROTOCOL);
        // It has chosen one. If it says anything else, we do not know what.
        let protocol = protocols.next().and_then(read_strings);
        let protocol = protocol.filter(|names| names.len() == 1 && protocols.next().is_none());
        Ok(Self {
            status: status.ok_or(HeaderError::Malformed("it has no status"))?,
            protocol: protocol.and_then(|mut names| names.pop()),
        })
    }
}

fn headers(fields: &[(&str, &str)]) -> Vec<u8> {
    let mut data = Vec::new();
    write_part(&mut data, frame::HEADERS, &qpack::encode(fields));
    data
}

// --- Strings in a header (RFC 9651)

fn quoted(text: &str) -> String {
    let mut quoted = String::with_capacity(text.len() + 2);
    quoted.push('"');
    for letter in text.chars() {
        if matches!(letter, '"' | '\\') {
            quoted.push('\\');
        }
        quoted.push(letter);
    }
    quoted.push('"');
    quoted
}

/// A list of strings. `None`: it is something else, and then a header counts as not there.
/// Nobody has said yet what a parameter of a string could mean here, so they are skipped.
fn read_strings(text: &str) -> Option<Vec<String>> {
    let mut strings = Vec::new();
    let mut rest = text.trim_matches([' ', '\t']);
    if rest.is_empty() {
        return Some(strings);
    }
    loop {
        let (string, behind) = read_string(rest)?;
        strings.push(string);
        rest = skip_parameters(behind)?.trim_start_matches([' ', '\t']);
        if rest.is_empty() {
            return Some(strings);
        }
        rest = rest.strip_prefix(',')?.trim_start_matches([' ', '\t']);
    }
}

/// Also what comes behind it.
fn read_string(text: &str) -> Option<(String, &str)> {
    let mut letters = text.strip_prefix('"')?.chars();
    let mut string = String::new();
    loop {
        match letters.next()? {
            '"' => return Some((string, letters.as_str())),
            '\\' => string.push(
                letters
                    .next()
                    .filter(|letter| matches!(letter, '"' | '\\'))?,
            ),
            letter @ ' '..='~' => string.push(letter),
            _ => return None,
        }
    }
}

fn skip_parameters(mut text: &str) -> Option<&str> {
    while let Some(parameter) = text.strip_prefix(';') {
        let end = parameter.find(['=', ';', ',']).unwrap_or(parameter.len());
        text = &parameter[end..];
        if let Some(value) = text.strip_prefix('=') {
            text = if value.starts_with('"') {
                read_string(value)?.1
            } else {
                &value[value.find([';', ',']).unwrap_or(value.len())..]
            };
        }
    }
    Some(text)
}

// --- The end

/// A DATA frame with the capsule. The reason may have 1024 bytes.
pub(super) fn close_session(code: u32, reason: &str) -> Vec<u8> {
    let mut content = Vec::with_capacity(4 + reason.len());
    content.put_u32(code);
    content.extend_from_slice(reason.as_bytes());
    let mut capsule = Vec::new();
    write_part(&mut capsule, CLOSE_SESSION, &content);
    let mut data = Vec::new();
    write_part(&mut data, frame::DATA, &capsule);
    data
}

/// The code and the reason. `None`: they are not there. `bytes`: what is in the capsule.
pub(super) fn read_close_session(mut bytes: &[u8]) -> Option<(u32, &str)> {
    let code = bytes.try_get_u32().ok()?;
    Some((code, std::str::from_utf8(bytes).ok()?))
}

// --- Codes

/// The codes of an application are a part of those of HTTP/3.
const FIRST_CODE: u64 = 0x52e4_a40f_a8db;

/// One of 31 is reserved, and left out.
pub(super) fn to_http3(code: u32) -> u64 {
    let code = u64::from(code);
    FIRST_CODE + code + code / 0x1e
}

/// `None`: it is one of HTTP/3 itself.
pub(super) fn from_http3(code: u64) -> Option<u32> {
    let number = code.checked_sub(FIRST_CODE)?;
    let is_ours = !is_reserved(code);
    is_ours.then(|| u32::try_from(number - number / 0x1f).ok())?
}

#[cfg(test)]
#[path = "messages_test.rs"]
mod tests;
