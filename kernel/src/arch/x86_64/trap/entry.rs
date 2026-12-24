//! Entry from and return to interrupted code.
//!
//! Every entry builds a [`Trapframe`]. From user mode it lies at the very top
//! of the task's kernel stack, where `Task::get_trapframe` expects it: the
//! stack for SYSCALL and TSS.RSP0 are both that top, and the frame ends with
//! what the CPU itself pushes.
//!
//! Interrupts are masked on every entry, and only the final IRETQ, idle and
//! kernel tasks unmask them.

use core::arch::global_asm;
use core::mem::offset_of;

use crate::arch::Trapframe;
use crate::arch::x86_64::{X86_64, descriptors, registers::IA32_GS_BASE};

/// Marks a frame built by SYSCALL; no exception or interrupt has this vector.
pub const VECTOR_SYSCALL: usize = 0x100;

const STUB_SIZE: usize = 16;

// Bytes of the frame between the general registers and the hardware frame:
// orig_rax, fs_base, fault_address, a pad word, vector and error code.
const SOFTWARE_WORDS: usize = 6 * 8;
const _: () =
    assert!(offset_of!(Trapframe, rip) == size_of::<super::super::IntRegisters>() + SOFTWARE_WORDS);
const _: () = assert!(offset_of!(Trapframe, ss) + 8 == size_of::<Trapframe>());

global_asm!(
    ".macro X86_PUSH_REGISTERS",
    "push rdi",
    "push rsi",
    "push rdx",
    "push rcx",
    "push rax",
    "push r8",
    "push r9",
    "push r10",
    "push r11",
    "push rbx",
    "push rbp",
    "push r12",
    "push r13",
    "push r14",
    "push r15",
    ".endm",
    ".macro X86_POP_REGISTERS",
    "pop r15",
    "pop r14",
    "pop r13",
    "pop r12",
    "pop rbp",
    "pop rbx",
    "pop r11",
    "pop r10",
    "pop r9",
    "pop r8",
    "pop rax",
    "pop rcx",
    "pop rdx",
    "pop rsi",
    "pop rdi",
    ".endm",
    //
    // One stub per vector, each STUB_SIZE bytes, pushing a zero where the CPU
    // pushes no error code.
    ".balign 16",
    ".global x86_trap_stubs",
    "x86_trap_stubs:",
    ".set vector, 0",
    ".rept 256",
    ".balign 16",
    ".if (vector == 8) || ((vector >= 10) && (vector <= 14)) || (vector == 17) || (vector == 21) || (vector == 29) || (vector == 30)",
    ".else",
    "push 0",
    ".endif",
    // PUSH imm32, which Intel syntax would take for a memory operand.
    ".byte 0x68",
    ".long vector",
    ".if (vector == {nmi}) || (vector == {double_fault}) || (vector == {machine_check})",
    "jmp x86_trap_ist",
    ".else",
    "jmp x86_trap",
    ".endif",
    ".set vector, vector + 1",
    ".endr",
    // The assembler rejects this if a stub is larger than its slot.
    ".org x86_trap_stubs + 256 * {stub_size}",
    //
    "x86_trap:",
    "test byte ptr [rsp + 24], 3", // the interrupted CS
    "jz 2f",
    "swapgs",
    "x86_trap_from_user:",
    "sub rsp, 32",
    "X86_PUSH_REGISTERS",
    "cld",
    "mov [rsp + {orig_rax}], rax",
    "mov rax, gs:[{user_fs_base}]",
    "mov [rsp + {fs_base}], rax",
    "mov rax, cr2",
    "mov [rsp + {fault_address}], rax",
    "xor ebp, ebp",
    "mov rdi, rsp",
    "call {user_trap}",
    "ud2",
    "2:",
    "sub rsp, 32",
    "X86_PUSH_REGISTERS",
    "cld",
    "mov [rsp + {orig_rax}], rax",
    "mov qword ptr [rsp + {fs_base}], 0",
    "mov rax, cr2",
    "mov [rsp + {fault_address}], rax",
    "mov rdi, rsp",
    "call {kernel_trap}",
    "X86_POP_REGISTERS",
    "add rsp, {software_words}",
    "iretq",
    //
    // These can interrupt an entry or a return between its SWAPGS and its
    // stack switch, so the interrupted CS does not tell whose GS base is
    // loaded: ask the CPU. User code cannot set a kernel address, as
    // CR4.FSGSBASE is clear.
    "x86_trap_ist:",
    "sub rsp, 32",
    "X86_PUSH_REGISTERS",
    "cld",
    "mov [rsp + {orig_rax}], rax",
    "mov rax, cr2",
    "mov [rsp + {fault_address}], rax",
    "xor ebx, ebx",
    "mov ecx, {gs_base_msr}",
    "rdmsr",
    "test edx, edx",
    "js 2f",
    "swapgs",
    "mov ebx, 1",
    "2:",
    "mov rdi, rsp",
    "call {ist_trap}",
    "test ebx, ebx",
    "jz 2f",
    "swapgs",
    "2:",
    "X86_POP_REGISTERS",
    "add rsp, {software_words}",
    "iretq",
    //
    // SYSCALL leaves RSP alone, saves RIP in RCX and RFLAGS in R11, and has
    // cleared the flags in IA32_FMASK, IF among them.
    ".balign 16",
    ".global x86_syscall_entry",
    "x86_syscall_entry:",
    "swapgs",
    "mov gs:[{scratch}], rsp",
    "mov rsp, gs:[{kernel_stack}]",
    "push {user_ss}",
    "push qword ptr gs:[{scratch}]",
    "push r11",
    "push {user_cs}",
    "push rcx",
    // The frame's RIP is the address of the SYSCALL instruction.
    "sub qword ptr [rsp], 2",
    "push 0",
    "push {syscall}",
    "jmp x86_trap_from_user",
    //
    ".balign 16",
    ".global x86_return_to",
    "x86_return_to:",
    "mov rsp, rdi",
    "X86_POP_REGISTERS",
    "add rsp, {software_words}",
    "test byte ptr [rsp + 8], 3", // the CS to return to
    "jz 2f",
    "swapgs",
    "2:",
    "iretq",
    nmi = const descriptors::VECTOR_NMI,
    double_fault = const descriptors::VECTOR_DOUBLE_FAULT,
    machine_check = const descriptors::VECTOR_MACHINE_CHECK,
    stub_size = const STUB_SIZE,
    orig_rax = const offset_of!(Trapframe, orig_rax),
    fs_base = const offset_of!(Trapframe, fs_base),
    fault_address = const offset_of!(Trapframe, fault_address),
    user_fs_base = const offset_of!(X86_64, user_fs_base),
    scratch = const offset_of!(X86_64, scratch),
    kernel_stack = const offset_of!(X86_64, kernel_stack),
    software_words = const SOFTWARE_WORDS,
    gs_base_msr = const IA32_GS_BASE,
    user_ss = const descriptors::USER_SS,
    user_cs = const descriptors::USER_CS,
    syscall = const VECTOR_SYSCALL,
    user_trap = sym super::user::user_trap,
    kernel_trap = sym super::kernel_trap,
    ist_trap = sym super::ist_trap,
);

unsafe extern "C" {
    static x86_trap_stubs: u8;
    fn x86_syscall_entry();
    fn x86_return_to(trapframe: *const Trapframe) -> !;
}

pub fn stub_address(vector: usize) -> usize {
    (&raw const x86_trap_stubs) as usize + vector * STUB_SIZE
}

pub fn syscall_entry_address() -> usize {
    x86_syscall_entry as *const () as usize
}

/// Continue the code `trapframe` describes, in the mode its CS names.
///
/// # Safety
/// Interrupts must be masked. For user mode, the selectors, flags and RIP must
/// be ones user code may have, the user address space must be loaded, and
/// nothing on the current stack may be needed again.
pub unsafe fn return_to(trapframe: *const Trapframe) -> ! {
    // SAFETY: the caller keeps the contract above.
    unsafe { x86_return_to(trapframe) }
}
