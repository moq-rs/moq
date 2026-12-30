//! How long the data of a subscription is worth sending (5.2).

use std::time::{Duration, Instant};

use crate::moq_track_properties::{Properties, PropertyValue, property};
use crate::{Extensions, TrackProperties};

/// `None` or 0: no timeout.
///
/// The session keeps to them for what it was given. Whoever holds data back needs them as well.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct DeliveryTimeouts {
    /// From the arrival of an object until it is handed to the transport.
    pub object: Option<Duration>,
    /// From the moment when all objects of the subgroup are known, until the
    /// peer has acknowledged all of them.
    pub subgroup: Option<Duration>,
}

impl DeliveryTimeouts {
    pub const fn new(object: Option<Duration>, subgroup: Option<Duration>) -> Self {
        Self { object, subgroup }
    }

    pub fn of_track(properties: &TrackProperties) -> Self {
        Self {
            object: properties.object_delivery_timeout,
            subgroup: properties.subgroup_delivery_timeout,
        }
    }

    /// With what the properties of an object or a track say.
    ///
    /// Draft 22: the first object of a subgroup may set them for its subgroup.
    /// A 0 there turns the timeout of the track off.
    pub fn override_with(&mut self, extensions: &Extensions) {
        let mut found = Self::default();
        if let Some(immutable) = found.add(extensions) {
            found.add(&immutable);
        }
        self.object = found.object.or(self.object);
        self.subgroup = found.subgroup.or(self.subgroup);
    }

    /// If a property is there twice, the first one counts, as for a track. What
    /// cannot be read is for the application to judge.
    /// Returns the immutable ones, which are nested.
    fn add(&mut self, extensions: &Extensions) -> Option<Extensions> {
        let mut immutable = None;
        for (key, value) in Properties::new(extensions.clone()).map_while(Result::ok) {
            match value {
                PropertyValue::Integer(value) => {
                    let timeout = match key {
                        property::OBJECT_DELIVERY_TIMEOUT => &mut self.object,
                        property::SUBGROUP_DELIVERY_TIMEOUT => &mut self.subgroup,
                        _ => continue,
                    };
                    timeout.get_or_insert(Duration::from_millis(value));
                }
                PropertyValue::Bytes(value) if key == property::IMMUTABLE_PROPERTIES => {
                    immutable.get_or_insert(value);
                }
                PropertyValue::Bytes(_) => {}
            }
        }
        immutable
    }

    /// What counts if the publisher says `self`: of two timeouts, the smaller.
    #[must_use]
    pub fn effective(self, subscriber: Self) -> Self {
        Self {
            object: smaller(self.object, subscriber.object),
            subgroup: smaller(self.subgroup, subscriber.subgroup),
        }
    }

    /// For an object that arrived at `at`. `None`: never, or too far away for the
    /// clock.
    pub fn object_deadline(self, at: Instant) -> Option<Instant> {
        at.checked_add(self.object.filter(|timeout| !timeout.is_zero())?)
    }

    pub fn subgroup_deadline(self, complete_at: Instant) -> Option<Instant> {
        complete_at.checked_add(self.subgroup.filter(|timeout| !timeout.is_zero())?)
    }

    /// Both timeouts mean the same for a datagram.
    pub fn datagram_deadline(self, at: Instant) -> Option<Instant> {
        at.checked_add(smaller(self.object, self.subgroup)?)
    }
}

/// The smaller one of those that are set.
fn smaller(one: Option<Duration>, two: Option<Duration>) -> Option<Duration> {
    let timeouts = [one, two].into_iter().flatten();
    timeouts.filter(|timeout| !timeout.is_zero()).min()
}
