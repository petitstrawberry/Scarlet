use super::Mode;
use core::arch::asm;
use core::arch::naked_asm;
use core::panic;
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use instruction::sbi::sbi_system_reset;
use trap::kernel::_kernel_trap_entry;
use trap::kernel::arch_kernel_trap_handler;
use trap::user::_user_trap_entry;
use trap::user::arch_user_trap_handler;

use crate::arch::instruction::Instruction;
use crate::arch::vm::get_root_pagetable;
use crate::environment::MAX_NUM_CPUS;
use crate::environment::STACK_SIZE;
use crate::mem::KERNEL_STACK;
use crate::println;
use crate::sched::scheduler::get_task_by_id;
use crate::task::Task;

#[macro_use]
pub mod registers;
#[cfg(feature = "unikernel")]
pub(crate) mod app_thread;
pub mod boot;
pub mod context;
pub(crate) mod cpu;
pub mod earlycon;
pub mod fdt;
pub mod fpu;
#[cfg(feature = "hypervisor")]
pub mod hv;
pub mod instruction;
pub mod interrupt;
pub mod kernel;
pub mod lsm;
pub mod mmio;
pub mod switch;
pub mod timer;
pub mod trap;
pub mod vcpu;
pub mod vm;

pub use earlycon::*;
pub use registers::IntRegisters;

use crate::vm::vmem::MemoryArea;

pub type Arch = Riscv;

const USER_BACKTRACE_MAX_FRAMES: usize = 16;
const USER_BACKTRACE_MAX_FRAME_DISTANCE: usize = 8 * 1024 * 1024;

/// Log a RISC-V userspace frame-pointer chain from a saved trapframe.
///
/// This follows the standard frame record where the previous frame pointer is
/// stored two native words below `fp` and the return address one word below it.
///
/// # Arguments
///
/// * `task` - Task whose user address space contains the stack frames.
/// * `trapframe` - Saved userspace register state at the diagnostic point.
///
/// # Returns
///
/// This function returns after logging the valid prefix of the frame chain.
pub fn log_user_backtrace(task: &Task, trapframe: &Trapframe) {
    let mut frame_pointer = trapframe.regs.reg[8] as usize;
    crate::println!(
        "[user-bt] #0 pc={:#x} ra={:#x} fp={:#x}",
        trapframe.epc,
        trapframe.regs.reg[1],
        frame_pointer
    );

    const WORD_BYTES: usize = core::mem::size_of::<usize>();
    const FRAME_BYTES: usize = 2 * WORD_BYTES;
    for depth in 1..=USER_BACKTRACE_MAX_FRAMES {
        if frame_pointer == 0 || !frame_pointer.is_multiple_of(16) {
            break;
        }
        let Some(frame_address) = frame_pointer.checked_sub(FRAME_BYTES) else {
            break;
        };

        let mut frame = [0u8; FRAME_BYTES];
        if crate::library::std::usercopy::copy_from_user(task, frame_address, &mut frame).is_err() {
            crate::println!("[user-bt] stopped: unreadable fp={:#x}", frame_pointer);
            break;
        }

        let previous_frame_pointer = usize::from_ne_bytes(frame[..WORD_BYTES].try_into().unwrap());
        let saved_return_address = usize::from_ne_bytes(frame[WORD_BYTES..].try_into().unwrap());
        if saved_return_address == 0 {
            break;
        }

        crate::println!(
            "[user-bt] #{} pc={:#x} ra={:#x} fp={:#x}",
            depth,
            saved_return_address.saturating_sub(4),
            saved_return_address,
            frame_pointer
        );

        if previous_frame_pointer <= frame_pointer
            || previous_frame_pointer - frame_pointer > USER_BACKTRACE_MAX_FRAME_DISTANCE
        {
            break;
        }
        frame_pointer = previous_frame_pointer;
    }
}

/// Synchronize instruction fetch after writing executable memory.
///
/// # Arguments
///
/// * `start_vaddr` - Kernel virtual address used to write the executable bytes.
/// * `len` - Number of bytes written.
/// A counter user code can read, and how the kernel's monotonic clock
/// follows from it, if user code may read one.
pub fn user_counter() -> Option<crate::time::user_clock::UserCounter> {
    None
}

/// The cycle counter, for timing-jitter entropy
/// ([`crate::random::JitterEntropy`]). Supervisor mode must be allowed to
/// read it: the firmware sets that in mcounteren, a hypervisor in hcounteren.
pub fn jitter_counter() -> u64 {
    let value: usize;
    // SAFETY: Reads a counter CSR. Leaving out `nomem` keeps the compiler
    // from moving the read across the memory accesses being timed.
    unsafe { asm!("rdcycle {value}", value = out(reg) value, options(nostack)) };
    value as u64
}

pub fn sync_icache_for_execution(start_vaddr: usize, len: usize) {
    let _ = start_vaddr;
    if len == 0 {
        return;
    }

    unsafe {
        asm!("fence.i", options(nostack));
    }
}

/// Clean D-cache to Point of Coherency (PoC) for the given virtual address range.
///
/// RISC-V has no standard cache operation. On a board with a composable
/// cache controller, registered with [`register_ccache_flush`], the range is
/// flushed through it; without one this does nothing.
///
/// * `start_vaddr` - Kernel virtual address at the start of the range.
/// * `len` - Number of bytes to clean.
pub fn clean_dcache_to_poc_range(start_vaddr: usize, len: usize) {
    flush_range(start_vaddr, len);
}

/// Clean and invalidate D-cache to Point of Coherency (PoC) for the given virtual address range.
///
/// * `start_vaddr` - Kernel virtual address at the start of the range.
/// * `len` - Number of bytes to clean and invalidate.
pub fn clean_invalidate_dcache_to_poc_range(start_vaddr: usize, len: usize) {
    flush_range(start_vaddr, len);
}

/// Invalidate D-cache to Point of Coherency (PoC) for the given virtual address range.
///
/// * `start_vaddr` - Kernel virtual address at the start of the range.
/// * `len` - Number of bytes to invalidate.
pub fn invalidate_dcache_to_poc_range(start_vaddr: usize, len: usize) {
    flush_range(start_vaddr, len);
}

/// A composable cache controller found in the device tree, SiFive CCache
/// compatible. On a SoC whose DMA is not coherent it is the only way to make
/// memory and the caches agree, since the architecture offers no cache
/// operation. Its Flush64 register writes a line back and invalidates it:
/// more than a clean or an invalidate alone needs, and correct for both.
struct CCache {
    /// Virtual address of the Flush64 register, once registered.
    flush64: AtomicUsize,
    /// Cache line size in bytes.
    line_size: AtomicUsize,
}

static CCACHE: CCache = CCache {
    flush64: AtomicUsize::new(0),
    line_size: AtomicUsize::new(64),
};

/// Register the controller. `base` is its physical address, `register` the
/// offset of Flush64 within it, and `line_size` its cache line size.
pub fn register_ccache_flush(base: u64, register: usize, line_size: usize) {
    if !line_size.is_power_of_two() {
        return;
    }
    let Ok(mapping) = crate::vm::ioremap(base, register + 8) else {
        return;
    };
    CCACHE.line_size.store(line_size, Ordering::Release);
    CCACHE.flush64.store(mapping + register, Ordering::Release);
}

fn flush_range(start_vaddr: usize, len: usize) {
    if len == 0 {
        return;
    }
    let flush64 = CCACHE.flush64.load(Ordering::Acquire);
    if flush64 == 0 {
        return;
    }
    let line_size = CCACHE.line_size.load(Ordering::Acquire) as u64;
    let start = crate::vm::addr::virt_to_phys(start_vaddr) & !(line_size - 1);
    let end = start.saturating_add(len as u64 + line_size - 1);
    // Earlier accesses land before the flush, later ones after it.
    unsafe { asm!("fence rw, rw", options(nostack)) };
    let mut address = start;
    while address < end {
        // SAFETY: `register_ccache_flush` mapped the register and never
        // removes the mapping.
        unsafe { core::ptr::write_volatile(flush64 as *mut u64, address) };
        address += line_size;
    }
    unsafe { asm!("fence rw, rw", options(nostack)) };
}

/// Per-CPU initialization for secondary CPUs.
///
/// Configures trap vectors, FPU, and vector extension for the given hart.
pub fn init_ap_cpu(cpu_id: usize) {
    boot::init_cpu(cpu_id);
}

/// Per-hart ownership of the live Vector register file.
///
/// When a task that used the V extension is rescheduled on the same hart, we can
/// skip restoring vregs if it still owns the live state. This removes a very
/// expensive per-timeslice illegal-instruction trap for vector-heavy workloads.
const NO_VECTOR_OWNER: usize = usize::MAX;
static VECTOR_OWNER: [AtomicUsize; MAX_NUM_CPUS] =
    [const { AtomicUsize::new(NO_VECTOR_OWNER) }; MAX_NUM_CPUS];

/// Whether the live vector register file contains state that is newer than the
/// saved per-task context of `VECTOR_OWNER`.
///
/// This is needed because we sometimes keep vregs live across timeslices while
/// forcing sstatus.VS to Clean/Off to avoid mis-attributing Dirtiness to another
/// task.
static VECTOR_OWNER_DIRTY: [AtomicBool; MAX_NUM_CPUS] =
    [const { AtomicBool::new(false) }; MAX_NUM_CPUS];

#[inline]
pub(crate) fn get_vector_owner(cpu_id: usize) -> usize {
    VECTOR_OWNER[cpu_id].load(Ordering::Relaxed)
}

#[inline]
pub(crate) fn set_vector_owner(cpu_id: usize, owner: usize) {
    VECTOR_OWNER[cpu_id].store(owner, Ordering::Relaxed)
}

/// Clear ownership of a hart's live vector register file after its owner has
/// switched out. A later return must restore from the task-owned context.
#[inline]
pub(crate) fn clear_vector_owner(cpu_id: usize) {
    set_vector_owner_dirty(cpu_id, false);
    set_vector_owner(cpu_id, NO_VECTOR_OWNER);
}

#[inline]
pub(crate) fn get_vector_owner_dirty(cpu_id: usize) -> bool {
    VECTOR_OWNER_DIRTY[cpu_id].load(Ordering::Relaxed)
}

#[inline]
pub(crate) fn set_vector_owner_dirty(cpu_id: usize, dirty: bool) {
    VECTOR_OWNER_DIRTY[cpu_id].store(dirty, Ordering::Relaxed)
}

/// Decide whether switching out a task requires saving live vector registers.
///
/// A dirty vector file must belong to the outgoing task. Clean ownership still
/// needs invalidation so a later migration cannot reuse stale hart registers.
#[inline]
const fn vector_switch_out_owner_is_valid(owner: usize, task_id: usize, dirty: bool) -> bool {
    !dirty || owner == task_id
}

#[inline]
pub(crate) fn vector_switch_out_requires_save(owner: usize, task_id: usize, dirty: bool) -> bool {
    assert!(
        vector_switch_out_owner_is_valid(owner, task_id, dirty),
        "dirty vector state must belong to the outgoing task"
    );
    owner == task_id && dirty
}

#[cfg(test)]
mod vector_owner_tests {
    use super::*;

    #[test_case]
    fn test_vector_switch_out_owner_bookkeeping() {
        let cpu_id = 0;
        let previous_owner = get_vector_owner(cpu_id);
        let previous_dirty = get_vector_owner_dirty(cpu_id);

        // A clean owner has no live state to save, but must be invalidated so
        // a later return restores from the task's VCPU context.
        set_vector_owner(cpu_id, 42);
        set_vector_owner_dirty(cpu_id, false);
        assert!(!vector_switch_out_requires_save(42, 42, false));
        clear_vector_owner(cpu_id);
        assert_eq!(get_vector_owner(cpu_id), NO_VECTOR_OWNER);
        assert!(!get_vector_owner_dirty(cpu_id));

        // A dirty owner must save before the same invalidation.
        set_vector_owner(cpu_id, 42);
        set_vector_owner_dirty(cpu_id, true);
        assert!(vector_switch_out_requires_save(42, 42, true));
        clear_vector_owner(cpu_id);
        assert_eq!(get_vector_owner(cpu_id), NO_VECTOR_OWNER);
        assert!(!get_vector_owner_dirty(cpu_id));

        set_vector_owner(cpu_id, previous_owner);
        set_vector_owner_dirty(cpu_id, previous_dirty);
    }

    #[test_case]
    fn test_dirty_vector_switch_out_requires_current_owner() {
        assert!(!vector_switch_out_owner_is_valid(7, 42, true));
        assert!(vector_switch_out_owner_is_valid(42, 42, true));
        assert!(vector_switch_out_owner_is_valid(7, 42, false));
    }
}

/// Apply user-entry options for the upcoming `sret`.
///
/// This does not enable interrupts in the kernel immediately; it only controls the
/// sstatus.SPIE bit which is copied into SIE by the `sret` instruction.
pub fn configure_user_entry(_trapframe: &mut Trapframe, options: crate::arch::UserEntryOptions) {
    use crate::arch::UserReturnIrqPolicy;

    // Reflect into sstatus.SPIE for the next `sret`.
    const SPIE: usize = 1 << 5;
    match options.irq_policy {
        UserReturnIrqPolicy::Inherit => {}
        UserReturnIrqPolicy::Enable => unsafe {
            let mut sstatus: usize;
            asm!("csrr {0}, sstatus", out(reg) sstatus);
            sstatus |= SPIE;
            asm!("csrw sstatus, {0}", in(reg) sstatus);
        },
        UserReturnIrqPolicy::Disable => unsafe {
            let mut sstatus: usize;
            asm!("csrr {0}, sstatus", out(reg) sstatus);
            sstatus &= !SPIE;
            asm!("csrw sstatus, {0}", in(reg) sstatus);
        },
    }

    // Lazy FPU/Vector: trap on first use.
    // If the task has never used FPU/Vector, keep them disabled for user mode.
    // When an illegal-instruction trap is raised by a FP/Vector instruction,
    // the trap handler will mark the task as used and re-enable the extension.
    let cpu_id = crate::arch::get_cpu().get_cpuid();
    let Some(current_task_id) = crate::sched::scheduler::current_task_id(cpu_id) else {
        return;
    };
    let Some(task) = get_task_by_id(current_task_id) else {
        return;
    };

    let owner_id = get_vector_owner(cpu_id);
    let owner_dirty = get_vector_owner_dirty(cpu_id);
    let owner_task = if owner_dirty && owner_id != NO_VECTOR_OWNER && owner_id != current_task_id {
        get_task_by_id(owner_id)
    } else {
        None
    };

    if !crate::arch::user_fpu_enabled() || !task.vcpu.lock().fpu_used {
        crate::arch::riscv::fpu::disable_fpu();
    }

    if !crate::arch::user_vector_enabled() || !task.vcpu.lock().vector_used {
        crate::arch::riscv::fpu::disable_vector();
        return;
    }

    // The first-use trap allocates vector state before publishing `vector_used`.
    // A missing context here would otherwise lose live state during a migration.
    if task.vcpu.lock().vector.is_none() {
        panic!("vector task is marked used without a vector context");
    }

    // If another task currently owns the live vregs and its live state hasn't
    // been saved, save it now before we clobber vregs with our restore.
    if owner_dirty && owner_id != NO_VECTOR_OWNER && owner_id != current_task_id {
        let owner_task = owner_task.expect("dirty vector owner must remain registered");
        let mut owner_vcpu = owner_task.vcpu.lock();
        let vector = owner_vcpu
            .vector
            .as_mut()
            .expect("dirty vector owner must have a vector context");
        crate::arch::riscv::fpu::enable_vector();
        unsafe { vector.save() };
        crate::arch::riscv::fpu::mark_vector_clean();
        set_vector_owner_dirty(cpu_id, false);
    }

    // Vector hot-path:
    // - Restore only when ownership changed on this hart.
    // - Otherwise just re-enable access without a full restore.
    if owner_id != current_task_id {
        crate::arch::riscv::fpu::enable_vector();
        unsafe {
            task.vcpu
                .lock()
                .vector
                .as_ref()
                .expect("vector task is marked used without a vector context")
                .restore()
        };
        crate::arch::riscv::fpu::mark_vector_clean();
        set_vector_owner(cpu_id, current_task_id);
        set_vector_owner_dirty(cpu_id, false);
    } else if !crate::arch::riscv::fpu::is_vector_enabled() {
        crate::arch::riscv::fpu::enable_vector();
        crate::arch::riscv::fpu::mark_vector_clean();
        // Preserve owner-dirty: if we kept live unsaved state, it stays dirty.
    }
}

/// RISC-V: perform the very first transition into a runnable user task.
///
/// This avoids bootstrapping the first user entry via a timer IRQ.
/// The function prepares trampoline-visible per-CPU state and then
/// jumps to the trampoline exit path which performs `sret` into user mode.
pub fn first_switch_to_user(task: &Task) -> ! {
    // Prefer the high-VA kernel stack window if available.
    let kernel_sp = if let Some((_slot, base)) = task.get_kernel_stack_window_base() {
        (base + crate::environment::PAGE_SIZE + crate::environment::TASK_KERNEL_STACK_SIZE) as usize
    } else {
        panic!("Task has no kernel stack window");
    };

    crate::println!(
        "[riscv] CPU {}: First switch to user task PID {} with kernel SP {:#x}",
        crate::arch::get_cpu().get_cpuid(),
        task.get_id(),
        kernel_sp,
    );

    // Switch sscratch to the trampoline-visible per-CPU struct.
    let cpu_id = crate::arch::get_cpu().get_cpuid();
    set_arch(crate::vm::get_trampoline_arch(cpu_id));

    // Update trampoline-visible CPU struct.
    let cpu = crate::arch::get_cpu();
    cpu.set_kernel_stack(kernel_sp);
    cpu.set_trap_handler(get_user_trap_handler());
    cpu.set_next_address_space(task.vm_manager.get_asid());

    // Populate the trapframe from the task VCPU state.
    let trapframe = task.get_trapframe();
    task.vcpu.lock().switch(trapframe);

    // Ensure the next return is to the correct privilege mode.
    set_next_mode(task.vcpu.lock().get_mode());

    // Program trampoline trap vector right before the jump.
    set_trapvector(crate::vm::get_trampoline_trap_vector());

    // Final transition via trampoline exit path.
    crate::arch::riscv::trap::user::arch_switch_to_user(task.get_trapframe())
}

/// Returns the device memory areas for RISC-V QEMU virt platform.
/// These areas contain memory-mapped I/O devices and should be mapped
/// with device memory attributes (non-cacheable, no speculation).
pub fn get_device_memory_areas() -> alloc::vec::Vec<MemoryArea> {
    alloc::vec![
        // QEMU virt: MMIO devices are in the low 2GB
        MemoryArea {
            start: 0x0000_0000,
            end: 0x7fff_ffff,
        },
    ]
}

#[unsafe(link_section = ".trampoline.data")]
static mut CPUS: [Riscv; MAX_NUM_CPUS] = [const { Riscv::new(0) }; MAX_NUM_CPUS];

#[repr(C)]
#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct Riscv {
    scratch: usize,             // word: 0
    pub cpu_id: usize,          // word: 1
    satp: usize,                // word: 2
    kernel_stack: usize,        // word: 3
    kernel_trap: usize,         // word: 4
    guest_trapframe_ptr: usize, // word: 5
}

impl Riscv {
    pub const fn new(cpu_id: usize) -> Self {
        Riscv {
            scratch: 0,
            cpu_id,
            kernel_stack: 0,
            kernel_trap: 0,
            satp: 0,
            guest_trapframe_ptr: 0,
        }
    }

    pub fn get_cpuid(&self) -> usize {
        self.cpu_id as usize
    }

    pub fn get_trapframe_paddr(&self) -> usize {
        /* Get pointer of the trapframe, which is located at the top of the kernel stack */
        let addr = self.kernel_stack as usize - core::mem::size_of::<Trapframe>();
        addr
    }

    pub fn get_kernel_stack(&self) -> usize {
        self.kernel_stack
    }

    pub fn set_kernel_stack(&mut self, initial_top: usize) {
        self.kernel_stack = initial_top;
    }

    // pub fn get_satp(&self) -> usize {
    //     self.satp
    // }

    // pub fn set_satp(&mut self, val: usize) {
    //     self.satp = val;
    // }

    pub fn set_trap_handler(&mut self, addr: usize) {
        self.kernel_trap = addr;
    }

    pub fn set_next_address_space(&mut self, asid: u16) {
        let root_pagetable = get_root_pagetable(asid).expect("No root page table found for ASID");

        let satp = root_pagetable.get_val_for_satp();
        self.satp = satp;
    }

    pub fn as_paddr_cpu(&mut self) -> &mut Riscv {
        unsafe { &mut CPUS[self.cpu_id as usize] }
    }
}

pub struct ArchCpuState {
    kernel_stack: usize,
    trap_handler: usize,
    satp: usize,
    guest_trapframe_ptr: usize,
}

impl ArchCpuState {
    pub fn save(cpu: &Riscv) -> Self {
        ArchCpuState {
            kernel_stack: cpu.kernel_stack,
            trap_handler: cpu.kernel_trap,
            satp: cpu.satp,
            guest_trapframe_ptr: cpu.guest_trapframe_ptr,
        }
    }

    pub fn restore(&self, cpu: &mut Riscv) {
        cpu.kernel_stack = self.kernel_stack;
        cpu.kernel_trap = self.trap_handler;
        cpu.satp = self.satp;
        cpu.guest_trapframe_ptr = self.guest_trapframe_ptr;
    }
}

#[repr(C, align(16))]
#[derive(Debug, Clone)]
pub struct Trapframe {
    pub regs: IntRegisters,
    pub epc: usize,
    pub _padding: usize,
}

impl Trapframe {
    pub fn new() -> Self {
        Trapframe {
            regs: IntRegisters::new(),
            epc: 0,
            _padding: usize::MAX,
        }
    }

    pub fn get_syscall_number(&self) -> usize {
        self.regs.reg[17] // a7
    }

    pub fn set_syscall_number(&mut self, syscall_number: usize) {
        self.regs.reg[17] = syscall_number; // a7
    }

    pub fn get_return_value(&self) -> usize {
        self.regs.reg[10] // a0
    }

    pub fn set_return_value(&mut self, value: usize) {
        self.regs.reg[10] = value; // a0
    }

    pub fn set_tls_pointer(&mut self, ptr: usize) {
        self.regs.set_tp(ptr);
    }

    pub fn get_arg(&self, index: usize) -> usize {
        self.regs.reg[index + 10] // a0 - a7
    }

    pub fn set_arg(&mut self, index: usize, value: usize) {
        self.regs.reg[index + 10] = value; // a0 - a7
    }

    pub fn get_current_pc(&self) -> u64 {
        self.epc as u64
    }

    pub fn set_pc(&mut self, pc: u64) {
        self.epc = usize::try_from(pc).expect("PC exceeds XLEN");
    }

    /// Make the return to user mode repeat the system call. Returns what the
    /// handler must return for that: `epc` still points at ECALL, but the
    /// result will overwrite argument 0.
    pub fn restart_syscall(&mut self, argument0: usize) -> usize {
        argument0
    }

    /// Increment the program counter (epc) to the next instruction
    /// This is typically used after handling a trap or syscall to continue execution.
    ///
    pub fn increment_pc_next(&mut self, task: &Task) {
        #[cfg(feature = "unikernel")]
        if task.uses_direct_kernel_buffers() {
            // Direct-call unikernel syscalls do not execute a trapping
            // instruction and have no saved user PC to advance.
            return;
        }
        let instruction =
            Instruction::fetch(task.vm_manager.translate_to_kva(self.epc as usize).unwrap());
        let len = instruction.len();
        if len == 0 {
            debug_assert!(len > 0, "Invalid instruction length: {}", len);
            println!("Warning: Invalid instruction length encountered. Defaulting to 4 bytes.");
            self.epc += 4; // Default to 4 bytes for invalid instruction length
        } else {
            self.epc += len;
        }
    }
}

pub fn get_user_trapvector_paddr() -> usize {
    _user_trap_entry as usize
}

pub fn get_guest_trapvector_paddr() -> usize {
    trap::user::_guest_trap_entry as usize
}

pub fn get_kernel_trapvector_paddr() -> usize {
    _kernel_trap_entry as usize
}

pub fn get_kernel_trap_handler() -> usize {
    arch_kernel_trap_handler as usize
}

pub fn get_user_trap_handler() -> usize {
    arch_user_trap_handler as usize
}

#[unsafe(naked)]
pub unsafe extern "C" fn switch_stack_and_jump(
    _entry: usize,
    _arg0: usize,
    _stack_top: usize,
) -> ! {
    naked_asm!("mv t0, a0", "mv a0, a1", "mv sp, a2", "jr t0",);
}

pub fn set_trapvector(addr: usize) {
    unsafe {
        asm!("
        csrw stvec, {0}
        ",
        in(reg) addr,
        );
    }
}

pub fn get_trapvector() -> usize {
    let stvec: usize;
    unsafe {
        asm!("csrr {}, stvec", out(reg) stvec);
    }
    stvec
}

pub fn set_arch(addr: usize) {
    unsafe {
        asm!("
        csrw sscratch, {0}
        ",
        in(reg) addr,
        );
    }
}

pub fn enable_interrupt() {
    unsafe {
        asm!(
            "
        csrsi sstatus, 0x2
        "
        );
    }
}

pub fn disable_interrupt() {
    unsafe {
        asm!(
            "
        csrci sstatus, 0x2
        "
        );
    }
}

/// Send a hardware reschedule IPI to a scheduler CPU.
///
/// # Arguments
///
/// * `target_cpu` - Logical CPU that should receive the reschedule request.
///
/// # Returns
///
/// `true` when the interrupt controller accepted the IPI request.
pub fn send_reschedule_ipi(target_cpu: usize) -> bool {
    crate::interrupt::InterruptManager::global()
        .send_software_interrupt(target_cpu as u32)
        .is_ok()
}

/// Full memory barrier for normal memory (RAM).
///
/// This orders previous reads/writes before subsequent reads/writes.
/// For device/MMIO ordering, prefer [`io_mb`].
#[inline(always)]
pub fn mb() {
    unsafe {
        asm!("fence rw, rw", options(nostack));
    }
}

/// Read memory barrier for normal memory (RAM).
#[inline(always)]
pub fn rmb() {
    unsafe {
        asm!("fence r, r", options(nostack));
    }
}

/// Write memory barrier for normal memory (RAM).
#[inline(always)]
pub fn wmb() {
    unsafe {
        asm!("fence w, w", options(nostack));
    }
}

/// Full barrier for device/MMIO (I/O) operations.
///
/// RISC-V requires an explicit I/O fence to order device register accesses.
#[inline(always)]
pub fn io_mb() {
    unsafe {
        asm!("fence iorw, iorw", options(nostack));
    }
}

/// Read barrier for device/MMIO (I/O) operations.
#[inline(always)]
pub fn io_rmb() {
    unsafe {
        asm!("fence ir, ir", options(nostack));
    }
}

/// Write barrier for device/MMIO (I/O) operations.
#[inline(always)]
pub fn io_wmb() {
    unsafe {
        asm!("fence ow, ow", options(nostack));
    }
}

/// Backward-compatible alias for a full device/MMIO barrier.
#[inline(always)]
pub fn mmio_fence() {
    io_mb()
}

pub fn get_cpu() -> &'static mut Riscv {
    let scratch: usize;

    unsafe {
        asm!("
        csrr {0}, sscratch
        ",
        out(reg) scratch,
        );
    }

    unsafe { &mut *(scratch as *mut Riscv) }
}

/// Return the current CPU's ID if its per-CPU pointer is published.
///
/// Reads `sscratch` directly. Boot entry code explicitly clears `sscratch`
/// to zero, so a zero value deterministically means "before init_cpu".
/// `init_cpu` publishes the per-CPU pointer in `sscratch` last, after
/// `cpu_id` has been stored.
///
/// # Returns
///
/// `Some(cpu_id)` when `sscratch` is non-zero (initialized), otherwise
/// `None`.
#[inline]
pub fn try_get_cpuid() -> Option<usize> {
    let scratch: usize;
    unsafe {
        asm!(
            "csrr {0}, sscratch",
            out(reg) scratch,
            options(nostack, preserves_flags),
        );
    }
    if scratch == 0 {
        return None;
    }
    // SAFETY: Non-zero `sscratch` is published only by `init_cpu` after
    // `cpu_id` is set. Boot entry code zeroes `sscratch` first, so any
    // non-zero value here is the per-CPU pointer.
    let riscv = unsafe { &*(scratch as *const Riscv) };
    Some(riscv.cpu_id as usize)
}

pub fn set_next_mode(mode: Mode) {
    match mode {
        Mode::User => unsafe {
            let mut sstatus: usize;
            asm!(
                "csrr {sstatus}, sstatus",
                sstatus = out(reg) sstatus,
            );
            sstatus &= !(1 << 8);
            asm!(
                "csrw sstatus, {sstatus}",
                sstatus = in(reg) sstatus,
            );
            #[cfg(feature = "hypervisor")]
            hv::csr::set_guest_mode(false);
        },
        Mode::Kernel => unsafe {
            let mut sstatus: usize;
            asm!(
                "csrr {sstatus}, sstatus",
                sstatus = out(reg) sstatus,
            );
            sstatus |= 1 << 8;
            asm!(
                "csrw sstatus, {sstatus}",
                sstatus = in(reg) sstatus,
            );
            #[cfg(feature = "hypervisor")]
            hv::csr::set_guest_mode(false);
        },
        Mode::GuestUser => unsafe {
            if cfg!(feature = "hypervisor") {
                let mut sstatus: usize;
                asm!(
                    "csrr {sstatus}, sstatus",
                    sstatus = out(reg) sstatus,
                );
                sstatus &= !(1 << 8);
                asm!(
                    "csrw sstatus, {sstatus}",
                    sstatus = in(reg) sstatus,
                );
                #[cfg(feature = "hypervisor")]
                hv::csr::set_guest_mode(true);
            } else {
                panic!("Guest mode not supported without hypervisor feature");
            }
        },
        Mode::GuestKernel => unsafe {
            if cfg!(feature = "hypervisor") {
                let mut sstatus: usize;
                asm!(
                    "csrr {sstatus}, sstatus",
                    sstatus = out(reg) sstatus,
                );
                sstatus |= 1 << 8;
                asm!(
                    "csrw sstatus, {sstatus}",
                    sstatus = in(reg) sstatus,
                );
                #[cfg(feature = "hypervisor")]
                hv::csr::set_guest_mode(true);
            } else {
                panic!("Guest mode not supported without hypervisor feature");
            }
        },
    }
}

pub fn shutdown() -> ! {
    crate::system_power::transition(crate::system_power::Action::PowerOff)
}

pub fn shutdown_with_code(exit_code: u32) -> ! {
    // SBI defines only "no reason" (0) and "system failure" (1) here, and
    // firmware refuses other values and returns. Report just the failure.
    sbi_system_reset(0, u32::from(exit_code != 0));
}

pub fn reboot() -> ! {
    crate::system_power::transition(crate::system_power::Action::Restart)
}

/// Architecture default used only when no board controller is installed.
pub(crate) fn firmware_system_power(
    action: crate::system_power::Action,
) -> crate::system_power::PowerResult {
    use instruction::sbi::{Extension, sbi_call};
    let reset_type = match action {
        crate::system_power::Action::PowerOff => 0,
        crate::system_power::Action::Restart => 1,
    };
    let result = sbi_call(Extension::Srst, 0, reset_type, 0);
    crate::println!(
        "[riscv] SBI system power request unexpectedly returned: {:?}",
        result
    );
    Err("SBI system power request returned")
}

const _: () = {
    use core::mem::{offset_of, size_of};
    let word = size_of::<usize>();
    assert!(offset_of!(Riscv, scratch) == 0);
    assert!(offset_of!(Riscv, cpu_id) == word);
    assert!(offset_of!(Riscv, satp) == 2 * word);
    assert!(offset_of!(Riscv, kernel_stack) == 3 * word);
    assert!(offset_of!(Riscv, kernel_trap) == 4 * word);
    assert!(offset_of!(Riscv, guest_trapframe_ptr) == 5 * word);
    assert!(offset_of!(Trapframe, regs) == 0);
    assert!(offset_of!(Trapframe, epc) == 32 * word);
    assert!(size_of::<Trapframe>() % 16 == 0);
};
