//! Datagrams that nobody can take yet.

use std::collections::VecDeque;
use std::time::Instant;

use bytes::Bytes;

use crate::object::ObjectHeader;
use crate::object::consumers::ITEM_BYTES;

// moxygen has the first two numbers.
pub(crate) const MAX_HELD_DATAGRAM_ALIASES: usize = 10;
pub(crate) const MAX_HELD_DATAGRAMS: usize = 30;
pub(crate) const MAX_HELD_DATAGRAM_BYTES: usize = 1 << 20;

/// A datagram that nobody can take yet.
#[derive(Debug)]
pub(super) struct HeldDatagram {
    pub(super) header: ObjectHeader,
    pub(super) payload: Bytes,
    pub(super) last_in_group: bool,
    pub(super) at: Instant,
}

#[derive(Debug, Default)]
pub(super) struct HeldDatagrams {
    /// By alias, the oldest alias first.
    aliases: VecDeque<(u64, Vec<HeldDatagram>)>,
    bytes: usize,
}

impl HeldDatagrams {
    pub(super) fn take(&mut self, alias: u64) -> Vec<HeldDatagram> {
        let find = |(other, _): &(u64, _)| *other == alias;
        let Some(index) = self.aliases.iter().position(find) else {
            return Vec::new();
        };
        let datagrams = self.aliases.remove(index).map(|(_, datagrams)| datagrams);
        let datagrams = datagrams.unwrap_or_default();
        self.bytes -= datagrams.iter().map(HeldDatagram::bytes).sum::<usize>();
        datagrams
    }

    pub(super) fn retain(&mut self, alias: u64, keep: impl Fn(&HeldDatagram) -> bool) {
        for (_, datagrams) in self.aliases.iter_mut().filter(|(other, _)| *other == alias) {
            datagrams.retain(|datagram| {
                let keep = keep(datagram);
                if !keep {
                    self.bytes -= datagram.bytes();
                }
                keep
            });
        }
    }

    #[cfg(test)]
    pub(super) fn check(&self) {
        let datagrams = self.aliases.iter().flat_map(|(_, all)| all);
        let bytes: usize = datagrams.map(HeldDatagram::bytes).sum();
        assert_eq!(self.bytes, bytes);
    }

    #[cfg(test)]
    pub(super) fn bytes(&self) -> usize {
        self.bytes
    }

    /// `false`: there is no room.
    pub(super) fn push(&mut self, alias: u64, datagram: HeldDatagram) -> bool {
        if self.bytes + datagram.bytes() > MAX_HELD_DATAGRAM_BYTES {
            return false;
        }
        let find = |(other, _): &(u64, _)| *other == alias;
        let index = match self.aliases.iter().position(find) {
            Some(index) => index,
            None => {
                // The oldest one has waited the longest, and in vain.
                if self.aliases.len() >= MAX_HELD_DATAGRAM_ALIASES
                    && let Some(&(oldest, _)) = self.aliases.front()
                {
                    self.take(oldest);
                }
                self.aliases.push_back((alias, Vec::new()));
                self.aliases.len() - 1
            }
        };
        let datagrams = &mut self.aliases[index].1;
        if datagrams.len() >= MAX_HELD_DATAGRAMS {
            return false;
        }
        self.bytes += datagram.bytes();
        datagrams.push(datagram);
        true
    }
}

impl HeldDatagram {
    fn bytes(&self) -> usize {
        ITEM_BYTES + self.payload.len() + self.header.extensions.len()
    }
}
