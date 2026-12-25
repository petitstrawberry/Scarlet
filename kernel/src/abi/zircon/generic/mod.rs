//! What the Zircon ABI is on every architecture.

mod syscall;
mod vdso;

use super::arch;
use crate::{
    abi::{AbiModule, EventProcessOutcome},
    arch::Trapframe,
    ipc::{Event, EventContent, event::ProcessControlType},
    object::KernelObject,
    task::{
        Task,
        elf_loader::{
            LoadStrategy, analyze_and_load_mapped_elf, find_interpreter_path, read_elf_header,
        },
        mytask,
    },
    vm::setup_user_stack,
};
use alloc::{
    boxed::Box,
    string::{String, ToString},
};
use core::sync::atomic::{AtomicUsize, Ordering};
use syscall::{SYSCALLS, ZX_OK};

/// The interpreter a Fuchsia executable names. It is not a path: the loader
/// service finds the dynamic linker by this name.
const INTERPRETER: &str = "ld.so.1";
/// The entry's first argument when the process gets no bootstrap channel.
const ZX_HANDLE_INVALID: usize = 0;
/// `ZX_TASK_RETCODE_SYSCALL_KILL`: ended by another process.
const RETCODE_SYSCALL_KILL: i32 = -1024;
/// `ZX_TASK_RETCODE_EXCEPTION_KILL`: ended by an exception nobody handled.
const RETCODE_EXCEPTION_KILL: i32 = -1028;

/// What a thread starts with.
pub(super) struct Registers {
    pub entry: usize,
    pub stack: usize,
    pub arguments: [usize; 2],
}

/// The Zircon ABI of a process.
#[derive(Default)]
pub struct ZirconAbi {
    /// The address of the vDSO's code, set when a program is loaded.
    vdso_text: AtomicUsize,
}

impl AbiModule for ZirconAbi {
    fn name() -> &'static str {
        arch::NAME
    }

    fn get_name(&self) -> String {
        arch::NAME.to_string()
    }

    fn execution_domain(&self) -> &'static str {
        arch::NAME
    }

    fn clone_boxed(&self) -> Box<dyn AbiModule + Send + Sync> {
        Box::new(Self {
            vdso_text: AtomicUsize::new(self.vdso_text.load(Ordering::Relaxed)),
        })
    }

    fn handle_syscall(&mut self, trapframe: &mut Trapframe) -> Result<usize, &'static str> {
        let task = mytask().ok_or("no current task")?;
        let number = trapframe.get_syscall_number();
        let pc = trapframe.get_current_pc() as usize;
        let status = if vdso::is_call_site(self.vdso_text.load(Ordering::Relaxed), number, pc) {
            SYSCALLS[number].1(&task, &arch::arguments(trapframe))
        } else {
            // Zircon raises an exception here, which ends the process unless a
            // debugger handles it.
            crate::println!(
                "zircon: {} made system call {:#x} outside the vDSO, at {:#x}",
                task.name.read(),
                number,
                pc
            );
            task.request_deferred_exit_group(RETCODE_EXCEPTION_KILL);
            ZX_OK
        };
        trapframe.increment_pc_next(&task);
        Ok(status as isize as usize)
    }

    fn can_execute_binary(
        &self,
        file_object: &KernelObject,
        _file_path: &str,
        _current_abi: Option<&(dyn AbiModule + Send + Sync)>,
    ) -> Option<u8> {
        // A program without an interpreter carries nothing that tells it from
        // another system's; it needs an explicit choice of ABI.
        let file = file_object.as_file()?;
        let header = read_elf_header(file).ok()?;
        if header.e_machine != arch::MACHINE {
            return None;
        }
        let interpreter = find_interpreter_path(&header, file).ok()?;
        (interpreter.as_deref() == Some(INTERPRETER)).then_some(100)
    }

    fn execute_binary(
        &self,
        file_object: &KernelObject,
        argv: &[&str],
        _envp: &[&str],
        task: &Task,
        trapframe: &mut Trapframe,
    ) -> Result<(), &'static str> {
        let file = file_object
            .as_file()
            .ok_or("Invalid file object type for binary execution")?;
        for size in [&task.text_size, &task.data_size, &task.stack_size] {
            size.store(0, Ordering::SeqCst);
        }
        task.brk.store(usize::MAX, Ordering::SeqCst);

        let strategy = LoadStrategy {
            choose_base_address: |_, _| arch::USER_BASE as u64,
            resolve_interpreter: |_| None,
        };
        let image = analyze_and_load_mapped_elf(
            file,
            file_object.as_memory_mappable_arc(),
            task,
            &strategy,
        )
        .map_err(|error| {
            crate::println!("zircon: ELF loading failed: {}", error.message);
            "Failed to load ELF binary"
        })?;
        if image.base_address.is_none() {
            return Err("Zircon programs must be position independent");
        }
        *task.name.write() = argv.first().unwrap_or(&"Unnamed Task").to_string();

        crate::arch::vm::get_root_pagetable(task.vm_manager.get_asid())
            .ok_or("No page table for the new image")?
            .unmap_all_no_flush();
        crate::arch::vm::setup_trampoline_for_user(&task.vm_manager);
        let stack = setup_user_stack(task)?.1;
        let vdso = vdso::map_into(&task.vm_manager)?;
        self.vdso_text.store(vdso.text, Ordering::Relaxed);

        let registers = Registers {
            entry: usize::try_from(image.entry_point)
                .map_err(|_| "ELF entry exceeds native address width")?,
            stack,
            arguments: [ZX_HANDLE_INVALID, vdso.base],
        };
        let mut vcpu = task.vcpu.lock();
        arch::set_registers(&mut vcpu, &registers);
        crate::arch::vm::flush_all_tlb();
        vcpu.switch(trapframe);
        Ok(())
    }

    fn handle_event(
        &mut self,
        event: Event,
        _target_task_id: usize,
    ) -> Result<EventProcessOutcome, &'static str> {
        // Zircon has no signals: whoever ends a process kills it.
        Ok(match event.content {
            EventContent::ProcessControl(
                ProcessControlType::Kill
                | ProcessControlType::Terminate
                | ProcessControlType::Interrupt
                | ProcessControlType::Quit
                | ProcessControlType::Hangup,
            ) => EventProcessOutcome::Exited(RETCODE_SYSCALL_KILL),
            _ => EventProcessOutcome::Continue,
        })
    }

    fn as_any(&self) -> &dyn core::any::Any {
        self
    }

    fn as_any_mut(&mut self) -> &mut dyn core::any::Any {
        self
    }
}

fn register_zircon_abi() {
    crate::register_abi!(ZirconAbi);
}
crate::late_initcall!(register_zircon_abi);
