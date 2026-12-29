//! Segment, task-state and interrupt descriptor tables.

use core::arch::asm;
use core::mem::{offset_of, size_of};

use crate::environment::MAX_NUM_CPUS;

pub const KERNEL_CS: u16 = 0x08;
pub const KERNEL_SS: u16 = 0x10;
// SYSRET takes SS and CS from one base, eight and sixteen bytes above it.
pub const USER_SS: u16 = 0x18 | 3;
pub const USER_CS: u16 = 0x20 | 3;
pub const TSS_SELECTOR: u16 = 0x28;

/// STAR: SYSCALL loads KERNEL_CS and the selector after it.
pub const STAR: u64 = (0x10 | 3) << 48 | (KERNEL_CS as u64) << 32;

/// Vectors that can arrive while the stack or the GS base is not the kernel's.
pub const VECTOR_NMI: usize = 2;
pub const VECTOR_DOUBLE_FAULT: usize = 8;
pub const VECTOR_MACHINE_CHECK: usize = 18;

const IST_COUNT: usize = 3;
const IST_STACK_SIZE: usize = 16 * 1024;

#[repr(C, align(16))]
struct IstStacks([[u8; IST_STACK_SIZE]; IST_COUNT]);

static mut IST_STACKS: [IstStacks; MAX_NUM_CPUS] =
    [const { IstStacks([[0; IST_STACK_SIZE]; IST_COUNT]) }; MAX_NUM_CPUS];

#[repr(C, packed(4))]
struct TaskStateSegment {
    _reserved0: u32,
    rsp: [u64; 3],
    _reserved1: u64,
    ist: [u64; 7],
    _reserved2: u64,
    _reserved3: u16,
    io_map_base: u16,
}

const _: () = assert!(size_of::<TaskStateSegment>() == 104);
const _: () = assert!(offset_of!(TaskStateSegment, ist) == 36);

#[repr(C, align(64))]
struct CpuTables {
    gdt: [u64; 7],
    tss: TaskStateSegment,
}

static mut CPU_TABLES: [CpuTables; MAX_NUM_CPUS] = [const {
    CpuTables {
        gdt: [
            0,
            0x00af_9b00_0000_ffff, // kernel code: 64-bit, DPL 0
            0x00cf_9300_0000_ffff, // kernel data
            0x00cf_f300_0000_ffff, // user data: DPL 3
            0x00af_fb00_0000_ffff, // user code: 64-bit, DPL 3
            0,
            0,
        ],
        tss: TaskStateSegment {
            _reserved0: 0,
            rsp: [0; 3],
            _reserved1: 0,
            ist: [0; 7],
            _reserved2: 0,
            _reserved3: 0,
            // Beyond the segment limit: user code gets no I/O port.
            io_map_base: size_of::<TaskStateSegment>() as u16,
        },
    }
}; MAX_NUM_CPUS];

#[repr(C)]
#[derive(Clone, Copy)]
struct Gate {
    offset_low: u16,
    selector: u16,
    ist: u8,
    attributes: u8,
    offset_middle: u16,
    offset_high: u32,
    _reserved: u32,
}

impl Gate {
    const MISSING: Self = Self {
        offset_low: 0,
        selector: 0,
        ist: 0,
        attributes: 0,
        offset_middle: 0,
        offset_high: 0,
        _reserved: 0,
    };

    /// An interrupt gate: the CPU clears IF on entry.
    fn new(handler: usize, ist: u8, dpl: u8) -> Self {
        Self {
            offset_low: handler as u16,
            selector: KERNEL_CS,
            ist,
            attributes: 0x8e | dpl << 5,
            offset_middle: (handler >> 16) as u16,
            offset_high: (handler >> 32) as u32,
            _reserved: 0,
        }
    }
}

#[repr(C, align(4096))]
struct InterruptDescriptorTable([Gate; 256]);

static mut IDT: InterruptDescriptorTable = InterruptDescriptorTable([Gate::MISSING; 256]);

#[repr(C, packed)]
struct TablePointer {
    limit: u16,
    base: u64,
}

/// Fill the interrupt descriptor table, which all CPUs share.
///
/// The boot CPU calls this once before [`load`], while it is alone.
pub fn init_idt() {
    for vector in 0..256 {
        let ist = match vector {
            VECTOR_NMI => 1,
            VECTOR_DOUBLE_FAULT => 2,
            VECTOR_MACHINE_CHECK => 3,
            _ => 0,
        };
        // INT3 is the one vector user code may raise with a software interrupt.
        let dpl = if vector == 3 { 3 } else { 0 };
        let gate = Gate::new(super::trap::entry::stub_address(vector), ist, dpl);
        // SAFETY: only the boot CPU runs, and no CPU has loaded the table yet.
        unsafe { (&raw mut IDT.0[vector]).write(gate) };
    }
}

/// Load this CPU's segment and task-state descriptors and the shared IDT.
///
/// This zeroes the GS base: the caller sets it afterwards.
///
/// # Safety
/// `cpu_id` must be the logical ID of the executing CPU, interrupts must be
/// masked, and this must be the first call for that ID.
pub unsafe fn load(cpu_id: usize) {
    // SAFETY: each CPU owns its slot; see the function contract.
    unsafe {
        let tables = &raw mut CPU_TABLES[cpu_id];
        let stacks = &raw mut IST_STACKS[cpu_id];
        for index in 0..IST_COUNT {
            let top = (&raw mut (*stacks).0[index]) as u64 + IST_STACK_SIZE as u64;
            (&raw mut (*tables).tss.ist[index]).write_unaligned(top);
        }

        let tss = (&raw const (*tables).tss) as u64;
        let limit = size_of::<TaskStateSegment>() as u64 - 1;
        // Present, 64-bit available TSS. The CPU marks it busy on LTR.
        (*tables).gdt[5] =
            limit | (tss & 0x00ff_ffff) << 16 | 0x89 << 40 | (tss >> 24 & 0xff) << 56;
        (*tables).gdt[6] = tss >> 32;

        let gdt = TablePointer {
            limit: size_of::<[u64; 7]>() as u16 - 1,
            base: (&raw const (*tables).gdt) as u64,
        };
        let idt = TablePointer {
            limit: size_of::<InterruptDescriptorTable>() as u16 - 1,
            base: (&raw const IDT) as u64,
        };
        asm!(
            "lgdt [{gdt}]",
            "push {cs}",
            "lea {scratch}, [rip + 2f]",
            "push {scratch}",
            "retfq",
            "2:",
            "mov ss, {ss:x}",
            "xor {scratch:e}, {scratch:e}",
            "mov ds, {scratch:x}",
            "mov es, {scratch:x}",
            "mov fs, {scratch:x}",
            "mov gs, {scratch:x}",
            "lldt {scratch:x}",
            "ltr {tss:x}",
            "lidt [{idt}]",
            gdt = in(reg) &gdt,
            idt = in(reg) &idt,
            cs = in(reg) KERNEL_CS as u64,
            ss = in(reg) KERNEL_SS as u64,
            tss = in(reg) TSS_SELECTOR as u64,
            scratch = out(reg) _,
        );
    }
}

/// Set the stack the CPU switches to when an interrupt arrives in user mode.
///
/// # Safety
/// `cpu_id` must be the executing CPU, and `top` a mapped, 16-byte aligned
/// kernel stack top that stays valid while user code runs on this CPU.
pub unsafe fn set_interrupt_stack(cpu_id: usize, top: usize) {
    // SAFETY: the slot belongs to the executing CPU.
    unsafe { (&raw mut CPU_TABLES[cpu_id].tss.rsp[0]).write_unaligned(top as u64) };
}

/// Returns the addresses of a CPU's GDT and TSS, and of the shared IDT.
pub fn table_addresses(cpu_id: usize) -> (u64, u64, u64) {
    // SAFETY: this only takes addresses and reads nothing.
    unsafe {
        let tables = &raw const CPU_TABLES[cpu_id];
        (
            (&raw const (*tables).gdt) as u64,
            (&raw const (*tables).tss) as u64,
            (&raw const IDT) as u64,
        )
    }
}