//! The device tree that describes the machine to the guest.

use alloc::format;
use alloc::vec::Vec;
use vm_fdt::{Error, FdtWriter};

use crate::arch;
use crate::devices::uart;

/// The phandle of the interrupt controller for devices.
pub const INTERRUPT_CONTROLLER: u32 = 1;

pub struct Description<'a> {
    pub memory: (u64, u64),
    pub vcpus: u32,
    /// Only a RISC-V guest has to be told.
    #[cfg_attr(target_arch = "aarch64", expect(dead_code))]
    pub timer_frequency: u32,
    pub command_line: &'a str,
    /// The initial RAM file system, from start to end.
    pub initramfs: Option<(u64, u64)>,
    /// The addresses and interrupts of the VIRTIO devices.
    pub virtio: &'a [(u64, u32)],
}

pub fn generate(machine: &Description<'_>) -> Result<Vec<u8>, Error> {
    let mut fdt = FdtWriter::new()?;
    let root = fdt.begin_node("")?;
    fdt.property_string("compatible", "scarlet,ushv")?;
    fdt.property_string("model", "Scarlet U-SHV")?;
    fdt.property_u32("#address-cells", 2)?;
    fdt.property_u32("#size-cells", 2)?;

    let chosen = fdt.begin_node("chosen")?;
    fdt.property_string("bootargs", machine.command_line)?;
    fdt.property_string("stdout-path", &format!("/soc/serial@{:x}", arch::UART.0))?;
    if let Some((start, end)) = machine.initramfs {
        fdt.property_u64("linux,initrd-start", start)?;
        fdt.property_u64("linux,initrd-end", end)?;
    }
    fdt.end_node(chosen)?;

    let (base, size) = machine.memory;
    let memory = fdt.begin_node(&format!("memory@{:x}", base))?;
    fdt.property_string("device_type", "memory")?;
    fdt.property_array_u64("reg", &[base, size])?;
    fdt.end_node(memory)?;

    arch::describe_cpus(&mut fdt, machine)?;

    let soc = fdt.begin_node("soc")?;
    fdt.property_string("compatible", "simple-bus")?;
    fdt.property_u32("#address-cells", 2)?;
    fdt.property_u32("#size-cells", 2)?;
    fdt.property_null("ranges")?;
    // Not at the root: the interrupt controllers of the harts have no parent.
    fdt.property_u32("interrupt-parent", INTERRUPT_CONTROLLER)?;
    arch::describe_interrupt_controller(&mut fdt, machine)?;

    let (base, irq) = arch::UART;
    let serial = fdt.begin_node(&format!("serial@{:x}", base))?;
    fdt.property_string("compatible", "ns16550a")?;
    fdt.property_array_u64("reg", &[base, uart::SIZE])?;
    fdt.property_array_u32("interrupts", &arch::interrupt_cells(irq))?;
    fdt.property_u32("clock-frequency", uart::CLOCK)?;
    fdt.end_node(serial)?;

    // Linux registers the devices in this order, so the first disk is vda.
    for &(base, irq) in machine.virtio {
        let device = fdt.begin_node(&format!("virtio_mmio@{:x}", base))?;
        fdt.property_string("compatible", "virtio,mmio")?;
        fdt.property_array_u64("reg", &[base, arch::VIRTIO_STRIDE])?;
        fdt.property_array_u32("interrupts", &arch::interrupt_cells(irq))?;
        fdt.property_null("dma-coherent")?;
        fdt.end_node(device)?;
    }
    fdt.end_node(soc)?;
    fdt.end_node(root)?;
    fdt.finish()
}
