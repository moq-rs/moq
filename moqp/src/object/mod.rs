//! Objects, and the pieces in which they travel.
//!
//! An object has an [`ObjectHeader`] and a payload. A session hands it over in pieces, as
//! [`TrackItem`]s, so that the beginning of a large object need not wait for its end. A
//! [`TrackConsumer`] takes them, and [`ObjectReceiver`] is one that makes whole objects of them.

pub(crate) mod consumers;
pub(crate) mod delivery_timer;
mod object_receiver;

use crate::property::Extensions;
use crate::setters::setters;

pub use self::consumers::{BeginSubgroupOptions, TrackConsumer, TrackItem};
pub use self::delivery_timer::DeliveryTimeouts;
pub use self::object_receiver::{ObjectOrigin, ObjectReceiver, ReceivedItem, ReceivedObject};

/// Names one data stream of a request: a subgroup, a fill, or the response to a FETCH.
///
/// Whoever sends the stream chooses the number, and it has to be unique within its request. For a
/// stream that arrives, the session chooses it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[non_exhaustive]
pub struct DataStreamId(pub u64);

impl DataStreamId {
    /// Creates an ID from its number.
    pub const fn new(id: u64) -> Self {
        Self(id)
    }
}

/// How the header of a subgroup says its Subgroup ID (section 11.3.1).
///
/// All three can mean the same ID. A relay has to keep the form, though.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum SubgroupIdFormat {
    /// The Subgroup ID is 0.
    Zero,
    /// The Subgroup ID is the ID of the first object on the stream.
    FirstObject,
    /// The header has this Subgroup ID.
    Present(u64),
}

/// All that is known of an object, except for its payload (section 11.1.1).
///
/// # Examples
///
/// ```
/// use moqp::object::ObjectHeader;
///
/// let header = ObjectHeader::new(12, 0).with_priority(20);
/// assert_eq!((header.group, header.id), (12, 0));
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct ObjectHeader {
    /// The Group ID.
    pub group: u64,
    /// The Subgroup ID. `None` for an object that travels as a datagram.
    ///
    /// On the stream of a subgroup, it has to be the ID of that subgroup.
    pub subgroup: Option<u64>,
    /// The Object ID.
    pub id: u64,
    /// The Publisher Priority. Smaller numbers go first. `None` stands for that of the track.
    pub priority: Option<u8>,
    /// Whether this is an object, or the end of a group or of the track.
    pub status: ObjectStatus,
    /// The properties of the object. See [`Properties`](crate::property::Properties).
    pub extensions: Extensions,
}

impl ObjectHeader {
    /// Creates the header of a normal object, without a subgroup, a priority of its own, or
    /// properties.
    pub fn new(group: u64, id: u64) -> Self {
        Self {
            group,
            subgroup: None,
            id,
            priority: None,
            status: ObjectStatus::Normal,
            extensions: Extensions::new(),
        }
    }
}

/// What an object stands for (section 11.1.1). All but [`Normal`](Self::Normal) have no payload.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum ObjectStatus {
    /// An object with a payload, which may be empty.
    #[default]
    Normal,
    /// The group has no objects from this ID on.
    EndOfGroup,
    /// The track has no objects from this location on.
    EndOfTrack,
}

// What a type cannot do without is in `new` alone, and what only the peer can send has no method.
setters! {
    ObjectHeader {
        with_subgroup(subgroup: u64),
        with_priority(priority: u8),
        with_status(status: ObjectStatus),
        with_extensions(extensions: Extensions),
    }
}
