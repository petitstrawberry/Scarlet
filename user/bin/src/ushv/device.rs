//! What devices and the machine know of each other.

use alloc::sync::Arc;

/// A device with registers in guest physical memory. Any vCPU accesses them at
/// any time, but only within the range that the device was registered with.
pub trait MmioDevice: Send + Sync {
    fn read(&self, offset: u64, size: u8) -> u64;
    fn write(&self, offset: u64, size: u8, data: u64);
}

/// An input of the interrupt controller.
pub trait IrqSink: Send + Sync {
    fn set_level(&self, level: bool);
}

/// The interrupt of a device, whose level it sets as often as it likes.
#[derive(Clone)]
pub struct IrqLine(Arc<dyn IrqSink>);

impl IrqLine {
    pub fn new(sink: impl IrqSink + 'static) -> Self {
        Self(Arc::new(sink))
    }

    pub fn set(&self, level: bool) {
        self.0.set_level(level);
    }
}
