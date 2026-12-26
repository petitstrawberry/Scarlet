//! x86-64.

use core::arch::{asm, naked_asm};
use core::mem::offset_of;

use crate::environment::{MAX_NUM_CPUS, PAGE_SIZE, TASK_KERNEL_STACK_SIZE};
use crate::task::Task;

pub mod acpi;
pub mod apic;
pub mod boot;
pub mod context;
pub mod cpu;
pub mod descriptors;
pub mod earlycon;
pub mod fpu;
pub mod hv;
pub mod instruction;
pub mod interrupt;
pub mod lsm;
pub mod mmio;
pub mod port;
pub mod power;
pub mod registers;
pub mod switch;
pub mod timer;
pub mod trap;
pub mod vcpu;
pub mod vm;

pub use earlycon::*;
pub use registers::IntRegisters;

use registers::*;

use super::{Mode, UserEntryOptions, UserReturnIrqPolicy};

pub type Arch = X86_64;

const USER_BACKTRACE_MAX_FRAMES: usize = 16;
const USER_BACKTRACE_MAX_FRAME_DISTANCE: usize = 8 * 1024 * 1024;

const NOT_PUBLISHED: usize = usize::MAX;

/// State of one CPU, which its GS base points to in kernel mode.
#[repr(C, align(64))]
#[derive(Debug)]
pub struct X86_64 {
    self_pointer: usize,
    /// Kernel stack for a system call: the top of the running task's window.
    kernel_stack: usize,
    /// Holds the user stack pointer while a system call switches stacks.
    scratch: usize,
    /// FS base of the user code that runs, or last ran, on this CPU.
    user_fs_base: usize,
    /// `cpu_id`, once the rest of the kernel may use per-CPU state.
    published_cpu_id: usize,
    pub cpu_id: usize,
    /// Address space the next return to user mode loads.
    user_asid: u16,
    user_cr3: usize,
}

static mut CPUS: [X86_64; MAX_NUM_CPUS] = [const {
    X86_64 {
        self_pointer: 0,
        kernel_stack: 0,
        scratch: 0,
        user_fs_base: 0,
        published_cpu_id: NOT_PUBLISHED,
        cpu_id: 0,
        user_asid: 0,
        user_cr3: 0,
    }
}; MAX_NUM_CPUS];

impl X86_64 {
    pub fn get_cpuid(&self) -> usize {
        self.cpu_id
    }

    /// Set the stack for the next entry from user mode.
    pub fn set_kernel_stack(&mut self, initial_top: usize) {
        self.kernel_stack = initial_top;
        // SAFETY: only the executing CPU reaches its own state, and the
        // scheduler passes the stack of the task it is about to run.
        unsafe { descriptors::set_interrupt_stack(self.cpu_id, initial_top) };
    }

    /// Nothing to do: the entry code calls one fixed handler.
    pub fn set_trap_handler(&mut self, _addr: usize) {}

    /// Record the address space that the next return to user mode loads.
    pub fn set_next_address_space(&mut self, asid: u16) {
        let root = vm::get_root_pagetable(asid).expect("No root page table found for ASID");
        self.user_asid = asid;
        self.user_cr3 = root.cr3();
    }
}

/// The per-CPU state of the executing CPU.
#[inline]
pub fn get_cpu() -> &'static mut X86_64 {
    let pointer: usize;
    // SAFETY: the GS base points to this CPU's slot since `prepare_cpu`. The
    // read is not declared pure: a task may continue on another CPU after any
    // switch, so the compiler must not reuse an earlier value.
    unsafe {
        asm!("mov {}, gs:[{offset}]", out(reg) pointer,
            offset = const offset_of!(X86_64, self_pointer),
            options(nostack, preserves_flags));
        &mut *(pointer as *mut X86_64)
    }
}

/// This CPU's ID, or `None` until its per-CPU state is published.
#[inline]
pub fn try_get_cpuid() -> Option<usize> {
    let cpu_id: usize;
    // SAFETY: as in `get_cpu`. Boot code runs `prepare_cpu` before anything
    // that takes a lock or prints.
    unsafe {
        asm!("mov {}, gs:[{offset}]", out(reg) cpu_id,
            offset = const offset_of!(X86_64, published_cpu_id),
            options(nostack, preserves_flags));
    }
    (cpu_id != NOT_PUBLISHED).then_some(cpu_id)
}

/// Give the executing CPU the kernel's descriptor tables, control registers
/// and per-CPU pointer.
///
/// [`try_get_cpuid`] still returns `None` afterwards, until [`publish_cpu`].
///
/// # Safety
/// The first call per CPU, with interrupts masked and `cpu_id` its logical ID.
/// The boot CPU must have filled the interrupt descriptor table.
unsafe fn prepare_cpu(cpu_id: usize) {
    // SAFETY: the slot belongs to this CPU. The bits set below are part of
    // x86-64, except where CPUID is asked.
    unsafe {
        let cpu = &raw mut CPUS[cpu_id];
        (*cpu).self_pointer = cpu as usize;
        (*cpu).cpu_id = cpu_id;

        descriptors::load(cpu_id);
        wrmsr(IA32_KERNEL_GS_BASE, 0);
        wrmsr(IA32_FS_BASE, 0);
        wrmsr(IA32_GS_BASE, cpu as u64);

        write_cr0((read_cr0() | CR0_WP | CR0_NE | CR0_MP) & !(CR0_EM | CR0_TS));
        let features = cpuid(7, 0).ebx;
        let mut cr4 = read_cr4() | CR4_PGE | CR4_OSFXSR | CR4_OSXMMEXCPT;
        if features & 1 << 7 != 0 {
            cr4 |= CR4_SMEP;
        }
        if features & 1 << 20 != 0 {
            cr4 |= CR4_SMAP;
        }
        // Without FSGSBASE, user code changes neither base behind the frame's
        // back. Without OSXSAVE, CPUID hides AVX, whose state is not switched.
        cr4 &= !(CR4_FSGSBASE | CR4_OSXSAVE | CR4_PCIDE);
        write_cr4(cr4);

        wrmsr(IA32_PAT, vm::mmu::PAT);
        wrmsr(IA32_EFER, rdmsr(IA32_EFER) | EFER_SCE | EFER_NXE);
        wrmsr(IA32_STAR, descriptors::STAR);
        wrmsr(IA32_LSTAR, trap::entry::syscall_entry_address() as u64);
        wrmsr(
            IA32_FMASK,
            (RFLAGS_IF | RFLAGS_DF | RFLAGS_TF | RFLAGS_AC | RFLAGS_NT | RFLAGS_IOPL) as u64,
        );
    }
    fpu::FpuContext::new().restore();
}

/// Let the rest of the kernel use this CPU's per-CPU state.
fn publish_cpu() {
    let cpu = get_cpu();
    cpu.published_cpu_id = cpu.cpu_id;
}

/// Finish the setup of an application processor, on the kernel's page table.
pub fn init_ap_cpu(cpu_id: usize) {
    assert_eq!(get_cpu().cpu_id, cpu_id);
    publish_cpu();
    crate::println!("[x86_64] CPU {} initialized", cpu_id);
}

/// State of interrupted code, as the entry code and the CPU push it.
#[repr(C, align(16))]
#[derive(Debug, Clone)]
pub struct Trapframe {
    pub regs: IntRegisters,
    /// RAX at entry: the number of a system call, which its result replaces.
    pub orig_rax: usize,
    pub fs_base: usize,
    /// CR2 at entry, meaningful for a page fault only.
    pub fault_address: usize,
    _padding: usize,
    pub vector: usize,
    pub error_code: usize,
    pub rip: usize,
    pub cs: usize,
    pub rflags: usize,
    pub rsp: usize,
    pub ss: usize,
}

const _: () = assert!(size_of::<Trapframe>().is_multiple_of(16));

/// Length of the SYSCALL instruction.
const SYSCALL_LENGTH: usize = 2;

impl Trapframe {
    pub fn new() -> Self {
        Self {
            regs: IntRegisters::new(),
            orig_rax: 0,
            fs_base: 0,
            fault_address: 0,
            _padding: 0,
            vector: 0,
            error_code: 0,
            rip: 0,
            cs: descriptors::USER_CS as usize,
            rflags: RFLAGS_RESERVED | RFLAGS_IF,
            rsp: 0,
            ss: descriptors::USER_SS as usize,
        }
    }

    /// Whether the frame is of user mode.
    pub fn is_user(&self) -> bool {
        self.cs & 3 != 0
    }

    pub fn get_syscall_number(&self) -> usize {
        self.orig_rax
    }

    pub fn set_syscall_number(&mut self, syscall_number: usize) {
        self.orig_rax = syscall_number;
    }

    pub fn get_return_value(&self) -> usize {
        self.regs.get_return_value()
    }

    pub fn set_return_value(&mut self, value: usize) {
        self.regs.set_return_value(value);
    }

    pub fn set_tls_pointer(&mut self, ptr: usize) {
        self.fs_base = user_fs_base(ptr);
    }

    pub fn get_arg(&self, index: usize) -> usize {
        self.regs.get_arg(index)
    }

    pub fn set_arg(&mut self, index: usize, value: usize) {
        self.regs.set_arg(index, value);
    }

    /// Address of the interrupted instruction; for a system call, of SYSCALL.
    pub fn get_current_pc(&self) -> u64 {
        self.rip as u64
    }

    pub fn set_pc(&mut self, pc: u64) {
        self.rip = pc as usize;
    }

    /// Step over SYSCALL.
    pub fn increment_pc_next(&mut self, _task: &Task) {
        self.rip = self.rip.wrapping_add(SYSCALL_LENGTH);
    }

    /// Make the return to user mode repeat the system call. Returns what the
    /// handler must return for that: RAX holds the number again, and the
    /// argument registers are untouched.
    pub fn restart_syscall(&mut self, _argument0: usize) -> usize {
        self.orig_rax
    }
}

impl Default for Trapframe {
    fn default() -> Self {
        Self::new()
    }
}

/// An FS base user code may have. Loading a non-canonical one would fault in
/// the kernel, and one in the kernel's half is never useful.
fn user_fs_base(pointer: usize) -> usize {
    if vm::is_kernel_address(pointer) {
        0
    } else {
        pointer
    }
}

/// Force the parts of a user frame that user code must not choose.
///
/// Signal return, thread creation and exec take registers from user memory.
pub(crate) fn configure_user_entry(trapframe: &mut Trapframe, options: UserEntryOptions) {
    if !trapframe.is_user() {
        return;
    }
    trapframe.cs = descriptors::USER_CS as usize;
    trapframe.ss = descriptors::USER_SS as usize;
    let interrupts = match options.irq_policy {
        UserReturnIrqPolicy::Inherit => trapframe.rflags & RFLAGS_IF,
        UserReturnIrqPolicy::Enable => RFLAGS_IF,
        UserReturnIrqPolicy::Disable => 0,
    };
    trapframe.rflags = trapframe.rflags & RFLAGS_USER | RFLAGS_RESERVED | interrupts;
}

/// Enter the first user task of this CPU.
pub fn first_switch_to_user(task: &Task) -> ! {
    let (_slot, base) = task
        .get_kernel_stack_window_base()
        .expect("Task has no kernel stack window");
    let cpu = get_cpu();
    crate::println!(
        "[x86_64] CPU {}: First switch to user task PID {}",
        cpu.cpu_id,
        task.get_id()
    );
    cpu.set_kernel_stack(base + PAGE_SIZE + TASK_KERNEL_STACK_SIZE);
    cpu.set_next_address_space(task.vm_manager.get_asid());
    super::task_context::restore_user_fpu(task);
    let trapframe = task.get_trapframe();
    task.vcpu.lock().switch(trapframe);
    trap::user::arch_switch_to_user(trapframe)
}

/// Replace the boot stack and call `entry(arg0)`.
///
/// # Safety
/// `entry` must be an `extern "C"` function that takes one word and does not
/// return, and `stack_top` the 16-byte aligned top of an unused stack.
#[unsafe(naked)]
unsafe extern "C" fn switch_stack_and_jump(entry: usize, arg0: usize, stack_top: usize) -> ! {
    naked_asm!(
        "mov rax, rdi",
        "mov rdi, rsi",
        "mov rsp, rdx",
        "xor ebp, ebp",
        "call rax",
        "ud2",
    );
}

// One interrupt descriptor table serves kernel and user mode, and the GS base
// belongs to the CPU, so the hooks that other architectures use to change trap
// vectors and per-CPU pointers with the running task have nothing to do.

pub fn set_trapvector(_addr: usize) {}

pub fn set_arch(_addr: usize) {}

/// The mode of the next return is in its frame.
pub fn set_next_mode(_mode: Mode) {}

pub fn get_kernel_trapvector_paddr() -> usize {
    trap::entry::stub_address(0)
}

pub fn get_user_trapvector_paddr() -> usize {
    trap::entry::stub_address(0)
}

pub fn get_guest_trapvector_paddr() -> usize {
    0
}

pub fn get_user_trap_handler() -> usize {
    trap::entry::syscall_entry_address()
}

/// Interrupt `target_cpu` so that it reschedules.
pub fn send_reschedule_ipi(target_cpu: usize) -> bool {
    apic::send_ipi(target_cpu, interrupt::VECTOR_RESCHEDULE)
}

/// Full memory barrier.
#[inline(always)]
pub fn mb() {
    // SAFETY: a fence has no operands.
    unsafe { asm!("mfence", options(nostack, preserves_flags)) };
}

/// Read memory barrier.
#[inline(always)]
pub fn rmb() {
    // SAFETY: a fence has no operands.
    unsafe { asm!("lfence", options(nostack, preserves_flags)) };
}

/// Write memory barrier.
#[inline(always)]
pub fn wmb() {
    // SAFETY: a fence has no operands.
    unsafe { asm!("sfence", options(nostack, preserves_flags)) };
}

/// Full barrier between memory and device accesses.
#[inline(always)]
pub fn io_mb() {
    mb();
}

#[inline(always)]
pub fn io_rmb() {
    rmb();
}

#[inline(always)]
pub fn io_wmb() {
    wmb();
}

/// Nothing to do: device accesses snoop the caches.
pub fn clean_dcache_to_poc_range(_start_vaddr: usize, _len: usize) {}

/// Nothing to do: device accesses snoop the caches.
pub fn invalidate_dcache_to_poc_range(_start_vaddr: usize, _len: usize) {}

/// Write back and drop the cache lines of a range.
///
/// Devices do not need this, but a page whose mapping stops being cacheable does.
pub fn clean_invalidate_dcache_to_poc_range(start_vaddr: usize, len: usize) {
    // CPUID.1:EBX[15:8] is the line size in units of eight bytes.
    let line = (((cpuid(1, 0).ebx >> 8) & 0xff) as usize * 8).max(16);
    mb();
    let mut address = start_vaddr & !(line - 1);
    while address < start_vaddr + len {
        // SAFETY: CLFLUSH is part of SSE2 and does not change memory contents.
        unsafe { asm!("clflush [{}]", in(reg) address, options(nostack, preserves_flags)) };
        address += line;
    }
    mb();
}

/// Make written code visible to instruction fetch. The caches are coherent,
/// and each CPU loads the page table before it runs user code, which is a
/// serializing instruction.
pub fn sync_icache_for_execution(_start_vaddr: usize, _len: usize) {
    core::sync::atomic::compiler_fence(core::sync::atomic::Ordering::SeqCst);
}

/// A counter user code can read, and how the kernel's monotonic clock follows
/// from it, if user code may read one.
pub fn user_counter() -> Option<crate::time::user_clock::UserCounter> {
    None
}

/// The cycle counter, for timing-jitter entropy.
pub fn jitter_counter() -> u64 {
    rdtsc()
}

/// Log the chain of frame pointers of user code, as far as it is readable.
/// It is only complete for code built with frame pointers.
pub fn log_user_backtrace(task: &Task, trapframe: &Trapframe) {
    let mut frame_pointer = trapframe.regs.rbp;
    crate::println!(
        "[user-bt] #0 pc={:#x} sp={:#x} fp={:#x}",
        trapframe.rip,
        trapframe.rsp,
        frame_pointer
    );
    for depth in 1..=USER_BACKTRACE_MAX_FRAMES {
        if frame_pointer == 0 || !frame_pointer.is_multiple_of(16) {
            break;
        }
        let mut frame = [0u8; 16];
        if crate::library::std::usercopy::copy_from_user(task, frame_pointer, &mut frame).is_err() {
            crate::println!("[user-bt] stopped: unreadable fp={:#x}", frame_pointer);
            break;
        }
        let previous = usize::from_ne_bytes(frame[..8].try_into().unwrap());
        let return_address = usize::from_ne_bytes(frame[8..].try_into().unwrap());
        if return_address == 0 {
            break;
        }
        crate::println!(
            "[user-bt] #{} pc={:#x} fp={:#x}",
            depth,
            return_address - 1,
            frame_pointer
        );
        if previous <= frame_pointer || previous - frame_pointer > USER_BACKTRACE_MAX_FRAME_DISTANCE
        {
            break;
        }
        frame_pointer = previous;
    }
}

pub fn shutdown() -> ! {
    crate::system_power::transition(crate::system_power::Action::PowerOff)
}

pub fn reboot() -> ! {
    crate::system_power::transition(crate::system_power::Action::Restart)
}

/// Power off, reporting `exit_code` where the machine can carry it.
pub fn shutdown_with_code(exit_code: u32) -> ! {
    power::exit_emulator(exit_code);
    let _ = power::transition(crate::system_power::Action::PowerOff);
    loop {
        interrupt::disable_interrupts();
        // SAFETY: nothing is left to run on this CPU.
        unsafe { asm!("hlt", options(nomem, nostack)) };
    }
}

/// Architecture default used only when no board controller is installed.
pub(crate) fn firmware_system_power(
    action: crate::system_power::Action,
) -> crate::system_power::PowerResult {
    power::transition(action)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test_case]
    fn a_user_frame_cannot_gain_privilege() {
        let mut frame = Trapframe::new();
        frame.cs = 0x33;
        frame.ss = 0;
        frame.rflags = usize::MAX;
        configure_user_entry(
            &mut frame,
            UserEntryOptions {
                irq_policy: UserReturnIrqPolicy::Enable,
            },
        );
        assert_eq!(frame.cs, descriptors::USER_CS as usize);
        assert_eq!(frame.ss, descriptors::USER_SS as usize);
        assert_eq!(frame.rflags, RFLAGS_USER | RFLAGS_RESERVED | RFLAGS_IF);
    }

    #[test_case]
    fn a_result_does_not_hide_the_syscall_number() {
        let mut frame = Trapframe::new();
        frame.set_syscall_number(7);
        frame.set_arg(0, 11);
        frame.set_return_value(42);
        assert_eq!(frame.get_syscall_number(), 7);
        assert_eq!(frame.get_arg(0), 11);
        assert_eq!(frame.get_return_value(), 42);
        assert_eq!(frame.restart_syscall(11), 7);
    }

    #[test_case]
    fn the_fs_base_stays_in_the_user_half() {
        assert_eq!(user_fs_base(0x1234_5678), 0x1234_5678);
        assert_eq!(user_fs_base(0x8000_0000_0000), 0);
        assert_eq!(user_fs_base(usize::MAX), 0);
    }
}
