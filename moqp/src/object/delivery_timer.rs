//! How long the data of a subscription is worth sending (section 5.2).

use std::time::{Duration, Instant};

use crate::property;
use crate::property::{Extensions, TrackProperties};
use crate::property::{Properties, PropertyValue};
use crate::setters::setters;

/// The delivery timeouts of a subscription (section 5.2).
///
/// `None` and 0 mean that there is no timeout. Both the publisher and the subscriber can set them,
/// and the smaller one counts.
///
/// A session applies them to what it was given, so most applications do not need this type. It is
/// for whoever holds data back before it gets to a session, like a relay.
///
/// # Examples
///
/// ```
/// use std::time::Duration;
///
/// use moqp::object::DeliveryTimeouts;
///
/// let publisher = DeliveryTimeouts::default().with_object(Duration::from_secs(2));
/// let subscriber = DeliveryTimeouts::default().with_object(Duration::from_millis(500));
/// let effective = publisher.effective(subscriber);
/// assert_eq!(effective.object, Some(Duration::from_millis(500)));
/// ```
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct DeliveryTimeouts {
    /// OBJECT_DELIVERY_TIMEOUT: the time from the arrival of an object until it is handed to the
    /// transport.
    pub object: Option<Duration>,
    /// SUBGROUP_DELIVERY_TIMEOUT: the time from when all objects of the subgroup are known until
    /// the peer has acknowledged all of them.
    pub subgroup: Option<Duration>,
}

setters! {
    DeliveryTimeouts {
        with_object(object: Duration),
        with_subgroup(subgroup: Duration),
    }
}

impl DeliveryTimeouts {
    /// Creates the timeouts for objects and subgroups.
    pub const fn new(object: Option<Duration>, subgroup: Option<Duration>) -> Self {
        Self { object, subgroup }
    }

    /// Returns the timeouts that a publisher has set for its track.
    pub fn of_track(properties: &TrackProperties) -> Self {
        Self {
            object: properties.object_delivery_timeout,
            subgroup: properties.subgroup_delivery_timeout,
        }
    }

    /// Replaces the timeouts by those in the properties of an object or a track, as far as these
    /// have any.
    ///
    /// At draft 22, the first object of a subgroup can set them for its subgroup. A 0 there turns
    /// the timeout of the track off.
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

    /// Returns what counts if the publisher has set `self`: the smaller one of each two timeouts.
    #[must_use]
    pub fn effective(self, subscriber: Self) -> Self {
        Self {
            object: smaller(self.object, subscriber.object),
            subgroup: smaller(self.subgroup, subscriber.subgroup),
        }
    }

    /// Returns until when an object that has arrived at `at` may be sent, or `None` if there is no
    /// limit.
    pub fn object_deadline(self, at: Instant) -> Option<Instant> {
        at.checked_add(self.object.filter(|timeout| !timeout.is_zero())?)
    }

    /// Returns until when a subgroup must be acknowledged that was complete at `complete_at`, or
    /// `None` if there is no limit.
    pub fn subgroup_deadline(self, complete_at: Instant) -> Option<Instant> {
        complete_at.checked_add(self.subgroup.filter(|timeout| !timeout.is_zero())?)
    }

    /// Returns until when a datagram may be sent, or `None` if there is no limit. Both timeouts
    /// mean the same for datagrams.
    pub fn datagram_deadline(self, at: Instant) -> Option<Instant> {
        at.checked_add(smaller(self.object, self.subgroup)?)
    }
}

/// The smaller one of those that are set.
fn smaller(one: Option<Duration>, two: Option<Duration>) -> Option<Duration> {
    let timeouts = [one, two].into_iter().flatten();
    timeouts.filter(|timeout| !timeout.is_zero()).min()
}
