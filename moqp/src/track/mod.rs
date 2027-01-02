//! The names of tracks, and positions in them.

mod known_namespaces;

use bytes::Bytes;

pub use self::known_namespaces::KnownNamespaces;

/// The position of an object in its track: a Group ID and an Object ID (section 8.2).
///
/// Locations are ordered by group first, and by object within a group.
///
/// # Examples
///
/// ```
/// use moqp::track::AbsoluteLocation;
///
/// assert!(AbsoluteLocation::new(1, 99) < AbsoluteLocation::new(2, 0));
/// ```
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[non_exhaustive]
pub struct AbsoluteLocation {
    /// The Group ID.
    pub group: u64,
    /// The Object ID within the group.
    pub object: u64,
}

impl AbsoluteLocation {
    /// The first location of all, object 0 of group 0.
    pub const MIN: Self = Self::new(0, 0);

    /// Creates a location from a Group ID and an Object ID.
    pub const fn new(group: u64, object: u64) -> Self {
        Self { group, object }
    }
}

/// The namespace of a track: a sequence of fields (section 8.7).
///
/// A valid namespace has at most 32 fields, none of them empty, and 4,096 bytes in all. The session
/// checks this when it sends one, and refuses it with an error.
///
/// # Examples
///
/// ```
/// use moqp::track::TrackNamespace;
///
/// let namespace = TrackNamespace::new(["example.com", "meeting", "alice"]);
/// let prefix = TrackNamespace::new(["example.com", "meeting"]);
///
/// assert!(namespace.starts_with(&prefix));
/// let suffix = namespace.strip_prefix(&prefix).unwrap();
/// assert_eq!(suffix, TrackNamespace::new(["alice"]));
/// assert_eq!(prefix.join(&suffix), namespace);
/// ```
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[non_exhaustive]
pub struct TrackNamespace(pub Vec<Bytes>);

impl TrackNamespace {
    /// Creates a namespace from its fields.
    pub fn new(fields: impl IntoIterator<Item = impl Into<Bytes>>) -> Self {
        Self(fields.into_iter().map(Into::into).collect())
    }

    /// Returns `true` if the namespace matches the prefix, field by field (section 2.4.2).
    pub fn starts_with(&self, prefix: &Self) -> bool {
        self.0.starts_with(&prefix.0)
    }

    /// Returns the fields that follow the prefix, as NAMESPACE carries them.
    ///
    /// Returns `None` if the namespace does not start with the prefix.
    pub fn strip_prefix(&self, prefix: &Self) -> Option<Self> {
        let suffix = self.0.strip_prefix(&prefix.0[..])?;
        Some(Self(suffix.to_vec()))
    }

    /// Puts a prefix, which is `self`, and the suffix behind it together to a whole namespace.
    pub fn join(&self, suffix: &Self) -> Self {
        Self(self.0.iter().chain(&suffix.0).cloned().collect())
    }
}

/// The full name of a track: its namespace and its name (section 2.4.1).
///
/// Both together may have at most 4,096 bytes.
///
/// # Examples
///
/// ```
/// use moqp::track::{FullTrackName, TrackNamespace};
///
/// let namespace = TrackNamespace::new(["example.com", "meeting"]);
/// let track = FullTrackName::new(namespace, "audio");
/// assert_eq!(track.track_name, "audio");
/// ```
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[non_exhaustive]
pub struct FullTrackName {
    /// The namespace that the track belongs to.
    pub track_namespace: TrackNamespace,
    /// The name within the namespace. It is a sequence of bytes, and need not be text.
    pub track_name: Bytes,
}

impl FullTrackName {
    /// Creates a name from its two parts.
    pub fn new(track_namespace: TrackNamespace, track_name: impl Into<Bytes>) -> Self {
        Self {
            track_namespace,
            track_name: track_name.into(),
        }
    }
}
