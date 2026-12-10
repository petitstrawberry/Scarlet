//! Null character device
//!
//! Behavior:
//! - Read: always returns EOF (0 bytes)
//! - Write: discards all data and reports success
//! - `can_read`/`can_write`: always true
//!
//! It is registered in the `DeviceManager` with the name `"null"`,
//! and is expected to appear as `/dev/null` via DevFS.
//!
//! The same module provides `"zero"` (reads return zero bytes, writes are
//! discarded) and `"full"` (reads return zero bytes, writes fail as if the
//! device had no space left).

extern crate alloc;

use alloc::{string::String, sync::Arc};
use core::any::Any;

use crate::{
    device::{self, Device, DeviceType, char::CharDevice, manager::DeviceManager},
    driver_initcall,
    object::capability::{ControlOps, MemoryMappingOps, selectable::Selectable},
};

pub struct NullDevice;

impl Selectable for NullDevice {
    fn wait_until_ready(
        &self,
        _interest: crate::object::capability::selectable::ReadyInterest,
        _trapframe: &mut crate::arch::Trapframe,
        _timeout_ticks: Option<u64>,
        _min_wait_ticks: u64,
    ) -> crate::object::capability::selectable::SelectWaitOutcome {
        crate::object::capability::selectable::SelectWaitOutcome::Ready
    }
}

impl Device for NullDevice {
    fn device_type(&self) -> DeviceType {
        DeviceType::Char
    }

    fn name(&self) -> &'static str {
        "null"
    }

    fn as_any(&self) -> &dyn Any {
        self
    }

    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }

    fn as_char_device(&self) -> Option<&dyn device::char::CharDevice> {
        Some(self)
    }
}

impl CharDevice for NullDevice {
    fn read_byte(&self) -> Option<u8> {
        // Always EOF
        None
    }

    fn write_byte(&self, _byte: u8) -> Result<(), &'static str> {
        // Discard the data
        Ok(())
    }

    fn write(&self, buffer: &[u8]) -> Result<usize, &'static str> {
        Ok(buffer.len())
    }

    fn can_read(&self) -> bool {
        // Always readable (immediate EOF)
        true
    }

    fn can_write(&self) -> bool {
        true
    }
}

impl ControlOps for NullDevice {
    fn control(&self, _command: u32, _arg: usize) -> Result<i32, &'static str> {
        Err("Control operations not supported")
    }
}

impl MemoryMappingOps for NullDevice {
    fn get_mapping_info(
        &self,
        _offset: usize,
        _length: usize,
    ) -> Result<crate::object::capability::MemoryMappingInfo, &'static str> {
        Err("Memory mapping not supported by null device")
    }

    fn supports_mmap(&self) -> bool {
        false
    }
}

fn register_null_device() {
    let dm = DeviceManager::get_manager();
    let dev: Arc<dyn Device> = Arc::new(NullDevice);
    // Register with explicit name: "null"
    let _id = dm.register_device_with_name(String::from("null"), dev);
    register_zero_devices(dm);
}

driver_initcall!(register_null_device);

/// `/dev/zero`, or `/dev/full` when `full` is set.
pub struct ZeroDevice {
    full: bool,
}

impl Selectable for ZeroDevice {
    fn wait_until_ready(
        &self,
        _interest: crate::object::capability::selectable::ReadyInterest,
        _trapframe: &mut crate::arch::Trapframe,
        _timeout_ticks: Option<u64>,
        _min_wait_ticks: u64,
    ) -> crate::object::capability::selectable::SelectWaitOutcome {
        crate::object::capability::selectable::SelectWaitOutcome::Ready
    }
}

impl Device for ZeroDevice {
    fn device_type(&self) -> DeviceType {
        DeviceType::Char
    }

    fn name(&self) -> &'static str {
        if self.full { "full" } else { "zero" }
    }

    fn as_any(&self) -> &dyn Any {
        self
    }

    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }

    fn as_char_device(&self) -> Option<&dyn device::char::CharDevice> {
        Some(self)
    }
}

impl CharDevice for ZeroDevice {
    fn read_byte(&self) -> Option<u8> {
        Some(0)
    }

    fn read(&self, buffer: &mut [u8]) -> usize {
        buffer.fill(0);
        buffer.len()
    }

    fn write_byte(&self, _byte: u8) -> Result<(), &'static str> {
        if self.full {
            return Err("No space left on device");
        }
        Ok(())
    }

    fn write(&self, buffer: &[u8]) -> Result<usize, &'static str> {
        if self.full {
            return Err("No space left on device");
        }
        Ok(buffer.len())
    }

    fn can_read(&self) -> bool {
        true
    }

    fn can_write(&self) -> bool {
        true
    }
}

impl ControlOps for ZeroDevice {
    fn control(&self, _command: u32, _arg: usize) -> Result<i32, &'static str> {
        Err("Control operations not supported")
    }
}

impl MemoryMappingOps for ZeroDevice {
    fn get_mapping_info(
        &self,
        _offset: usize,
        _length: usize,
    ) -> Result<crate::object::capability::MemoryMappingInfo, &'static str> {
        Err("Memory mapping not supported by zero device")
    }

    fn supports_mmap(&self) -> bool {
        false
    }
}

fn register_zero_devices(dm: &DeviceManager) {
    let _ = dm.register_device_with_name(
        String::from("zero"),
        Arc::new(ZeroDevice { full: false }) as Arc<dyn Device>,
    );
    let _ = dm.register_device_with_name(
        String::from("full"),
        Arc::new(ZeroDevice { full: true }) as Arc<dyn Device>,
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test_case]
    fn zero_reads_zeroes_and_full_refuses_writes() {
        let zero = ZeroDevice { full: false };
        let full = ZeroDevice { full: true };
        let mut buffer = [1u8; 16];
        assert_eq!(zero.read(&mut buffer), 16);
        assert_eq!(buffer, [0; 16]);
        buffer.fill(1);
        assert_eq!(full.read(&mut buffer), 16);
        assert_eq!(buffer, [0; 16]);
        assert_eq!(zero.write(b"data"), Ok(4));
        assert!(full.write(b"data").is_err());
        assert!(full.write_byte(0).is_err());
    }
}
