//! RISC-V Linux signal frames and rt_sigreturn.
//!
//! Byte offsets follow the Linux riscv64 UAPI (`rt_sigframe`, `ucontext`,
//! `sigcontext` and its extension records). The return stub lives in an RX
//! mapping, never on the stack.

use crate::abi::linux::generic::{
    LinuxAbi,
    signal::{LinuxSignal, SignalAction, SignalInfo},
};
use crate::abi::linux::riscv64::LinuxRiscv64Abi;
use crate::arch::{
    Trapframe, get_cpu,
    riscv::fpu::{self, FpuContext, MAX_VLENB, VectorContext},
};
use crate::library::std::usercopy::{copy_from_user, copy_to_user};
use crate::task::{Task, mytask};
use alloc::{boxed::Box, vec};

const UCONTEXT: usize = 128;
const STACK: usize = UCONTEXT + 16;
const MASK: usize = UCONTEXT + 40;
const MCONTEXT: usize = UCONTEXT + 176;
/// `user_regs_struct`: pc, then x1 to x31.
const REGS: usize = MCONTEXT;
/// `__riscv_fp_state`, whose D state is f0 to f31 and fcsr.
const FP: usize = MCONTEXT + 256;
const FCSR: usize = FP + 256;
/// The word that must be zero ahead of the extension records.
const RESERVED: usize = FP + 516;
/// The first extension record: a magic, a size, and the state.
const EXTENSIONS: usize = FP + 520;
const RECORD_HEADER: usize = 8;
const VECTOR_MAGIC: u32 = 0x5346_5457;
/// `__riscv_v_ext_state`: vstart, vl, vtype, vcsr, vlenb, and a pointer to the
/// registers, which follow it.
const VECTOR_STATE: usize = 48;
const FRAME_SIZE: usize = EXTENSIONS + RECORD_HEADER;
const MAX_FRAME_SIZE: usize = FRAME_SIZE + RECORD_HEADER + VECTOR_STATE + 32 * MAX_VLENB;

const SA_ONSTACK: u64 = 0x0800_0000;
const SA_NODEFER: u64 = 0x4000_0000;
const SA_RESETHAND: u64 = 0x8000_0000;
const UNMASKABLE: u64 = (1 << (9 - 1)) | (1 << (19 - 1));

fn put64(bytes: &mut [u8], offset: usize, value: u64) {
    bytes[offset..offset + 8].copy_from_slice(&value.to_ne_bytes());
}
fn get64(bytes: &[u8], offset: usize) -> u64 {
    u64::from_ne_bytes(bytes[offset..offset + 8].try_into().unwrap())
}
fn put32(bytes: &mut [u8], offset: usize, value: u32) {
    bytes[offset..offset + 4].copy_from_slice(&value.to_ne_bytes());
}
fn get32(bytes: &[u8], offset: usize) -> u32 {
    u32::from_ne_bytes(bytes[offset..offset + 4].try_into().unwrap())
}

/// The size of a vector record for registers of `vlenb` bytes.
const fn vector_record_size(vlenb: usize) -> usize {
    RECORD_HEADER + VECTOR_STATE + 32 * vlenb
}

/// Write the interrupted registers. The frame at user address `base` has room
/// for the vector record when `vector` is given.
fn encode_context(
    frame: &mut [u8],
    base: usize,
    regs: &Trapframe,
    fp: &FpuContext,
    vector: Option<&VectorContext>,
    mask: u64,
) {
    put64(frame, MASK, mask);
    put64(frame, REGS, regs.get_current_pc());
    for index in 1..32 {
        put64(frame, REGS + index * 8, regs.regs.reg[index] as u64);
    }
    for index in 0..32 {
        put64(frame, FP + index * 8, fp.f[index]);
    }
    put32(frame, FCSR, fp.fcsr);
    let Some(vector) = vector else {
        return; // A zeroed header ends the records.
    };
    let state = EXTENSIONS + RECORD_HEADER;
    let data = state + VECTOR_STATE;
    put32(frame, EXTENSIONS, VECTOR_MAGIC);
    put32(
        frame,
        EXTENSIONS + 4,
        vector_record_size(vector.vlenb) as u32,
    );
    for (index, value) in [
        vector.vstart,
        vector.vl,
        vector.vtype,
        vector.vcsr,
        vector.vlenb,
        base + data,
    ]
    .into_iter()
    .enumerate()
    {
        put64(frame, state + index * 8, value as u64);
    }
    // VectorContext::save packs the registers with the hart's own stride.
    for (word, value) in vector
        .v
        .as_flattened()
        .iter()
        .take(32 * vector.vlenb / 8)
        .enumerate()
    {
        put64(frame, data + word * 8, *value);
    }
}

/// Read back what [`encode_context`] wrote, or what the handler made of it.
/// Nothing changes in `regs` unless the whole frame is valid.
fn decode_context(
    frame: &[u8],
    vlenb: usize,
    regs: &mut Trapframe,
) -> Result<(FpuContext, Option<Box<VectorContext>>), &'static str> {
    let pc = get64(frame, REGS);
    if pc & 1 != 0 {
        return Err("invalid signal return context");
    }
    if get32(frame, RESERVED) != 0 {
        return Err("invalid signal extension context");
    }
    let vector = match (get32(frame, EXTENSIONS), get32(frame, EXTENSIONS + 4)) {
        (0, 0) => None,
        (VECTOR_MAGIC, size) if vlenb != 0 && size as usize == vector_record_size(vlenb) => {
            let end = EXTENSIONS + size as usize;
            if get64(frame, end) != 0 {
                return Err("unknown signal extension record");
            }
            let state = EXTENSIONS + RECORD_HEADER;
            let field = |index: usize| get64(frame, state + index * 8) as usize;
            let mut vector = Box::new(VectorContext::new());
            vector.vstart = field(0);
            vector.vl = field(1);
            vector.vtype = field(2);
            vector.vcsr = field(3);
            vector.vxrm = (vector.vcsr >> 1) & 0x3;
            vector.vxsat = vector.vcsr & 0x1;
            vector.vlenb = vlenb;
            for (word, value) in vector
                .v
                .as_flattened_mut()
                .iter_mut()
                .take(32 * vlenb / 8)
                .enumerate()
            {
                *value = get64(frame, state + VECTOR_STATE + word * 8);
            }
            Some(vector)
        }
        _ => return Err("invalid signal extension record"),
    };
    let mut fp = FpuContext::new();
    for index in 0..32 {
        fp.f[index] = get64(frame, FP + index * 8);
    }
    fp.fcsr = get32(frame, FCSR) & 0xff;
    regs.set_pc(pc);
    for index in 1..32 {
        regs.regs.reg[index] = get64(frame, REGS + index * 8) as usize;
    }
    Ok((fp, vector))
}

/// The current task's FP and, if it uses them, vector registers.
fn save_live_state(task: &Task) -> (FpuContext, Option<Box<VectorContext>>) {
    let mut vcpu = task.vcpu.lock();
    if vcpu.fpu_used
        && crate::arch::user_fpu_enabled()
        && fpu::is_fpu_enabled()
        && fpu::is_fpu_dirty()
    {
        // SAFETY: the FPU is on and holds the current task's registers.
        unsafe { vcpu.fpu.save() };
        fpu::mark_fpu_clean();
    }
    if !vcpu.vector_used || !crate::arch::user_vector_enabled() {
        return (vcpu.fpu.clone(), None);
    }
    let cpu = get_cpu().get_cpuid();
    if crate::arch::riscv::get_vector_owner(cpu) == task.get_id() {
        fpu::enable_vector();
        if let Some(vector) = vcpu.vector.as_mut() {
            // SAFETY: the vector unit is on and holds the owner's registers.
            unsafe { vector.save() };
        }
        fpu::mark_vector_clean();
        crate::arch::riscv::set_vector_owner_dirty(cpu, false);
    }
    // A context that was never saved holds no layout to describe.
    let vector = vcpu.vector.clone().filter(|vector| vector.vlenb != 0);
    (vcpu.fpu.clone(), vector)
}

/// Make `fp` and `vector` the current task's registers.
fn restore_live_state(task: &Task, fp: FpuContext, vector: Option<Box<VectorContext>>) {
    let mut vcpu = task.vcpu.lock();
    vcpu.fpu = fp;
    if crate::arch::user_fpu_enabled() {
        vcpu.fpu_used = true;
        fpu::enable_fpu();
        // SAFETY: the FPU is on, and the current task owns it.
        unsafe { vcpu.fpu.restore() };
        fpu::mark_fpu_clean();
    }
    let Some(vector) = vector else {
        return;
    };
    let cpu = get_cpu().get_cpuid();
    fpu::enable_vector();
    // SAFETY: the vector unit is on. The state left in it is the current
    // task's, or that of a task which saved it when it was switched out.
    unsafe { vector.restore() };
    fpu::mark_vector_clean();
    vcpu.vector = Some(vector);
    vcpu.vector_used = true;
    crate::arch::riscv::set_vector_owner(cpu, task.get_id());
    crate::arch::riscv::set_vector_owner_dirty(cpu, false);
}

fn return_stub(abi: &LinuxAbi, task: &Task) -> Result<usize, &'static str> {
    let mut cached = abi.signal_restorer.lock();
    if let Some(address) = *cached {
        return Ok(address);
    }
    // li a7, 139; ecall (rt_sigreturn).
    let address = task
        .vm_manager
        .map_user_instructions(&[0x08b0_0893, 0x0000_0073])?;
    *cached = Some(address);
    Ok(address)
}

/// Have the task run `handler` for `signal` when it returns to user mode, and
/// resume where it was once the handler returns.
pub(crate) fn setup_signal_handler_with_info(
    abi: &LinuxAbi,
    task: &Task,
    trapframe: &mut Trapframe,
    handler: usize,
    signal: LinuxSignal,
    info: SignalInfo,
) -> Result<(), &'static str> {
    let (action, active_mask, old_mask) = {
        let state = abi.signal_state.lock();
        let active = state.blocked.raw();
        (
            state.get_sigaction(signal),
            active,
            state.suspend_restore_mask.unwrap_or(active),
        )
    };
    let (fp, vector) = save_live_state(task);
    let size = FRAME_SIZE
        + vector
            .as_ref()
            .map_or(0, |vector| vector_record_size(vector.vlenb));

    let sp = trapframe.regs.reg[2];
    let stack = &abi.thread_state;
    let on_altstack = stack.sigaltstack_size != 0
        && sp.wrapping_sub(stack.sigaltstack_sp) < stack.sigaltstack_size;
    let switch = action.flags & SA_ONSTACK != 0 && stack.sigaltstack_size != 0 && !on_altstack;
    let stack_top = if switch {
        stack
            .sigaltstack_sp
            .checked_add(stack.sigaltstack_size)
            .ok_or("signal stack overflow")?
    } else {
        sp
    };
    let base = stack_top
        .checked_sub(size)
        .ok_or("signal stack underflow")?
        & !15;
    if (on_altstack || switch) && base < stack.sigaltstack_sp {
        return Err("signal frame exceeds alternate stack");
    }
    let restorer = return_stub(abi, task)?;

    let mut frame = vec![0u8; size];
    frame[..128].copy_from_slice(&info.bytes);
    put64(&mut frame, STACK, stack.sigaltstack_sp as u64);
    let stack_flags = match (stack.sigaltstack_size, on_altstack) {
        (0, _) => 2, // SS_DISABLE
        (_, true) => 1,
        (_, false) => 0,
    };
    put32(&mut frame, STACK + 8, stack_flags);
    put64(&mut frame, STACK + 16, stack.sigaltstack_size as u64);
    encode_context(
        &mut frame,
        base,
        trapframe,
        &fp,
        vector.as_deref(),
        old_mask,
    );
    copy_to_user(task, base, &frame).map_err(|_| "cannot write signal frame")?;
    {
        let mut state = abi.signal_state.lock();
        state.suspend_restore_mask = None;
        let mut blocked = active_mask | action.mask;
        if action.flags & SA_NODEFER == 0 {
            blocked |= 1u64 << (signal as u32 - 1);
        }
        state.blocked.set_raw(blocked & !UNMASKABLE);
        if action.flags & SA_RESETHAND != 0 {
            state.set_handler(signal, signal.default_action());
        }
    }
    trapframe.set_pc(handler as u64);
    trapframe.regs.reg[1] = restorer;
    trapframe.regs.reg[2] = base;
    trapframe.regs.reg[10] = signal as usize;
    trapframe.regs.reg[11] = base;
    trapframe.regs.reg[12] = base + UCONTEXT;
    Ok(())
}

/// Deliver the signal of a synchronous exception, whose context still points at
/// the instruction that raised it. Blocked, ignored and default dispositions
/// cannot defer it, so they leave the task to the fatal path.
fn deliver_fault(
    abi: &LinuxAbi,
    task: &Task,
    frame: &mut Trapframe,
    signal: LinuxSignal,
    code: u32,
    address: usize,
) -> Result<bool, &'static str> {
    let handler = {
        let state = abi.signal_state.lock();
        if state.blocked.is_blocked(signal) {
            return Ok(false);
        }
        match state.get_handler(signal) {
            SignalAction::Custom(handler) => handler,
            _ => return Ok(false),
        }
    };
    let mut info = SignalInfo::kernel(signal);
    put32(&mut info.bytes, 8, code);
    put64(&mut info.bytes, 16, address as u64);
    setup_signal_handler_with_info(abi, task, frame, handler, signal, info)?;
    Ok(true)
}

/// Deliver SIGSEGV for an access the address space does not allow.
pub fn deliver_memory_fault(
    abi: &LinuxAbi,
    task: &Task,
    frame: &mut Trapframe,
    fault: crate::vm::fault::UserMemoryFault,
) -> Result<bool, &'static str> {
    use crate::vm::fault::UserMemoryFaultReason;
    let code = match fault.reason {
        UserMemoryFaultReason::Unmapped => 1,   // SEGV_MAPERR
        UserMemoryFaultReason::Protection => 2, // SEGV_ACCERR
    };
    deliver_fault(
        abi,
        task,
        frame,
        LinuxSignal::SIGSEGV,
        code,
        fault.access.vaddr,
    )
}

/// Deliver the signal for the exception `cause` (as in `scause`), which is not
/// a page fault. Without a handler, the signal becomes the task's death.
pub fn deliver_exception(
    abi: &LinuxAbi,
    task: &Task,
    frame: &mut Trapframe,
    address: usize,
    cause: u64,
) -> bool {
    let (signal, code) = match cause {
        2 => (LinuxSignal::SIGILL, 1),          // ILL_ILLOPC
        3 => (LinuxSignal::SIGTRAP, 1),         // TRAP_BRKPT
        0 | 4 | 6 => (LinuxSignal::SIGBUS, 1),  // BUS_ADRALN
        1 | 5 | 7 => (LinuxSignal::SIGSEGV, 2), // SEGV_ACCERR
        _ => return false,
    };
    if matches!(
        deliver_fault(abi, task, frame, signal, code, address),
        Ok(true)
    ) {
        return true;
    }
    task.mark_signal_termination(signal as u8);
    false
}

/// Return from a signal handler to the context saved in the frame at `sp`.
pub fn sys_rt_sigreturn(abi: &mut LinuxRiscv64Abi, trapframe: &mut Trapframe) -> usize {
    let Some(task) = mytask() else {
        return usize::MAX;
    };
    let base = trapframe.regs.reg[2];
    let result = read_frame(&task, base).and_then(|(frame, vlenb)| {
        let (fp, vector) = decode_context(&frame, vlenb, trapframe)?;
        Ok((get64(&frame, MASK), fp, vector))
    });
    match result {
        Ok((mask, fp, vector)) => {
            abi.0
                .signal_state
                .lock()
                .blocked
                .set_raw(mask & !UNMASKABLE);
            restore_live_state(&task, fp, vector);
            // The syscall dispatcher writes this value to a0. Preserve the
            // interrupted result rather than replacing it with sigreturn's 0.
            trapframe.get_return_value()
        }
        Err(error) => {
            crate::println!("[linux] sigreturn failed: {}", error);
            task.mark_signal_termination(LinuxSignal::SIGSEGV as u8);
            task.request_deferred_exit_group(128 + LinuxSignal::SIGSEGV as i32);
            usize::MAX
        }
    }
}

/// Copy in the frame at `base`, with the vector register size its record must
/// have (0 when the task has no vector registers).
fn read_frame(task: &Task, base: usize) -> Result<(vec::Vec<u8>, usize), &'static str> {
    const UNREADABLE: &str = "cannot read signal frame";
    if base & 15 != 0 {
        return Err(UNREADABLE);
    }
    let mut frame = vec![0u8; FRAME_SIZE];
    copy_from_user(task, base, &mut frame).map_err(|_| UNREADABLE)?;
    if get32(&frame, EXTENSIONS) != VECTOR_MAGIC {
        return Ok((frame, 0));
    }
    let vlenb = task
        .vcpu
        .lock()
        .vector
        .as_ref()
        .map_or(0, |vector| vector.vlenb);
    let size = FRAME_SIZE + vector_record_size(vlenb);
    if vlenb == 0 || size > MAX_FRAME_SIZE {
        return Err("signal frame has vector registers the task never used");
    }
    frame.resize(size, 0);
    copy_from_user(task, base, &mut frame).map_err(|_| UNREADABLE)?;
    Ok((frame, vlenb))
}

/// Install one newly unblocked handler after the syscall result has been saved.
pub fn deliver_pending_handler(abi: &LinuxAbi, frame: &mut Trapframe, result: usize) -> usize {
    frame.set_return_value(result);
    let pending = {
        let mut state = abi.signal_state.lock();
        loop {
            let Some(signal) = state.next_deliverable_signal() else {
                break None;
            };
            let SignalAction::Custom(handler) = state.get_handler(signal) else {
                break None;
            };
            if let Some(info) = state.take_pending_info(signal) {
                break Some((signal, handler, info));
            }
        }
    };
    if let Some((signal, handler, info)) = pending
        && let Some(task) = mytask()
        && let Err(error) = setup_signal_handler_with_info(abi, &task, frame, handler, signal, info)
    {
        crate::println!("[linux] signal frame failed: {}", error);
        task.mark_signal_termination(LinuxSignal::SIGSEGV as u8);
        task.request_deferred_exit_group(128 + LinuxSignal::SIGSEGV as i32);
    }
    frame.get_return_value()
}

/// Arch-specific fallback syscall table for RISC-V 64.
pub fn dispatch_arch_syscall(
    abi: &mut LinuxRiscv64Abi,
    trapframe: &mut Trapframe,
    syscall_number: usize,
) -> Option<usize> {
    match syscall_number {
        133 => Some(crate::abi::linux::generic::signal::sys_rt_sigsuspend(
            &mut abi.0, trapframe,
        )),
        139 => Some(sys_rt_sigreturn(abi, trapframe)),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::environment::{PAGE_SIZE, USER_STACK_END};
    use crate::task::{clear_mock_current_task, set_mock_current_task};
    use alloc::sync::Arc;

    const HANDLER: usize = 0x40_0000;

    fn task_with_stack(name: &str) -> Arc<Task> {
        let task = crate::task::new_user_task(name.into(), 0);
        task.vm_manager
            .set_asid(crate::arch::vm::alloc_virtual_address_space());
        task.allocate_stack_pages(USER_STACK_END - 3 * PAGE_SIZE, 3)
            .unwrap();
        Arc::new(task)
    }

    fn read(task: &Task, base: usize, size: usize) -> vec::Vec<u8> {
        let mut frame = vec![0; size];
        copy_from_user(task, base, &mut frame).unwrap();
        frame
    }

    #[test_case]
    fn frame_layout_matches_the_uapi() {
        assert_eq!(MCONTEXT % 16, 0);
        assert_eq!(FRAME_SIZE, 128 + 176 + 784);
        assert_eq!(FRAME_SIZE % 16, 0);
        assert_eq!((EXTENSIONS + RECORD_HEADER) % 16, 0);
    }

    #[test_case]
    fn context_survives_the_frame() {
        let mut original = Trapframe::new();
        for index in 1..32 {
            original.regs.reg[index] = index * 17 + 3;
        }
        original.set_pc(0x40_0080);
        let mut fp = FpuContext::new();
        fp.f[0] = 0x1234;
        fp.f[31] = 0x8765;
        fp.fcsr = 0x21;
        let mut vector = VectorContext::new();
        vector.vlenb = 16;
        vector.vl = 5;
        vector.vtype = 0xc3;
        vector.vcsr = 5;
        for (index, word) in vector.v.as_flattened_mut().iter_mut().take(64).enumerate() {
            *word = index as u64 + 1;
        }
        let size = FRAME_SIZE + vector_record_size(16);
        let mut frame = vec![0; size];
        encode_context(&mut frame, 0x1000, &original, &fp, Some(&vector), 0x55);
        assert_eq!(get64(&frame, MASK), 0x55);
        assert_eq!(
            get64(&frame, EXTENSIONS + RECORD_HEADER + 40) as usize,
            0x1000 + EXTENSIONS + RECORD_HEADER + VECTOR_STATE
        );

        let mut restored = Trapframe::new();
        let (restored_fp, restored_vector) = decode_context(&frame, 16, &mut restored).unwrap();
        let restored_vector = restored_vector.unwrap();
        assert_eq!(restored.get_current_pc(), 0x40_0080);
        assert_eq!(restored.regs.reg, original.regs.reg);
        assert_eq!(restored_fp.f, fp.f);
        assert_eq!(restored_fp.fcsr, fp.fcsr);
        assert_eq!(restored_vector.v, vector.v);
        assert_eq!(restored_vector.vl, 5);
        assert_eq!(restored_vector.vtype, 0xc3);
        assert_eq!(restored_vector.vcsr, 5);
    }

    #[test_case]
    fn malformed_frames_change_no_register() {
        let mut original = Trapframe::new();
        original.set_pc(0x40_0000);
        let mut frame = vec![0; FRAME_SIZE];
        encode_context(&mut frame, 0, &original, &FpuContext::new(), None, 0);
        for (offset, value) in [
            (REGS, 0x40_0001),
            (RESERVED, 1),
            (EXTENSIONS, 1),
            (EXTENSIONS, VECTOR_MAGIC),
        ] {
            let mut bad = frame.clone();
            put32(&mut bad, offset, value);
            let mut target = Trapframe::new();
            target.set_pc(0x1234);
            assert!(decode_context(&bad, 0, &mut target).is_err());
            assert_eq!(target.get_current_pc(), 0x1234);
        }
    }

    #[test_case]
    fn handler_gets_siginfo_and_sigreturn_resumes_the_interrupted_context() {
        let task = task_with_stack("riscv-signal-frame");
        let mut abi = LinuxRiscv64Abi::default();
        let mut info = SignalInfo::kernel(LinuxSignal::SIGUSR1);
        put32(&mut info.bytes, 16, 1234);
        {
            let mut state = abi.signal_state.lock();
            state.set_handler(LinuxSignal::SIGUSR1, SignalAction::Custom(HANDLER));
            state
                .queue_pending_info(LinuxSignal::SIGUSR1, info)
                .unwrap();
        }
        set_mock_current_task(task.clone());
        let mut frame = Trapframe::new();
        frame.set_pc(0x50_0004);
        frame.regs.reg[2] = USER_STACK_END - 24;
        frame.regs.reg[8] = 0xabc;
        assert_eq!(
            deliver_pending_handler(&abi.0, &mut frame, 17),
            LinuxSignal::SIGUSR1 as usize
        );
        assert_eq!(frame.get_current_pc(), HANDLER as u64);
        let base = frame.regs.reg[2];
        assert_eq!(base % 16, 0);
        assert_eq!(frame.regs.reg[11], base);
        assert_eq!(frame.regs.reg[12], base + UCONTEXT);
        // The handler returns into executable memory, not onto the stack.
        let mut stub = [0; 8];
        copy_from_user(&task, frame.regs.reg[1], &mut stub).unwrap();
        assert_eq!(get32(&stub, 0), 0x08b0_0893);
        assert_ne!(frame.regs.reg[1] & !0xfff, base & !0xfff);
        let saved = read(&task, base, FRAME_SIZE);
        assert_eq!(get32(&saved, 0), LinuxSignal::SIGUSR1 as u32);
        assert_eq!(get32(&saved, 16), 1234);
        assert!(
            abi.signal_state
                .lock()
                .blocked
                .is_blocked(LinuxSignal::SIGUSR1)
        );

        assert_eq!(sys_rt_sigreturn(&mut abi, &mut frame), 17);
        assert_eq!(frame.get_current_pc(), 0x50_0004);
        assert_eq!(frame.regs.reg[2], USER_STACK_END - 24);
        assert_eq!(frame.regs.reg[8], 0xabc);
        assert_eq!(abi.signal_state.lock().blocked.raw(), 0);
        clear_mock_current_task();
    }

    #[test_case]
    fn faults_reach_a_handler_unless_blocked() {
        let task = task_with_stack("riscv-signal-fault");
        let abi = LinuxRiscv64Abi::default();
        let mut frame = Trapframe::new();
        frame.set_pc(0x50_0000);
        frame.regs.reg[2] = USER_STACK_END - 16;
        let illegal = |frame: &mut Trapframe| deliver_exception(&abi.0, &task, frame, 0x50_0000, 2);
        assert!(!illegal(&mut frame));
        {
            let mut state = abi.signal_state.lock();
            state.set_handler(LinuxSignal::SIGILL, SignalAction::Custom(HANDLER));
            state.blocked.set_raw(1 << (LinuxSignal::SIGILL as u32 - 1));
        }
        assert!(!illegal(&mut frame));
        assert_eq!(frame.get_current_pc(), 0x50_0000);
        abi.signal_state.lock().blocked.set_raw(0);
        assert!(illegal(&mut frame));
        assert_eq!(frame.get_current_pc(), HANDLER as u64);
        let saved = read(&task, frame.regs.reg[2], FRAME_SIZE);
        assert_eq!(get32(&saved, 0), LinuxSignal::SIGILL as u32);
        assert_eq!(get32(&saved, 8), 1);
        assert_eq!(get64(&saved, 16), 0x50_0000);
        assert_eq!(get64(&saved, REGS), 0x50_0000);
    }

    #[test_case]
    fn alternate_stack_holds_the_frame_or_the_delivery_fails() {
        let task = task_with_stack("riscv-signal-altstack");
        let mut abi = LinuxRiscv64Abi::default();
        let bottom = USER_STACK_END - 3 * PAGE_SIZE;
        abi.0.thread_state.sigaltstack_sp = bottom;
        abi.0.thread_state.sigaltstack_size = 2048;
        let action = crate::abi::linux::generic::signal::Sigaction {
            handler: HANDLER,
            flags: SA_ONSTACK,
            mask: 0,
        };
        abi.signal_state
            .lock()
            .install_sigaction(LinuxSignal::SIGUSR2, action);
        let mut frame = Trapframe::new();
        frame.set_pc(0x50_0000);
        frame.regs.reg[2] = USER_STACK_END - 16;
        let deliver = |frame: &mut Trapframe| {
            let info = SignalInfo::kernel(LinuxSignal::SIGUSR2);
            setup_signal_handler_with_info(
                &abi.0,
                &task,
                frame,
                HANDLER,
                LinuxSignal::SIGUSR2,
                info,
            )
        };
        deliver(&mut frame).unwrap();
        let base = frame.regs.reg[2];
        assert_eq!(base, (bottom + 2048 - FRAME_SIZE) & !15);
        assert_eq!(get32(&read(&task, base, FRAME_SIZE), STACK + 8), 0);
        // No room is left for a second frame on the same stack.
        assert!(deliver(&mut frame).is_err());
        assert_eq!(frame.regs.reg[2], base);
    }
}
