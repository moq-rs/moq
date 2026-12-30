/// Fixed before the session starts, by ALPN or the WebTransport protocol.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[non_exhaustive]
pub enum Version {
    Draft18,
    Draft22,
}

impl Version {
    /// Every version, the newest first.
    pub const ALL: &'static [Version] = &[Version::Draft22, Version::Draft18];

    pub fn from_alpn(name: &str) -> Option<Self> {
        Self::ALL.iter().copied().find(|v| v.alpn() == name)
    }

    /// The name for ALPN, and for `WT-Available-Protocols`.
    pub fn alpn(self) -> &'static str {
        match self {
            Version::Draft18 => "moqt-18",
            Version::Draft22 => "moqt-22",
        }
    }
}
