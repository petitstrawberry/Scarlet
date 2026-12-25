//! What the Zircon ABI is on every architecture.

mod channel;
mod event;
mod futex;
mod loader;
mod object;
mod port;
pub(super) mod process;
mod status;
mod stream;
mod syscall;
mod timer;
mod vdso;
mod vmar;
mod vmo;

use super::arch;
use crate::{
    abi::{AbiModule, EventProcessOutcome},
    arch::Trapframe,
    ipc::{Event, EventContent, event::ProcessControlType},
    object::KernelObject,
    sync::Once,
    task::{
        Task,
        elf_loader::{find_interpreter_path, read_elf_header},
        mytask,
    },
};
use alloc::{
    boxed::Box,
    string::{String, ToString},
    sync::Arc,
};
use core::sync::atomic::Ordering;
use object::signal;
use process::{Context, Thread};
use status::Status;
use syscall::Call;

/// The interpreter a Fuchsia executable names. It is not a path: the loader
/// service finds the dynamic linker by this name.
const INTERPRETER: &str = "ld.so.1";
/// `ZX_TASK_RETCODE_SYSCALL_KILL`: ended by another process.
const RETCODE_SYSCALL_KILL: i32 = -1024;
/// `ZX_TASK_RETCODE_EXCEPTION_KILL`: ended by an exception nobody handled.
const RETCODE_EXCEPTION_KILL: i32 = -1028;

/// The Zircon ABI of a process.
#[derive(Default)]
pub struct ZirconAbi {
    /// Set when a program is loaded.
    current: Once<Current>,
}

/// Which thread a task is.
#[derive(Clone)]
struct Current {
    process: Arc<Context>,
    thread: Arc<Thread>,
}

impl ZirconAbi {
    /// Belong to the new `thread` of the same process.
    fn become_thread(&mut self, thread: Arc<Thread>) {
        if let Some(current) = self.current.get() {
            let process = current.process.clone();
            self.current = Once::new();
            self.current.call_once(|| Current { process, thread });
        }
    }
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
        let current = Once::new();
        if let Some(this) = self.current.get() {
            current.call_once(|| this.clone());
        }
        Box::new(Self { current })
    }

    fn handle_syscall(&mut self, trapframe: &mut Trapframe) -> Result<usize, &'static str> {
        let task = mytask().ok_or("no current task")?;
        let Current { process, .. } = self.current.get().ok_or("no Zircon program")?;
        let number = trapframe.get_syscall_number();
        let pc = trapframe.get_current_pc();
        if !vdso::is_call_site(process.vdso_text, number, pc as usize) {
            // Zircon raises an exception here, which ends the process unless a
            // debugger handles it.
            crate::println!(
                "zircon: {} made system call {:#x} outside the vDSO, at {:#x}",
                task.name.read(),
                number,
                pc
            );
            task.request_deferred_exit_group(RETCODE_EXCEPTION_KILL);
            return Ok(0);
        }
        let arguments = arch::arguments(trapframe);
        let result = syscall::dispatch(
            number,
            &mut Call {
                task: &task,
                process,
                frame: trapframe,
                arguments,
            },
        );
        match result {
            Ok(value) => Ok(value),
            Err(Status::Restart) => Ok(trapframe.restart_syscall(arguments[0])),
            Err(status) => Ok(status as i32 as usize),
        }
    }

    fn on_process_exit(&mut self, _task: &Task) {
        // Others notice now that the process is gone, not when it is reaped.
        if let Some(Current { process, .. }) = self.current.get() {
            process.handles.clear();
            process.object.base.signals.update(0, signal::TERMINATED);
        }
    }

    fn on_task_exit(&mut self, task: &Task) {
        if let Some(Current { process, thread }) = self.current.get() {
            thread
                .base
                .signals
                .update(signal::THREAD_RUNNING, signal::TERMINATED);
            // Every task of the process holds it. The last one takes the
            // process along.
            if Arc::strong_count(process) == 1 {
                self.on_process_exit(task);
            }
        }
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
        envp: &[&str],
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

        crate::arch::vm::get_root_pagetable(task.vm_manager.get_asid())
            .ok_or("No page table for the new image")?
            .unmap_all_no_flush();
        crate::arch::vm::setup_trampoline_for_user(&task.vm_manager);
        let path = argv.first().copied().unwrap_or("Unnamed Task");
        let start = loader::read(file, path.rsplit('/').next().unwrap_or(path))
            .and_then(|program| process::start(task, program, argv, envp))
            .map_err(|status| {
                crate::println!("zircon: cannot start {}: {:?}", path, status);
                "Failed to load Zircon program"
            })?;
        *task.name.write() = path.to_string();
        self.current.call_once(|| Current {
            process: Arc::new(start.context),
            thread: start.thread,
        });

        let mut vcpu = task.vcpu.lock();
        arch::set_registers(&mut vcpu, &start.registers);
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
