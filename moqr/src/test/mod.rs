// An application has to write it this way: the types of `moqp` are `non_exhaustive`.
#![allow(clippy::field_reassign_with_default)]
// One range is not the numbers in it.
#![allow(clippy::single_range_in_vec_init)]

mod allocator;
mod cache_test;
mod item_queue_test;
mod location_ranges_test;
mod relay_net;
mod relay_random_test;
mod relay_test;
mod subscription_forwarder_test;

/// The same numbers each time (xorshift).
pub(crate) struct Random(pub(crate) u64);

impl Random {
    pub(crate) fn below(&mut self, limit: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 16) % limit
    }

    pub(crate) fn is_one_in(&mut self, n: u64) -> bool {
        self.below(n) == 0
    }
}
