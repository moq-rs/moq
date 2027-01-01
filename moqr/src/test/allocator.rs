//! Counts what each thread has allocated. Each test runs on a thread of its own.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

struct Counting;

#[global_allocator]
static ALLOCATOR: Counting = Counting;

thread_local! {
    static LIVE: Cell<isize> = const { Cell::new(0) };
    static PEAK: Cell<isize> = const { Cell::new(0) };
}

/// What another thread frees counts there, so a number can be negative.
fn add(bytes: isize) {
    // At the end of a thread, nobody asks any more.
    let _ = LIVE.try_with(|live| {
        live.set(live.get() + bytes);
        let _ = PEAK.try_with(|peak| peak.set(peak.get().max(live.get())));
    });
}

// SAFETY: `System` does all the work, and gets what we got.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        add(layout.size() as isize);
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, pointer: *mut u8, layout: Layout) {
        add(-(layout.size() as isize));
        unsafe { System.dealloc(pointer, layout) }
    }
}

/// Bytes that this thread has allocated since then, without those that it has freed.
pub(super) struct Meter(isize);

impl Meter {
    pub(super) fn new() -> Self {
        let live = LIVE.get();
        PEAK.set(live);
        Self(live)
    }

    pub(super) fn live(&self) -> usize {
        usize::try_from(LIVE.get() - self.0).unwrap_or(0)
    }

    /// The most at any time since then. A reallocation counts the old and the new one.
    pub(super) fn peak(&self) -> usize {
        usize::try_from(PEAK.get() - self.0).unwrap_or(0)
    }
}
