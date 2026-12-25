//! I/O APICs, which turn the interrupt lines of a PC into messages to the
//! local APICs.
//!
//! A machine can have several, but the interrupt core knows one external
//! controller, so one object drives them all. Its interrupt numbers are ACPI's
//! global system interrupts.
//!
//! The local APIC accepts a message, not this controller, so the architecture's
//! interrupt handler finds the interrupt by its vector and signals its end.

use alloc::{boxed::Box, vec, vec::Vec};

use crate::arch::{acpi, cpu, interrupt::assign_vector, mmio};
use crate::device::manager::{DeviceManager, DriverPriority};
use crate::device::platform::{
    PlatformDeviceDriver, PlatformDeviceInfo, resource::PlatformDeviceResource,
};
use crate::early_initcall;
use crate::environment::{MAX_NUM_CPUS, PAGE_SIZE};
use crate::interrupt::controllers::{
    ExternalInterruptController, InterruptControllerInitMode, IrqFlow, IrqMapping, PendingIrq,
};
use crate::interrupt::{
    CpuId, InterruptError, InterruptId, InterruptManager, InterruptResult, Priority,
};
use crate::sync::IrqSpinLock;

const INDEX: usize = 0x00;
const DATA: usize = 0x10;

const REGISTER_VERSION: u32 = 0x01;
const REGISTER_REDIRECTION: u32 = 0x10;

const ENTRY_ACTIVE_LOW: u32 = 1 << 13;
const ENTRY_LEVEL: u32 = 1 << 15;
const ENTRY_MASKED: u32 = 1 << 16;
const ENTRY_DELIVERY_PENDING: u32 = 1 << 12;

/// One I/O APIC. Its lock covers the index and data register pair.
struct Unit {
    base: usize,
    gsi_base: u32,
    /// The low half of each redirection entry, as last written.
    entries: IrqSpinLock<Vec<u32>>,
}

impl Unit {
    fn new(base: usize, gsi_base: u32) -> Self {
        let unit = Self {
            base,
            gsi_base,
            entries: IrqSpinLock::new(Vec::new()),
        };
        let count = (unit.read(REGISTER_VERSION) >> 16 & 0xff) as usize + 1;
        *unit.entries.lock() = vec![ENTRY_MASKED; count];
        unit
    }

    fn read(&self, register: u32) -> u32 {
        // SAFETY: `base` is the mapped register page of this unit.
        unsafe {
            mmio::write32(self.base + INDEX, register);
            mmio::read32(self.base + DATA)
        }
    }

    fn write(&self, register: u32, value: u32) {
        // SAFETY: as in `read`.
        unsafe {
            mmio::write32(self.base + INDEX, register);
            mmio::write32(self.base + DATA, value);
        }
    }

    fn mask_all(&self) {
        let mut entries = self.entries.lock();
        for (pin, entry) in entries.iter_mut().enumerate() {
            *entry = ENTRY_MASKED;
            self.write(REGISTER_REDIRECTION + 2 * pin as u32, ENTRY_MASKED);
        }
    }

    /// Replace a redirection entry.
    fn route(&self, pin: usize, low: u32, apic_id: u8) {
        let mut entries = self.entries.lock();
        let register = REGISTER_REDIRECTION + 2 * pin as u32;
        // The halves are written one after the other: mask it in between.
        self.write(register, ENTRY_MASKED);
        self.write(register + 1, (apic_id as u32) << 24);
        self.write(register, low);
        entries[pin] = low;
    }

    fn set_masked(&self, pin: usize, masked: bool) {
        let mut entries = self.entries.lock();
        let entry = if masked {
            entries[pin] | ENTRY_MASKED
        } else {
            entries[pin] & !ENTRY_MASKED
        };
        // The interrupt core unmasks after every interrupt.
        if entry != entries[pin] {
            self.write(REGISTER_REDIRECTION + 2 * pin as u32, entry);
            entries[pin] = entry;
        }
    }
}

struct IoApics {
    units: Vec<Unit>,
}

impl IoApics {
    fn find(&self, gsi: InterruptId) -> InterruptResult<(&Unit, usize)> {
        self.units
            .iter()
            .find_map(|unit| {
                let pin = gsi.checked_sub(unit.gsi_base)? as usize;
                (pin < unit.entries.lock().len()).then_some((unit, pin))
            })
            .ok_or(InterruptError::InvalidInterruptId)
    }
}

/// How a line signals: as ACPI says for ISA interrupts, and otherwise as PCI
/// interrupts do.
fn trigger(gsi: InterruptId) -> acpi::Trigger {
    acpi::info()
        .and_then(|info| info.isa_routes.iter().find(|route| route.gsi == gsi))
        .map_or(acpi::Trigger::PCI, |route| route.trigger)
}

impl ExternalInterruptController for IoApics {
    fn init(&mut self, _mode: InterruptControllerInitMode) -> InterruptResult<()> {
        for unit in &self.units {
            unit.mask_all();
        }
        Ok(())
    }

    fn enable_interrupt(&self, interrupt_id: InterruptId, cpu_id: CpuId) -> InterruptResult<()> {
        let (unit, pin) = self.find(interrupt_id)?;
        let apic_id = cpu::apic_id(cpu_id as usize)
            .and_then(|id| u8::try_from(id).ok())
            .ok_or(InterruptError::InvalidCpuId)?;
        let vector = assign_vector(interrupt_id).ok_or(InterruptError::NotSupported)?;
        let trigger = trigger(interrupt_id);
        let mut entry = vector as u32;
        if trigger.level {
            entry |= ENTRY_LEVEL;
        }
        if trigger.active_low {
            entry |= ENTRY_ACTIVE_LOW;
        }
        unit.route(pin, entry, apic_id);
        Ok(())
    }

    fn map_irq_resource(&self, resource: &PlatformDeviceResource) -> InterruptResult<IrqMapping> {
        let gsi = self.translate_irq_resource(resource)?;
        let flow = if trigger(gsi).level {
            IrqFlow::Level
        } else {
            IrqFlow::Edge
        };
        Ok(IrqMapping::legacy(gsi, flow))
    }

    fn disable_interrupt(&self, interrupt_id: InterruptId, _cpu_id: CpuId) -> InterruptResult<()> {
        let (unit, pin) = self.find(interrupt_id)?;
        unit.set_masked(pin, true);
        Ok(())
    }

    fn mask_irq(&self, irq: &PendingIrq) -> InterruptResult<()> {
        self.disable_interrupt(irq.mapping.hwirq, irq.cpu_id)
    }

    fn unmask_irq(&self, irq: &PendingIrq) -> InterruptResult<()> {
        let (unit, pin) = self.find(irq.mapping.hwirq)?;
        unit.set_masked(pin, false);
        Ok(())
    }

    // The vector decides the priority, and all devices are equal.
    fn set_priority(
        &mut self,
        _interrupt_id: InterruptId,
        _priority: Priority,
    ) -> InterruptResult<()> {
        Err(InterruptError::NotSupported)
    }

    fn get_priority(&self, _interrupt_id: InterruptId) -> InterruptResult<Priority> {
        Err(InterruptError::NotSupported)
    }

    fn set_threshold(&mut self, _cpu_id: CpuId, _threshold: Priority) -> InterruptResult<()> {
        Err(InterruptError::NotSupported)
    }

    fn get_threshold(&self, _cpu_id: CpuId) -> InterruptResult<Priority> {
        Err(InterruptError::NotSupported)
    }

    // The CPU's vector has claimed the interrupt.
    fn claim_interrupt(&self, _cpu_id: CpuId) -> InterruptResult<Option<InterruptId>> {
        Ok(None)
    }

    fn complete_interrupt(
        &self,
        _cpu_id: CpuId,
        _interrupt_id: InterruptId,
    ) -> InterruptResult<()> {
        Ok(())
    }

    fn is_pending(&self, interrupt_id: InterruptId) -> bool {
        self.find(interrupt_id).is_ok_and(|(unit, pin)| {
            let _entries = unit.entries.lock();
            unit.read(REGISTER_REDIRECTION + 2 * pin as u32) & ENTRY_DELIVERY_PENDING != 0
        })
    }

    fn max_interrupts(&self) -> InterruptId {
        self.units
            .iter()
            .map(|unit| unit.gsi_base + unit.entries.lock().len() as u32 - 1)
            .max()
            .unwrap_or(0)
    }

    fn max_cpus(&self) -> CpuId {
        MAX_NUM_CPUS as CpuId
    }
}

fn probe(_device: &PlatformDeviceInfo) -> Result<(), &'static str> {
    let info = acpi::info().ok_or("no ACPI tables")?;
    let mut units = Vec::new();
    for ioapic in info.ioapics() {
        let base = crate::vm::ioremap(ioapic.address, PAGE_SIZE)?;
        let unit = Unit::new(base, ioapic.gsi_base);
        crate::println!(
            "[ioapic] {:#x}: interrupts {} to {}",
            ioapic.address,
            unit.gsi_base,
            unit.gsi_base as usize + unit.entries.lock().len() - 1
        );
        units.push(unit);
    }
    InterruptManager::global()
        .register_external_controller(Box::new(IoApics { units }))
        .map_err(|_| "failed to register the I/O APICs")
}

fn remove(_device: &PlatformDeviceInfo) -> Result<(), &'static str> {
    Ok(())
}

fn register_driver() {
    let driver = PlatformDeviceDriver::new("ioapic", probe, remove, vec!["intel,ioapic"]);
    DeviceManager::get_manager().register_driver(Box::new(driver), DriverPriority::Critical);
}

early_initcall!(register_driver);
