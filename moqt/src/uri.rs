use std::fmt;
use std::str::FromStr;

use crate::Error;

/// Without one in the URI (6.2).
const DEFAULT_PORT: u16 = 443;

/// `moqt://host:port/path?query`: where a MOQT server is (6.1).
///
/// A fragment is for the application. The server does not get it.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct MoQUri {
    authority: String,
    /// The parts of `authority`.
    host: String,
    port: u16,
    path: String,
    fragment: Option<String>,
}

impl MoQUri {
    /// The host and the port, as they are in the URI. For AUTHORITY.
    pub fn authority(&self) -> &str {
        &self.authority
    }

    /// A name or an address. An IPv6 address has no brackets here.
    pub fn host(&self) -> &str {
        &self.host
    }

    /// The default one is 443.
    pub fn port(&self) -> u16 {
        self.port
    }

    /// With `?` and the query, if there is one. It may be empty. For PATH.
    pub fn path(&self) -> &str {
        &self.path
    }

    /// The server is still the same one. Only what it gets to see is different.
    pub(crate) fn ask_for(&mut self, authority: Option<&str>, path: Option<&str>) {
        if let Some(authority) = authority {
            authority.clone_into(&mut self.authority);
        }
        if let Some(path) = path {
            path.clone_into(&mut self.path);
        }
    }

    /// Without `#`.
    pub fn fragment(&self) -> Option<&str> {
        self.fragment.as_deref()
    }
}

impl FromStr for MoQUri {
    type Err = Error;

    /// The core checks the rest when it sends the parts.
    fn from_str(uri: &str) -> Result<Self, Error> {
        const SCHEME: &str = "moqt://";
        let scheme = uri.get(..SCHEME.len()).unwrap_or_default();
        if !scheme.eq_ignore_ascii_case(SCHEME) {
            return Err(Error::InvalidUri("it has to begin with moqt://"));
        }
        let rest = &uri[SCHEME.len()..];
        let (rest, fragment) = match rest.split_once('#') {
            Some((rest, fragment)) => (rest, Some(fragment.to_owned())),
            None => (rest, None),
        };
        let end = rest.find(['/', '?']).unwrap_or(rest.len());
        let (authority, path) = rest.split_at(end);
        if authority.contains('@') {
            // Passwords do not belong there, and nobody would look at them.
            return Err(Error::InvalidUri("it has a user name"));
        }
        let (host, port) = split_port(authority)?;
        let port = match port {
            None | Some("") => DEFAULT_PORT,
            Some(port) if port.bytes().all(|byte| byte.is_ascii_digit()) => port
                .parse()
                .map_err(|_| Error::InvalidUri("the port is too large"))?,
            Some(_) => return Err(Error::InvalidUri("the port is not a number")),
        };
        if host.is_empty() {
            return Err(Error::InvalidUri("it has no host"));
        }
        Ok(Self {
            authority: authority.to_owned(),
            host: host.to_owned(),
            port,
            path: path.to_owned(),
            fragment,
        })
    }
}

fn split_port(authority: &str) -> Result<(&str, Option<&str>), Error> {
    let Some(rest) = authority.strip_prefix('[') else {
        return Ok(match authority.split_once(':') {
            Some((host, port)) => (host, Some(port)),
            None => (authority, None),
        });
    };
    let invalid = Error::InvalidUri("the IPv6 address does not end");
    let (host, rest) = rest.split_once(']').ok_or(invalid)?;
    match rest.strip_prefix(':') {
        Some(port) => Ok((host, Some(port))),
        None if rest.is_empty() => Ok((host, None)),
        None => Err(Error::InvalidUri("something follows the IPv6 address")),
    }
}

impl fmt::Display for MoQUri {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "moqt://{}{}", self.authority, self.path)?;
        match &self.fragment {
            Some(fragment) => write!(f, "#{fragment}"),
            None => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_parts_of_a_uri() {
        for (text, host, port, authority, path) in [
            ("moqt://a.test", "a.test", 443, "a.test", ""),
            ("MOQT://a.test/", "a.test", 443, "a.test", "/"),
            ("moqt://a.test:/x", "a.test", 443, "a.test:", "/x"),
            (
                "moqt://a.test:1/x/y?z=/",
                "a.test",
                1,
                "a.test:1",
                "/x/y?z=/",
            ),
            ("moqt://a.test?z=1", "a.test", 443, "a.test", "?z=1"),
            (
                "moqt://192.0.2.1:65535",
                "192.0.2.1",
                65535,
                "192.0.2.1:65535",
                "",
            ),
            (
                "moqt://[2001:db8::1]:4433/x",
                "2001:db8::1",
                4433,
                "[2001:db8::1]:4433",
                "/x",
            ),
            ("moqt://[::1]", "::1", 443, "[::1]", ""),
        ] {
            let uri: MoQUri = text.parse().unwrap();
            let parts = (uri.host(), uri.port(), uri.authority(), uri.path());
            assert_eq!(parts, (host, port, authority, path), "{text}");
            assert_eq!(uri.fragment(), None);
            assert!(uri.to_string().eq_ignore_ascii_case(text), "{text}");
        }
    }

    /// The server never sees the fragment (6.1.1).
    #[test]
    fn a_fragment_stays_here() {
        for text in [
            "moqt://a.test/x?y#track:a/b?c#d",
            "moqt://a.test#track:a/b?c#d",
        ] {
            let uri: MoQUri = text.parse().unwrap();
            assert_eq!(uri.fragment(), Some("track:a/b?c#d"));
            assert_eq!(uri.authority(), "a.test");
            assert!(!uri.path().contains('#'));
            assert_eq!(uri.to_string(), text);
        }
    }

    #[test]
    fn what_is_no_uri_of_a_server() {
        for text in [
            "",
            "moqt:/a.test",
            "https://a.test",
            "é://a.test",
            "moqt://",
            "moqt://:4433",
            "moqt:///path",
            "moqt://?query",
            "moqt://a.test:x",
            "moqt://a.test:+1",
            "moqt://a.test:65536",
            "moqt://::1",
            "moqt://[::1",
            "moqt://[::1]x",
            "moqt://[]:1",
            "moqt://me@a.test",
        ] {
            let result = text.parse::<MoQUri>();
            assert!(matches!(result, Err(Error::InvalidUri(_))), "{text}");
        }
    }
}
