//! The machine on AArch64: a GICv3 in the kernel, and PSCI.

use alloc::format;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use scarlet_std::hypervisor::{Vcpu, Vm, VmInterruptController, arch::reg};
use vm_fdt::{Error, FdtWriter};

use crate::console::Console;
use crate::device::{IrqLine, IrqSink};
use crate::dtb::{Description, INTERRUPT_CONTROLLER};
use crate::machine::{Bus, End};
use crate::memory::GuestMemory;

pub const RAM_BASE: u64 = 0x4000_0000;
/// Where a raw binary is loaded and entered.
pub const RAW_ADDRESS: u64 = RAM_BASE;
/// In the header of a Linux `Image`.
pub const LINUX_MAGIC: [u8; 4] = *b"ARM\x64";
pub const ELF_MACHINE: u16 = 183;

/// The addresses of devices, and their shared peripheral interrupts.
pub const UART: (u64, u32) = (0x0900_0000, 1);
pub const VIRTIO: (u64, u32) = (0x0a00_0000, 16);
pub const VIRTIO_STRIDE: u64 = 0x200;
pub const VIRTIO_SLOTS: usize = 32;

const DISTRIBUTOR: (u64, u64) = (0x0800_0000, 0x1_0000);
const REDISTRIBUTORS: u64 = 0x080a_0000;
const REDISTRIBUTOR_SIZE: u64 = 0x2_0000;

/// The first interrupt ID of the shared peripheral interrupts.
const FIRST_SPI: u32 = 32;

pub struct Interrupts(Arc<Vm>);

struct Spi {
    vm: Arc<Vm>,
    id: u32,
}

impl IrqSink for Spi {
    fn set_level(&self, level: bool) {
        // It exists, so this cannot fail.
        let _ = self.vm.set_irq_line(0, self.id, level);
    }
}

impl Interrupts {
    pub fn new(vm: &Arc<Vm>, _vcpus: u32, _bus: &mut Bus) -> Result<Self, String> {
        vm.create_interrupt_controller(&VmInterruptController {
            distributor: DISTRIBUTOR.0,
            redistributors: REDISTRIBUTORS,
        })
        .map_err(|()| "cannot create the interrupt controller")?;
        Ok(Self(Arc::clone(vm)))
    }

    pub fn line(&self, irq: u32) -> IrqLine {
        IrqLine::new(Spi {
            vm: Arc::clone(&self.0),
            id: FIRST_SPI + irq,
        })
    }
}

/// Enter the first vCPU as the Linux boot protocol says.
pub fn set_entry(vcpu: &Vcpu, entry: u64, dtb: u64) -> Result<(), ()> {
    vcpu.set_reg(reg::PC, entry)?;
    vcpu.set_reg(reg::X0, dtb)
}

/// Complete a read into a general-purpose register.
pub fn set_loaded(vcpu: &Vcpu, register: u32, value: u64) -> Result<(), ()> {
    // Register 31 is the zero register here.
    if register >= 31 {
        return Ok(());
    }
    vcpu.set_reg(register, value)
}

/// Handle a call that the kernel left to us, which is only that for the end.
pub fn handle_firmware_call(
    vcpu: &Vcpu,
    _memory: &GuestMemory,
    _console: &Console,
) -> Result<Option<End>, ()> {
    const SYSTEM_OFF: u32 = 0x8400_0008;
    const SYSTEM_RESET: u32 = 0x8400_0009;
    const NOT_SUPPORTED: u64 = -1i64 as u64;
    match vcpu.get_reg(reg::X0)? as u32 {
        SYSTEM_OFF => Ok(Some(End::Off)),
        SYSTEM_RESET => Ok(Some(End::Reset)),
        _ => {
            vcpu.set_reg(reg::X0, NOT_SUPPORTED)?;
            Ok(None)
        }
    }
}

/// The affinity that the kernel gives to a vCPU.
fn affinity(id: u32) -> u32 {
    id & 0xf | (id >> 4 & 0xff) << 8
}

pub fn interrupt_cells(irq: u32) -> Vec<u32> {
    const SHARED: u32 = 0;
    const LEVEL_HIGH: u32 = 4;
    alloc::vec![SHARED, irq, LEVEL_HIGH]
}

pub fn describe_cpus(fdt: &mut FdtWriter, machine: &Description<'_>) -> Result<(), Error> {
    let cpus = fdt.begin_node("cpus")?;
    fdt.property_u32("#address-cells", 1)?;
    fdt.property_u32("#size-cells", 0)?;
    for id in 0..machine.vcpus {
        let cpu = fdt.begin_node(&format!("cpu@{:x}", affinity(id)))?;
        fdt.property_string("device_type", "cpu")?;
        fdt.property_string("compatible", "arm,armv8")?;
        fdt.property_string("enable-method", "psci")?;
        fdt.property_u32("reg", affinity(id))?;
        fdt.end_node(cpu)?;
    }
    fdt.end_node(cpus)?;

    let psci = fdt.begin_node("psci")?;
    fdt.property_string_list(
        "compatible",
        alloc::vec!["arm,psci-1.0".into(), "arm,psci-0.2".into()],
    )?;
    fdt.property_string("method", "hvc")?;
    fdt.end_node(psci)?;

    // The secure, physical, virtual and hypervisor timers.
    const PRIVATE: u32 = 1;
    const LEVEL_LOW: u32 = 8;
    let timer = fdt.begin_node("timer")?;
    fdt.property_string("compatible", "arm,armv8-timer")?;
    fdt.property_u32("interrupt-parent", INTERRUPT_CONTROLLER)?;
    fdt.property_array_u32(
        "interrupts",
        &[13, 14, 11, 10]
            .map(|ppi| [PRIVATE, ppi, LEVEL_LOW])
            .concat(),
    )?;
    fdt.property_null("always-on")?;
    fdt.end_node(timer)
}

pub fn describe_interrupt_controller(
    fdt: &mut FdtWriter,
    machine: &Description<'_>,
) -> Result<(), Error> {
    let gic = fdt.begin_node(&format!("interrupt-controller@{:x}", DISTRIBUTOR.0))?;
    fdt.property_string("compatible", "arm,gic-v3")?;
    fdt.property_null("interrupt-controller")?;
    fdt.property_u32("#interrupt-cells", 3)?;
    fdt.property_array_u64(
        "reg",
        &[
            DISTRIBUTOR.0,
            DISTRIBUTOR.1,
            REDISTRIBUTORS,
            REDISTRIBUTOR_SIZE * u64::from(machine.vcpus),
        ],
    )?;
    fdt.property_phandle(INTERRUPT_CONTROLLER)?;
    fdt.end_node(gic)
}
