//! The machine on RISC-V: a PLIC here, and the consoles of SBI. The kernel
//! handles its other extensions.

use alloc::format;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use scarlet_std::hypervisor::{Vcpu, Vm, arch::reg};
use vm_fdt::{Error, FdtWriter};

use crate::console::Console;
use crate::device::{IrqLine, IrqSink};
use crate::devices::plic::{self, Plic};
use crate::dtb::{Description, INTERRUPT_CONTROLLER};
use crate::machine::{Bus, End};
use crate::memory::GuestMemory;

pub const RAM_BASE: u64 = 0x8000_0000;
/// Where a raw binary is loaded and entered.
pub const RAW_ADDRESS: u64 = 0x8400_0000;
/// In the header of a Linux `Image`.
pub const LINUX_MAGIC: [u8; 4] = *b"RSC\x05";
pub const ELF_MACHINE: u16 = 243;

/// The addresses of devices, and their interrupts at the PLIC.
pub const UART: (u64, u32) = (0x1000_0000, 10);
pub const VIRTIO: (u64, u32) = (0x1000_1000, 16);
pub const VIRTIO_STRIDE: u64 = 0x1000;
pub const VIRTIO_SLOTS: usize = 32;

const PLIC: u64 = 0x0c00_0000;

/// The interrupts of a hart, as in `scause`.
const MACHINE_EXTERNAL: u32 = 11;
const SUPERVISOR_EXTERNAL: u32 = 9;

pub struct Interrupts(Arc<Plic>);

/// The external interrupt of a vCPU.
struct External {
    vm: Arc<Vm>,
    vcpu: u32,
}

impl IrqSink for External {
    fn set_level(&self, level: bool) {
        // The vCPU exists, so this cannot fail.
        let _ = self.vm.set_irq_line(self.vcpu, SUPERVISOR_EXTERNAL, level);
    }
}

impl Interrupts {
    pub fn new(vm: &Arc<Vm>, vcpus: u32, bus: &mut Bus) -> Result<Self, String> {
        let plic = Arc::new(Plic::new((0..vcpus).map(|vcpu| {
            IrqLine::new(External {
                vm: Arc::clone(vm),
                vcpu,
            })
        })));
        bus.add(PLIC, plic::SIZE, Arc::clone(&plic) as _);
        Ok(Self(plic))
    }

    pub fn line(&self, irq: u32) -> IrqLine {
        self.0.input(irq)
    }
}

/// Enter the first vCPU as the Linux boot protocol says.
pub fn set_entry(vcpu: &Vcpu, entry: u64, dtb: u64) -> Result<(), ()> {
    vcpu.set_reg(reg::PC, entry)?;
    vcpu.set_reg(reg::A0, 0)?;
    vcpu.set_reg(reg::A1, dtb)
}

/// Complete a read into a general-purpose register.
pub fn set_loaded(vcpu: &Vcpu, register: u32, value: u64) -> Result<(), ()> {
    // x0 is always zero.
    if register == 0 {
        return Ok(());
    }
    vcpu.set_reg(register, value)
}

/// Handle a call that the kernel left to us: those for consoles, and the end.
pub fn handle_firmware_call(
    vcpu: &Vcpu,
    memory: &GuestMemory,
    console: &Console,
) -> Result<Option<End>, ()> {
    const CONSOLE_PUTCHAR: u64 = 0x01;
    const CONSOLE_GETCHAR: u64 = 0x02;
    const DEBUG_CONSOLE: u64 = 0x4442_434e;
    const SYSTEM_RESET: u64 = 0x5352_5354;
    const NOT_SUPPORTED: i64 = -2;
    let argument = vcpu.get_reg(reg::A0)?;
    match vcpu.get_reg(reg::A7)? {
        // These old calls return a single value.
        CONSOLE_PUTCHAR => {
            console.write(&[argument as u8]);
            vcpu.set_reg(reg::A0, 0)?;
        }
        CONSOLE_GETCHAR => {
            let mut byte = [0];
            let value = match console.read(&mut byte) {
                0 => -1i64 as u64,
                _ => byte[0].into(),
            };
            vcpu.set_reg(reg::A0, value)?;
        }
        SYSTEM_RESET if argument == 0 => return Ok(Some(End::Off)),
        SYSTEM_RESET => return Ok(Some(End::Reset)),
        extension => {
            let result = if extension == DEBUG_CONSOLE {
                let arguments = [argument, vcpu.get_reg(reg::A1)?, vcpu.get_reg(reg::A2)?];
                debug_console(vcpu.get_reg(reg::A6)?, arguments, memory, console)
            } else {
                Err(NOT_SUPPORTED)
            };
            let (error, value) = match result {
                Ok(value) => (0, value),
                Err(error) => (error, 0),
            };
            vcpu.set_reg(reg::A0, error as u64)?;
            vcpu.set_reg(reg::A1, value)?;
        }
    }
    Ok(None)
}

/// The debug console extension of SBI. Fails with an SBI error.
fn debug_console(
    function: u64,
    [argument, address, address_high]: [u64; 3],
    memory: &GuestMemory,
    console: &Console,
) -> Result<u64, i64> {
    const WRITE: u64 = 0;
    const READ: u64 = 1;
    const WRITE_BYTE: u64 = 2;
    const NOT_SUPPORTED: i64 = -2;
    const INVALID_PARAM: i64 = -3;
    /// The guest calls again for the rest.
    const MAX_LENGTH: u64 = 4096;
    if function == WRITE_BYTE {
        console.write(&[argument as u8]);
        return Ok(0);
    }
    if !matches!(function, WRITE | READ) {
        return Err(NOT_SUPPORTED);
    }
    if address_high != 0 {
        return Err(INVALID_PARAM);
    }
    let mut data = memory
        .read_vec(address, argument.min(MAX_LENGTH) as usize)
        .map_err(|_| INVALID_PARAM)?;
    if function == WRITE {
        console.write(&data);
        return Ok(data.len() as u64);
    }
    let count = console.read(&mut data);
    memory
        .write(address, &data[..count])
        .map_err(|_| INVALID_PARAM)?;
    Ok(count as u64)
}

pub fn interrupt_cells(irq: u32) -> Vec<u32> {
    alloc::vec![irq]
}

/// The phandle of a hart's own interrupt controller.
fn hart_interrupts(hart: u32) -> u32 {
    INTERRUPT_CONTROLLER + 1 + hart
}

pub fn describe_cpus(fdt: &mut FdtWriter, machine: &Description<'_>) -> Result<(), Error> {
    let cpus = fdt.begin_node("cpus")?;
    fdt.property_u32("#address-cells", 1)?;
    fdt.property_u32("#size-cells", 0)?;
    fdt.property_u32("timebase-frequency", machine.timer_frequency)?;
    for hart in 0..machine.vcpus {
        let cpu = fdt.begin_node(&format!("cpu@{:x}", hart))?;
        fdt.property_string("device_type", "cpu")?;
        fdt.property_string("compatible", "riscv")?;
        fdt.property_string("riscv,isa", "rv64imafdch_zicsr_zifencei")?;
        fdt.property_string("mmu-type", "riscv,sv39")?;
        fdt.property_u32("reg", hart)?;
        fdt.property_string("status", "okay")?;
        let controller = fdt.begin_node("interrupt-controller")?;
        fdt.property_string("compatible", "riscv,cpu-intc")?;
        fdt.property_null("interrupt-controller")?;
        fdt.property_u32("#interrupt-cells", 1)?;
        fdt.property_phandle(hart_interrupts(hart))?;
        fdt.end_node(controller)?;
        fdt.end_node(cpu)?;
    }
    fdt.end_node(cpus)
}

pub fn describe_interrupt_controller(
    fdt: &mut FdtWriter,
    machine: &Description<'_>,
) -> Result<(), Error> {
    let node = fdt.begin_node(&format!("interrupt-controller@{:x}", PLIC))?;
    fdt.property_string_list(
        "compatible",
        alloc::vec!["sifive,plic-1.0.0".into(), "riscv,plic0".into()],
    )?;
    fdt.property_null("interrupt-controller")?;
    fdt.property_u32("#interrupt-cells", 1)?;
    fdt.property_u32("#address-cells", 0)?;
    fdt.property_array_u64("reg", &[PLIC, plic::SIZE])?;
    fdt.property_u32("riscv,ndev", plic::SOURCES as u32 - 1)?;
    let contexts: Vec<u32> = (0..machine.vcpus)
        .map(hart_interrupts)
        .flat_map(|hart| [hart, MACHINE_EXTERNAL, hart, SUPERVISOR_EXTERNAL])
        .collect();
    fdt.property_array_u32("interrupts-extended", &contexts)?;
    fdt.property_phandle(INTERRUPT_CONTROLLER)?;
    fdt.end_node(node)
}
