//! Synchronization primitives module.
//!
//! All primitives are kernel-native. `SpinLock`/`IrqSpinLock` and
//! `RwSpinLock`/`IrqRwSpinLock` integrate with the per-CPU `preempt_count` so
//! that lock-held sections are non-preemptible. [`Mutex`] is the sleepable
//! task-context primitive and leaves preemption enabled while held. External
//! modules import these types from `crate::sync`; the `spin` crate is no
//! longer re-exported.

pub(crate) mod cache_padded;
pub(crate) mod counter;
pub mod cpu_local;
pub mod cpu_ref_cell;
pub(crate) mod diagnostic;
pub mod futex;
pub mod irq_guard;
pub mod lazy;
pub mod mutex;
pub mod once;
pub(crate) mod park;
pub mod preempt;
pub mod readiness;
pub mod rw_mutex;
pub mod rw_spinlock;
pub mod sequence;
pub(crate) mod snapshot;
pub mod spinlock;
pub mod waker;

pub use cpu_local::CpuLocal;
pub use cpu_ref_cell::{CpuBound, CpuRefCell, CpuRefMut};
pub use irq_guard::IrqGuard;
pub use lazy::Lazy;
pub use mutex::{Mutex, MutexGuard};
pub use once::Once;
pub use preempt::{
    PreemptGuard, dump_active_preempt_guards, preempt_count, preempt_disable, preempt_enable,
    preemptible,
};
pub use readiness::ReadinessRegistration;
pub use rw_mutex::{RwMutex, RwMutexReadGuard, RwMutexWriteGuard};
pub use rw_spinlock::{
    IrqRwSpinLock, IrqRwSpinLockReadGuard, IrqRwSpinLockWriteGuard, RwSpinLock,
    RwSpinLockReadGuard, RwSpinLockWriteGuard,
};
pub use scarlet_macros::CpuBound;
pub use spinlock::{IrqSpinLock, IrqSpinLockGuard, RawIrqSpinLock, SpinLock, SpinLockGuard};
pub use waker::{WaitResult, Waker};
