//! What waits until the application takes it out of the handle of a request about namespaces.

use std::collections::BTreeMap;

use moqp::track::{FullTrackName, TrackNamespace};

/// So many tracks wait that the publisher has skipped.
const MAX_BLOCKED: usize = 1024;

/// What a publisher reports on a SUBSCRIBE_NAMESPACE or a SUBSCRIBE_TRACKS, in full names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Report {
    Namespace(TrackNamespace),
    NamespaceDone(TrackNamespace),
    PublishBlocked(FullTrackName),
}

/// What the application has not taken yet. It may be slow, and namespaces can come and go any
/// number of times. So for each of them only what is new to the application waits here. The core
/// limits how many there are.
#[derive(Debug, Default)]
pub(super) struct Reports {
    prefix: TrackNamespace,
    queue: BTreeMap<u64, Report>,
    next: u64,
    namespaces: BTreeMap<TrackNamespace, Known>,
    blocked: usize,
}

#[derive(Debug, Default)]
struct Known {
    /// The application has got it, and no end of it.
    is_taken: bool,
    /// What waits. If it is both, the end comes first.
    done: Option<u64>,
    namespace: Option<u64>,
}

impl Reports {
    pub(super) fn new(prefix: TrackNamespace) -> Self {
        Self {
            prefix,
            ..Self::default()
        }
    }

    /// What follows is relative to it. The core has forgotten all that does not match, and so
    /// do we.
    pub(super) fn set_prefix(&mut self, prefix: TrackNamespace) {
        let queue = &mut self.queue;
        self.namespaces.retain(|namespace, known| {
            let matches = namespace.starts_with(&prefix);
            if !matches {
                for position in [known.done, known.namespace].into_iter().flatten() {
                    queue.remove(&position);
                }
            }
            matches
        });
        self.prefix = prefix;
    }

    fn push(&mut self, report: Report) -> u64 {
        let position = self.next;
        self.next += 1;
        self.queue.insert(position, report);
        position
    }

    pub(super) fn on_namespace(&mut self, suffix: &TrackNamespace) {
        let namespace = self.prefix.join(suffix);
        let known = self.namespaces.get(&namespace);
        if known.is_none_or(|known| known.namespace.is_none()) {
            let position = self.push(Report::Namespace(namespace.clone()));
            self.namespaces.entry(namespace).or_default().namespace = Some(position);
        }
    }

    pub(super) fn on_namespace_done(&mut self, suffix: &TrackNamespace) {
        let namespace = self.prefix.join(suffix);
        let Some(known) = self.namespaces.get_mut(&namespace) else {
            return;
        };
        if let Some(position) = known.namespace.take() {
            self.queue.remove(&position);
        }
        if !known.is_taken {
            self.namespaces.remove(&namespace);
        } else if known.done.is_none() {
            let position = self.push(Report::NamespaceDone(namespace.clone()));
            self.namespaces.entry(namespace).or_default().done = Some(position);
        }
    }

    /// If too many wait, the oldest ones go.
    pub(super) fn on_publish_blocked(&mut self, suffix: &TrackNamespace, track_name: bytes::Bytes) {
        let full_track_name = FullTrackName::new(self.prefix.join(suffix), track_name);
        self.push(Report::PublishBlocked(full_track_name));
        self.blocked += 1;
        if self.blocked > MAX_BLOCKED {
            // Nothing else comes on a SUBSCRIBE_TRACKS.
            self.pop();
        }
    }

    pub(super) fn pop(&mut self) -> Option<Report> {
        let (_, report) = self.queue.pop_first()?;
        match &report {
            Report::Namespace(namespace) => {
                if let Some(known) = self.namespaces.get_mut(namespace) {
                    known.is_taken = true;
                    known.namespace = None;
                }
            }
            Report::NamespaceDone(namespace) => {
                if let Some(known) = self.namespaces.get_mut(namespace) {
                    known.is_taken = false;
                    known.done = None;
                    if known.namespace.is_none() {
                        self.namespaces.remove(namespace);
                    }
                }
            }
            Report::PublishBlocked(_) => self.blocked -= 1,
        }
        Some(report)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn name(field: &'static str) -> TrackNamespace {
        TrackNamespace::new([field])
    }

    fn full(field: &'static str) -> TrackNamespace {
        TrackNamespace::new(["prefix", field])
    }

    fn all(reports: &mut Reports) -> Vec<Report> {
        std::iter::from_fn(|| reports.pop()).collect()
    }

    #[test]
    fn only_what_is_new_waits() {
        let mut reports = Reports::new(name("prefix"));
        for _ in 0..1000 {
            reports.on_namespace(&name("a"));
            reports.on_namespace_done(&name("a"));
        }
        assert_eq!(all(&mut reports), []);
        reports.on_namespace(&name("a"));
        reports.on_namespace(&name("b"));
        reports.on_namespace(&name("a"));
        let expected = [Report::Namespace(full("a")), Report::Namespace(full("b"))];
        assert_eq!(all(&mut reports), expected);
        // The application has it, so it learns that there is another one.
        for _ in 0..1000 {
            reports.on_namespace_done(&name("a"));
            reports.on_namespace(&name("a"));
        }
        assert_eq!(reports.queue.len(), 2);
        let expected = [
            Report::NamespaceDone(full("a")),
            Report::Namespace(full("a")),
        ];
        assert_eq!(all(&mut reports), expected);
        reports.on_namespace_done(&name("a"));
        assert_eq!(all(&mut reports), [Report::NamespaceDone(full("a"))]);
        reports.on_namespace_done(&name("b"));
        assert_eq!(all(&mut reports), [Report::NamespaceDone(full("b"))]);
        assert!(reports.namespaces.is_empty());
    }

    #[test]
    fn a_new_prefix_takes_the_others_away() {
        let mut reports = Reports::new(name("prefix"));
        reports.on_namespace(&name("a"));
        reports.on_namespace(&name("b"));
        reports.pop();
        reports.on_namespace_done(&name("a"));
        reports.on_namespace(&name("a"));
        reports.set_prefix(full("b"));
        reports.on_namespace_done(&TrackNamespace::default());
        reports.on_namespace(&name("c"));
        let namespace = TrackNamespace::new(["prefix", "b", "c"]);
        assert_eq!(all(&mut reports), [Report::Namespace(namespace)]);
        assert_eq!(reports.namespaces.len(), 1);
    }

    #[test]
    fn skipped_tracks_have_a_limit() {
        let mut reports = Reports::new(name("prefix"));
        for id in 0..MAX_BLOCKED + 3 {
            reports.on_publish_blocked(&name("a"), id.to_string().into());
        }
        let first = FullTrackName::new(full("a"), "3");
        assert_eq!(reports.pop(), Some(Report::PublishBlocked(first)));
        assert_eq!(all(&mut reports).len(), MAX_BLOCKED - 1);
        assert_eq!(reports.blocked, 0);
    }
}
