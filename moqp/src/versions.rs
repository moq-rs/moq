//! The versions of the protocol, and their names.

/// A version of the MoQ Transport protocol.
///
/// Both sides agree on it before the session starts: by ALPN on native QUIC, and by
/// `WT-Available-Protocols` on WebTransport. Newer versions are greater than older ones.
///
/// # Examples
///
/// ```
/// use moqp::Version;
///
/// assert_eq!(Version::from_alpn("moqt-22"), Some(Version::Draft22));
/// assert_eq!(Version::Draft18.alpn(), "moqt-18");
/// assert_eq!(Version::from_alpn("h3"), None);
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[non_exhaustive]
pub enum Version {
    /// `draft-ietf-moq-transport-18`.
    Draft18,
    /// `draft-ietf-moq-transport-22`.
    Draft22,
}

impl Version {
    /// All versions that this crate speaks, the newest one first. That is also the order in which
    /// to offer them.
    pub const ALL: &'static [Version] = &[Version::Draft22, Version::Draft18];

    /// Returns the version with this name, or `None` if this crate does not speak it.
    pub fn from_alpn(name: &str) -> Option<Self> {
        Self::ALL.iter().copied().find(|v| v.alpn() == name)
    }

    /// Returns the name for ALPN and for `WT-Available-Protocols`.
    pub fn alpn(self) -> &'static str {
        match self {
            Version::Draft18 => "moqt-18",
            Version::Draft22 => "moqt-22",
        }
    }
}
