//! What the transports share. Nothing in here knows a transport library.

pub(super) mod guests;
pub(super) mod send_queue;
pub(crate) mod streams;
