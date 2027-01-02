//! The events that wait for the application, in order and by request.
//!
//! Those that it needs are always kept, so if there are too many, the session reads less from the
//! peer. Optional ones have a limit of their own, and an application that does not take them loses
//! some.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use crate::event_size::event_bytes;
use crate::message::ControlMessage;
use crate::{Event, Ready, RequestId, Timed};

/// So many events that the application needs may wait before the session reads less. At half of
/// it, all is as before.
pub(crate) const MAX_REQUIRED_EVENTS: usize = 1024;
/// The same for what is in them.
pub(crate) const MAX_REQUIRED_BYTES: usize = 1 << 20;
/// Optional events that wait at most.
pub(crate) const MAX_OPTIONAL_EVENTS: usize = 1024;
/// Bytes of the messages in them at most.
pub(crate) const MAX_OPTIONAL_BYTES: usize = 1 << 20;

/// An event, and its number among all of them.
type Numbered = (u64, Timed<Event>);

/// Events in the order in which they happened. An application that does not read
/// optional ones fast enough loses the oldest of them, and never another one.
///
/// Each event is here once. It can come out in its turn among all events, or among those of its
/// request.
#[derive(Debug)]
pub(crate) struct EventQueue {
    /// Of the next event.
    number: u64,
    /// Where each event is that the application needs, and how much is in it.
    order: BTreeMap<u64, (Place, usize)>,
    /// In all of them.
    bytes: usize,
    /// There were too many, and it is still more than half as many.
    is_full: bool,
    /// Always the constant, but for tests.
    max_events: usize,
    /// Requests of the peer that the application has not seen.
    openings: BTreeMap<u64, Timed<Event>>,
    /// Those of no request.
    common: VecDeque<Numbered>,
    requests: BTreeMap<RequestId, RequestEvents>,
    ready: BTreeSet<Ready>,
    /// Requests that are over, with updates in the queue that nobody can answer any more.
    ended: BTreeSet<RequestId>,

    optional: VecDeque<Numbered>,
    optional_bytes: usize,
    lost: u64,
}

impl Default for EventQueue {
    fn default() -> Self {
        Self {
            number: 0,
            order: BTreeMap::new(),
            bytes: 0,
            is_full: false,
            max_events: MAX_REQUIRED_EVENTS,
            openings: BTreeMap::new(),
            common: VecDeque::new(),
            requests: BTreeMap::new(),
            ready: BTreeSet::new(),
            ended: BTreeSet::new(),
            optional: VecDeque::new(),
            optional_bytes: 0,
            lost: 0,
        }
    }
}

/// Which queue has an event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Place {
    Opening(RequestId),
    Common,
    Signal(RequestId),
    Update(RequestId),
}

impl Place {
    /// `owner`: the request that the event belongs to. For an update, that is not the one that it
    /// names.
    fn of(event: &Event, owner: Option<RequestId>) -> Self {
        match (event, owner) {
            (_, None) => Self::Common,
            (Event::Control { message, .. }, Some(owner)) => match message {
                ControlMessage::RequestUpdate(_) => Self::Update(owner),
                message if message.starts_request() => Self::Opening(owner),
                _ => Self::Signal(owner),
            },
            (_, Some(owner)) => Self::Signal(owner),
        }
    }

    fn owner(self) -> Option<RequestId> {
        match self {
            Self::Common => None,
            Self::Opening(owner) | Self::Signal(owner) | Self::Update(owner) => Some(owner),
        }
    }
}

/// What waits for one request.
#[derive(Debug, Default)]
struct RequestEvents {
    /// The number of its opening. Before the application has that, it cannot accept the request, so
    /// only a cancellation can follow.
    opening: Option<u64>,
    signals: VecDeque<Numbered>,
    updates: VecDeque<Numbered>,
}

impl RequestEvents {
    fn is_empty(&self) -> bool {
        self.opening.is_none() && self.signals.is_empty() && self.updates.is_empty()
    }

    fn is_cancelled(&self) -> bool {
        let is_cancel = |event: &Event| matches!(event, Event::Cancel { .. });
        self.signals
            .front()
            .is_some_and(|(_, event)| is_cancel(&event.message))
    }
}

impl EventQueue {
    /// `owner`: the request that the event belongs to, if there is one.
    pub(crate) fn push(&mut self, event: Timed<Event>, owner: Option<RequestId>) {
        let place = Place::of(&event.message, owner);
        let numbered = (self.number, event);
        let bytes = event_bytes(&numbered.1.message);
        self.order.insert(self.number, (place, bytes));
        self.number += 1;
        self.bytes += bytes;
        self.is_full |= self.order.len() >= self.max_events || self.bytes >= MAX_REQUIRED_BYTES;
        match place {
            Place::Opening(request_id) => {
                if self.openings.is_empty() {
                    self.ready.insert(Ready::Request);
                }
                let (number, event) = numbered;
                self.openings.insert(number, event);
                self.requests.entry(request_id).or_default().opening = Some(number);
            }
            Place::Common => {
                self.ready.insert(Ready::SessionEvent);
                self.common.push_back(numbered);
            }
            Place::Signal(request_id) => {
                let request = self.requests.entry(request_id).or_default();
                if request.signals.is_empty() && request.opening.is_none() {
                    self.ready.insert(Ready::Signal(request_id));
                }
                request.signals.push_back(numbered);
            }
            Place::Update(request_id) => {
                let request = self.requests.entry(request_id).or_default();
                if request.updates.is_empty() {
                    self.ready.insert(Ready::Update(request_id));
                }
                request.updates.push_back(numbered);
            }
        }
    }

    pub(crate) fn push_optional(&mut self, event: Timed<Event>) {
        self.ready.insert(Ready::SessionEvent);
        self.optional_bytes += event_bytes(&event.message);
        self.optional.push_back((self.number, event));
        self.number += 1;
        while self.optional.len() > MAX_OPTIONAL_EVENTS || self.optional_bytes > MAX_OPTIONAL_BYTES
        {
            self.pop_optional();
            self.lost += 1;
        }
    }

    // --- The limit

    /// So much waits that the session should bring no more.
    pub(crate) fn is_full(&self) -> bool {
        self.is_full
    }

    /// Whether `pop` has something.
    pub(crate) fn is_empty(&self) -> bool {
        self.order.is_empty()
    }

    /// Whether something of this request waits.
    pub(crate) fn has_events(&self, request_id: RequestId) -> bool {
        self.requests.contains_key(&request_id)
    }

    /// Whether a request of the peer waits that the application has not seen.
    pub(crate) fn has_openings(&self) -> bool {
        !self.openings.is_empty()
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.order.len()
    }

    #[cfg(test)]
    pub(crate) fn set_max_events(&mut self, max: usize) {
        self.max_events = max;
    }

    // --- In order

    /// With the request that it belongs to.
    pub(crate) fn pop(&mut self) -> Option<(Option<RequestId>, Timed<Event>)> {
        let next = self.order.first_key_value();
        let next = next.map(|(number, (place, _))| (*number, *place));
        let optional = self.optional.front().map(|(number, _)| *number);
        match next {
            Some((number, place)) if optional.is_none_or(|optional| number < optional) => {
                self.pop_from(place).map(|event| (place.owner(), event))
            }
            _ => self.next_optional().map(|event| (None, event)),
        }
    }

    // --- By request

    /// What has got its first event since it was asked for. What anybody may take, and not only the
    /// owner of a request, comes again as long as something is left.
    pub(crate) fn pop_ready(&mut self) -> Option<Ready> {
        self.ready.pop_first()
    }

    /// Throws away the updates that nobody can answer. `false`: there are none.
    pub(crate) fn drop_dead_updates(&mut self) -> bool {
        let has_any = !self.ended.is_empty();
        while let Some(request_id) = self.ended.pop_first() {
            while self.pop_from(Place::Update(request_id)).is_some() {}
        }
        has_any
    }

    /// The oldest request that the application has not seen. `Err`: it is over already, and nothing
    /// is left of it here.
    pub(crate) fn pop_opening(&mut self) -> Option<Result<Timed<Event>, RequestId>> {
        let number = self.openings.first_key_value().map(|(number, _)| *number)?;
        let Some(&(Place::Opening(request_id), _)) = self.order.get(&number) else {
            return None;
        };
        let request = self.requests.get(&request_id);
        if request.is_some_and(RequestEvents::is_cancelled) {
            self.discard(request_id);
            return Some(Err(request_id));
        }
        let opening = self.pop_from(Place::Opening(request_id));
        if !self.openings.is_empty() {
            self.ready.insert(Ready::Request);
        }
        opening.map(Ok)
    }

    /// Those of no request, with the optional ones.
    pub(crate) fn pop_common(&mut self) -> Option<Timed<Event>> {
        let number = |queue: &VecDeque<Numbered>| queue.front().map(|(number, _)| *number);
        let event = match (number(&self.common), number(&self.optional)) {
            (Some(common), optional) if optional.is_none_or(|optional| common < optional) => {
                self.pop_from(Place::Common)
            }
            _ => self.next_optional(),
        };
        if !self.common.is_empty() || !self.optional.is_empty() {
            self.ready.insert(Ready::SessionEvent);
        }
        event
    }

    pub(crate) fn pop_signal(&mut self, request_id: RequestId) -> Option<Timed<Event>> {
        self.pop_from(Place::Signal(request_id))
    }

    pub(crate) fn pop_update(&mut self, request_id: RequestId) -> Option<Timed<Event>> {
        self.pop_from(Place::Update(request_id))
    }

    /// Nobody can answer its updates any more.
    pub(crate) fn on_request_ended(&mut self, request_id: RequestId) {
        let request = self.requests.get(&request_id);
        if request.is_some_and(|request| !request.updates.is_empty()) {
            self.ended.insert(request_id);
        }
    }

    /// Throws away all that waits for a request. Returns its signals.
    pub(crate) fn discard(&mut self, request_id: RequestId) -> Vec<Timed<Event>> {
        self.pop_from(Place::Opening(request_id));
        while self.pop_from(Place::Update(request_id)).is_some() {}
        std::iter::from_fn(|| self.pop_from(Place::Signal(request_id))).collect()
    }

    /// The first event of one queue.
    fn pop_from(&mut self, place: Place) -> Option<Timed<Event>> {
        let (number, event) = match place {
            Place::Common => self.common.pop_front()?,
            Place::Opening(request_id) => {
                let request = self.requests.get_mut(&request_id)?;
                let number = request.opening.take()?;
                (number, self.openings.remove(&number)?)
            }
            Place::Signal(request_id) => self.requests.get_mut(&request_id)?.signals.pop_front()?,
            Place::Update(request_id) => self.requests.get_mut(&request_id)?.updates.pop_front()?,
        };
        let (_, bytes) = self.order.remove(&number)?;
        self.bytes -= bytes;
        self.is_full &=
            self.order.len() > self.max_events / 2 || self.bytes > MAX_REQUIRED_BYTES / 2;
        self.forget_empty(place);
        Some(event)
    }

    /// An application that reads in order never asks what is ready, so nothing may be left here.
    fn forget_empty(&mut self, place: Place) {
        let (Place::Opening(request_id) | Place::Signal(request_id) | Place::Update(request_id)) =
            place
        else {
            return self.forget_empty_common();
        };
        if self.openings.is_empty() {
            self.ready.remove(&Ready::Request);
        }
        let Some(request) = self.requests.get(&request_id) else {
            return;
        };
        if request.signals.is_empty() {
            self.ready.remove(&Ready::Signal(request_id));
        }
        if request.updates.is_empty() {
            self.ready.remove(&Ready::Update(request_id));
            self.ended.remove(&request_id);
        }
        if request.is_empty() {
            self.requests.remove(&request_id);
        }
    }

    fn forget_empty_common(&mut self) {
        if self.common.is_empty() && self.optional.is_empty() {
            self.ready.remove(&Ready::SessionEvent);
        }
    }

    // --- Optional events

    fn next_optional(&mut self) -> Option<Timed<Event>> {
        // The lost ones were older than the oldest that is left.
        if self.lost > 0 {
            let now = self.optional.front()?.1.now;
            let count = std::mem::take(&mut self.lost);
            return Some(Timed::new(now, Event::Lost { count }));
        }
        let event = self.pop_optional();
        self.forget_empty_common();
        event
    }

    fn pop_optional(&mut self) -> Option<Timed<Event>> {
        let (_, event) = self.optional.pop_front()?;
        self.optional_bytes -= event_bytes(&event.message);
        Some(event)
    }

    // --- For tests

    /// Requests of which something is left.
    #[cfg(test)]
    pub(crate) fn leftovers(&self) -> Vec<(&'static str, usize)> {
        let requests = self.requests.len();
        vec![
            ("events", self.order.len() + requests),
            ("ended", self.ended.len()),
        ]
    }

    #[cfg(test)]
    pub(crate) fn check(&self) {
        let mut order = BTreeMap::new();
        order.extend(
            self.common
                .iter()
                .map(|(number, _)| (*number, Place::Common)),
        );
        for (request_id, request) in &self.requests {
            assert!(!request.is_empty(), "{request_id:?}");
            let opening = request.opening;
            assert!(opening.is_none_or(|number| self.openings.contains_key(&number)));
            order.extend(opening.map(|number| (number, Place::Opening(*request_id))));
            if opening.is_some() {
                assert!(request.updates.is_empty() && request.signals.len() < 2);
                assert_eq!(request.is_cancelled(), request.signals.len() == 1);
            }
            let signals = request.signals.iter();
            order.extend(signals.map(|(number, _)| (*number, Place::Signal(*request_id))));
            let updates = request.updates.iter();
            order.extend(updates.map(|(number, _)| (*number, Place::Update(*request_id))));
        }
        let places = self
            .order
            .iter()
            .map(|(number, (place, _))| (*number, *place));
        assert_eq!(places.collect::<BTreeMap<_, _>>(), order);
        let bytes = self.order.values().map(|(_, bytes)| bytes);
        assert_eq!(self.bytes, bytes.sum());
        let (events, max) = (self.order.len(), self.max_events);
        if self.is_full {
            assert!(events > max / 2 || self.bytes > MAX_REQUIRED_BYTES / 2);
        } else {
            assert!(events < max && self.bytes < MAX_REQUIRED_BYTES);
        }
        let is_waiting = |entry: &Ready| match entry {
            Ready::Request => !self.openings.is_empty(),
            Ready::SessionEvent => !self.common.is_empty() || !self.optional.is_empty(),
            Ready::Signal(id) => !self.requests[id].signals.is_empty(),
            Ready::Update(id) => !self.requests[id].updates.is_empty(),
            Ready::Data(_) => true,
        };
        assert!(self.ready.iter().all(is_waiting), "{:?}", self.ready);
    }
}
