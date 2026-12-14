//! The time data page user space reads the clocks from without a system
//! call (a Linux vDSO's vvar page), where the platform lets user code read a
//! counter: the kernel keeps on it how to turn that counter into its own
//! monotonic clock, and the wall clock's offset from that.

use crate::{environment::PAGE_SIZE, mem::page::ContiguousPages, sync::Once};
use core::sync::atomic::{AtomicU32, Ordering};

/// A counter user code can read, and how the kernel's monotonic clock
/// follows from it: at `counter`, the clock read `nanoseconds`, and it
/// advances `multiplier` / 2^32 nanoseconds per tick.
#[derive(Clone, Copy, Debug)]
pub struct UserCounter {
    pub counter: u64,
    pub multiplier: u64,
    pub nanoseconds: u64,
}

/// The page's layout, which readers rely on: offsets are part of their ABI.
#[repr(C)]
struct TimeData {
    /// Odd while the kernel rewrites the rest.
    sequence: AtomicU32,
    _pad: u32,
    counter: u64,
    multiplier: u64,
    nanoseconds: u64,
    /// Unix nanoseconds less monotonic nanoseconds, when `wall_valid`.
    wall_offset: i64,
    wall_valid: u32,
}

/// Byte offsets of [`TimeData`]'s fields, for code that reads the page.
pub mod offset {
    pub const SEQUENCE: usize = 0;
    pub const COUNTER: usize = 8;
    pub const MULTIPLIER: usize = 16;
    pub const NANOSECONDS: usize = 24;
    pub const WALL_OFFSET: usize = 32;
    pub const WALL_VALID: usize = 40;
}

struct Page {
    pages: ContiguousPages,
    writer: crate::sync::IrqSpinLock<()>,
}

// Only the writer changes the page, under its lock.
unsafe impl Send for Page {}
unsafe impl Sync for Page {}

static PAGE: Once<Option<Page>> = Once::new();

/// The time data page's physical address, if the platform has a counter
/// user code can read. Made on first use.
pub(crate) fn data_page() -> Option<u64> {
    PAGE.call_once(|| {
        let counter = crate::arch::user_counter()?;
        let page = Page {
            pages: ContiguousPages::new(1)?,
            writer: crate::sync::IrqSpinLock::new(()),
        };
        page.write(|data| {
            data.counter = counter.counter;
            data.multiplier = counter.multiplier;
            data.nanoseconds = counter.nanoseconds;
        });
        refresh_wall_clock(&page);
        Some(page)
    })
    .as_ref()
    .map(|page| page.pages.as_paddr())
}

/// The wall clock was set: update its offset on the page.
pub(super) fn wall_clock_changed() {
    if let Some(Some(page)) = PAGE.get() {
        refresh_wall_clock(page);
    }
}

fn refresh_wall_clock(page: &Page) {
    let anchor = super::wall_clock_anchor();
    page.write(|data| match anchor {
        Some((unix, monotonic)) => {
            data.wall_offset = unix as i64 - monotonic as i64;
            data.wall_valid = 1;
        }
        None => data.wall_valid = 0,
    });
}

impl Page {
    fn write(&self, change: impl FnOnce(&mut TimeData)) {
        let _writer = self.writer.lock();
        const _: () = assert!(core::mem::size_of::<TimeData>() <= PAGE_SIZE);
        // SAFETY: the page holds the data, only written under `writer`.
        let data = unsafe {
            &mut *(crate::vm::addr::phys_to_virt(self.pages.as_paddr()) as *mut TimeData)
        };
        let sequence = data.sequence.load(Ordering::Relaxed);
        data.sequence
            .store(sequence.wrapping_add(1), Ordering::Relaxed);
        core::sync::atomic::fence(Ordering::Release);
        change(data);
        data.sequence
            .store(sequence.wrapping_add(2), Ordering::Release);
    }
}
