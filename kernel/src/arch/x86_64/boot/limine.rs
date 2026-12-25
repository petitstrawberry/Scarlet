//! Entry through the Limine boot protocol.
//!
//! Limine enters in 64-bit mode with its own page tables, which map the kernel
//! and, at the kernel's direct-map address, physical memory. They are gone once
//! `start_kernel` has switched to the kernel's, and with them every response:
//! everything needed later is copied here.

use core::arch::naked_asm;
use core::mem::{MaybeUninit, offset_of};

use limine::mp::MpInfo;
use limine::paging::PagingMode;
use limine::request::{PagingModeRequest, RsdpRequest, TscFrequencyRequest};

use crate::arch::x86_64::{acpi, cpu, descriptors, earlycon, interrupt, prepare_cpu, publish_cpu};
use crate::boot::limine::{
    EXECUTABLE_ADDRESS_REQUEST, HHDM_REQUEST, MEMMAP_REQUEST, MODULE_REQUEST, MP_REQUEST,
    boot_cmdline, bootloader_hhdm_physical_bound, capture_date_at_boot,
    ensure_base_revision_supported, module_area, response, runtime_direct_map_regions,
    select_usable_region, usable_memory_regions,
};
use crate::environment::STACK_SIZE;
use crate::mem::{KERNEL_STACK, init_bss};
use crate::vm::addr::{PhysAddr, VirtAddr, init_boot_addressing};
use crate::vm::direct_map::DirectMapWindow;
use crate::{
    BootInfo, DeviceSource, println, release_aps, start_ap, start_kernel, wait_for_ap_release,
};

static mut EARLY_BOOTINFO: MaybeUninit<BootInfo> = MaybeUninit::uninit();

#[unsafe(link_section = ".limine_requests")]
#[used]
static PAGING_MODE_REQUEST: PagingModeRequest = PagingModeRequest::new(
    PagingMode::X86_64_4LVL,
    PagingMode::X86_64_4LVL,
    PagingMode::X86_64_4LVL,
);

#[unsafe(link_section = ".limine_requests")]
#[used]
static RSDP_REQUEST: RsdpRequest = RsdpRequest::new();

#[unsafe(link_section = ".limine_requests")]
#[used]
static TSC_FREQUENCY_REQUEST: TscFrequencyRequest = TscFrequencyRequest::new();

/// The boot stack of a CPU, whose slot in [`KERNEL_STACK`] is its logical ID.
fn boot_stack_top(cpu_id: usize) -> usize {
    (&raw const KERNEL_STACK) as usize + STACK_SIZE * (cpu_id + 1)
}

/// Entry of the other CPUs, on Limine's stack. The kernel's page table does
/// not map that one, so continue on this CPU's boot stack.
#[unsafe(naked)]
unsafe extern "C" fn limine_ap_entry(_info: &MpInfo) -> ! {
    naked_asm!(
        "cli",
        "mov rdi, [rdi + {argument}]",
        "lea rax, [rdi + 1]",
        "imul rax, rax, {stack_size}",
        "lea rsp, [rip + {kernel_stack}]",
        "add rsp, rax",
        "xor ebp, ebp",
        "call {entry}",
        "ud2",
        // The field is private to the crate and the last of the structure.
        argument = const size_of::<MpInfo>() - size_of::<u64>(),
        stack_size = const STACK_SIZE,
        kernel_stack = sym KERNEL_STACK,
        entry = sym secondary_cpu_entry,
    );
}

const _: () = assert!(size_of::<MpInfo>() == 32 && offset_of!(MpInfo, lapic_id) == 4);

extern "C" fn secondary_cpu_entry(cpu_id: usize) -> ! {
    // Until this CPU loads the kernel's page table, it must not print: the
    // console may use mappings that Limine's page table does not have.
    // SAFETY: first call on this CPU, with its own ID and interrupts masked.
    unsafe { prepare_cpu(cpu_id) };
    wait_for_ap_release();
    start_ap(cpu_id)
}

fn start_secondary_cpus() {
    release_aps();
}

/// Record the CPUs, and move all but this one from Limine's code to the
/// kernel's, where they wait for [`release_aps`].
fn bootstrap_aps() {
    let mp = response(MP_REQUEST.response(), "mp");
    let boot_apic_id = mp.bsp_lapic_id;
    let left_out = cpu::init(boot_apic_id, mp.cpus().iter().map(|cpu| cpu.lapic_id))
        .unwrap_or_else(|error| panic!("invalid Limine CPU inventory: {}", error));
    println!("[x86_64] {} CPU(s)", cpu::count());
    if left_out != 0 {
        println!(
            "[x86_64] {} more CPU(s) stay parked: the kernel supports {}",
            left_out,
            cpu::count()
        );
    }
    for info in mp.cpus() {
        if info.lapic_id == boot_apic_id {
            continue;
        }
        if let Some(cpu_id) = cpu::logical_id(info.lapic_id) {
            info.bootstrap(limine_ap_entry, cpu_id as u64);
        }
    }
}

/// Memory below 1 MiB is full of firmware leftovers, and frame 0 would be a
/// null pointer to some users of physical addresses.
const LOWEST_USED_ADDRESS: u64 = 0x10_0000;

pub fn limine_entry() -> ! {
    init_bss();
    earlycon::init();
    crate::log::register_emergency_putc(earlycon::early_putc);
    descriptors::init_idt();
    // SAFETY: first call on the boot CPU, which has ID 0; Limine enters with
    // interrupts masked, and the table is filled.
    unsafe { prepare_cpu(0) };
    publish_cpu();
    interrupt::disable_legacy_pic();
    println!("[x86_64] entered from Limine");
    ensure_base_revision_supported();

    let hhdm = response(HHDM_REQUEST.response(), "hhdm");
    let executable = response(EXECUTABLE_ADDRESS_REQUEST.response(), "executable-address");
    let memmap = response(MEMMAP_REQUEST.response(), "memmap");

    unsafe extern "C" {
        static __KERNEL_SPACE_START: u8;
        static __KERNEL_SPACE_END: u8;
    }
    let kernel_start = (&raw const __KERNEL_SPACE_START) as usize;
    let kernel_end = (&raw const __KERNEL_SPACE_END) as usize;
    assert_eq!(
        executable.virtual_base as usize, kernel_start,
        "kernel loaded at another address than linked"
    );
    let bootloader_bound = bootloader_hhdm_physical_bound(memmap.entries());
    let boot_direct_map = DirectMapWindow::from_offset(hhdm.offset as usize, bootloader_bound)
        .expect("invalid Limine direct-map window");
    init_boot_addressing(
        boot_direct_map,
        PhysAddr::new(executable.physical_base),
        VirtAddr::new(kernel_start),
        kernel_end - kernel_start,
    );

    if let Some(rsdp) = RSDP_REQUEST.response() {
        let map = |address: u64, size: usize| {
            let last = address.checked_add(size as u64)?.checked_sub(1)?;
            (last <= bootloader_bound.end).then(|| (hhdm.offset + address) as *const u8)
        };
        // SAFETY: Limine maps the ACPI tables in its direct map, and gives the
        // root pointer as an address there.
        unsafe { acpi::capture(rsdp.address.cast(), map) };
    } else {
        println!("[x86_64] no ACPI tables");
    }
    crate::arch::x86_64::timer::init_clock(
        TSC_FREQUENCY_REQUEST
            .response()
            .map(|response| response.frequency),
    );
    crate::device::fdt::mark_fdt_absent();

    let usable_region = select_usable_region(memmap.entries());
    assert!(
        usable_region.start >= LOWEST_USED_ADDRESS,
        "no usable memory above 1 MiB"
    );
    let direct_map_regions = runtime_direct_map_regions(memmap.entries(), None)
        .unwrap_or_else(|error| panic!("failed to build runtime direct map: {}", error));
    let usable_memory = usable_memory_regions(
        memmap.entries(),
        usable_region,
        usable_region,
        Some(crate::vm::vmem::PhysicalMemoryArea::new(
            0,
            LOWEST_USED_ADDRESS - 1,
        )),
    )
    .unwrap_or_else(|error| panic!("failed to build PMM memory regions: {}", error));
    let initramfs = module_area(MODULE_REQUEST.response());
    let cmdline = boot_cmdline(None);
    capture_date_at_boot();
    bootstrap_aps();

    let bootinfo = BootInfo::new(
        0,
        cpu::count(),
        usable_region,
        direct_map_regions,
        initramfs,
        boot_direct_map,
        cmdline,
        DeviceSource::Acpi,
        None,
        Some(start_secondary_cpus),
    )
    .with_usable_memory_regions(usable_memory);
    crate::arch::init_user_context_from_fdt();

    // SAFETY: only this CPU writes the static, once. It then leaves Limine's
    // stack for its boot stack, which nothing has used yet.
    unsafe {
        (&raw mut EARLY_BOOTINFO).write(MaybeUninit::new(bootinfo));
        crate::arch::x86_64::switch_stack_and_jump(
            start_kernel as *const () as usize,
            (&raw const EARLY_BOOTINFO) as usize,
            boot_stack_top(0),
        )
    }
}
