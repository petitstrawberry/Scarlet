use alloc::{boxed::Box, string::ToString, sync::Arc};
use core::sync::atomic::Ordering;

use crate::abi::linux::generic;
use crate::{
    abi::{AbiModule, EventProcessOutcome},
    arch::{self, IntRegisters},
    fs::SeekFrom,
    late_initcall, register_abi,
    task::elf_loader::{ExecutionMode, LoadStrategy, LoadTarget, analyze_and_load_mapped_elf},
};

pub mod signal;
mod vdso;

const TRACE_KVM_COMPAT_SYSCALLS: bool = false;

fn trace_kvm_compat_syscall(trapframe: &crate::arch::Trapframe, syscall_number: usize) {
    if !TRACE_KVM_COMPAT_SYSCALLS {
        return;
    }

    let Some(task) = crate::task::mytask() else {
        return;
    };
    let task_name = task.name.read();
    if !task_name.contains("firectl") && !task_name.contains("firecracker") {
        return;
    }

    match syscall_number {
        40 | 56 | 57 | 95 | 97 | 124 | 135 | 167 | 172 | 178 | 220 | 221 | 222 | 226 | 260
        | 278 | 434 => {
            crate::println!(
                "[linux-aarch64-trace] task={} pid={} syscall={} args=[{:#x}, {:#x}, {:#x}, {:#x}, {:#x}, {:#x}]",
                task_name.as_str(),
                task.get_id(),
                syscall_number,
                trapframe.get_arg(0),
                trapframe.get_arg(1),
                trapframe.get_arg(2),
                trapframe.get_arg(3),
                trapframe.get_arg(4),
                trapframe.get_arg(5),
            );
        }
        _ => {}
    }
}

#[derive(Clone)]
pub struct LinuxAarch64Abi(pub generic::LinuxAbi);

impl Default for LinuxAarch64Abi {
    fn default() -> Self {
        Self(generic::LinuxAbi::default())
    }
}

impl core::ops::Deref for LinuxAarch64Abi {
    type Target = generic::LinuxAbi;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl core::ops::DerefMut for LinuxAarch64Abi {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

impl AbiModule for LinuxAarch64Abi {
    fn name() -> &'static str {
        "linux-aarch64"
    }

    fn get_name(&self) -> alloc::string::String {
        Self::name().to_string()
    }

    fn clone_boxed(&self) -> alloc::boxed::Box<dyn AbiModule + Send + Sync> {
        Box::new(self.clone())
    }

    fn execution_domain(&self) -> &'static str {
        "linux-aarch64"
    }
    fn handle_user_memory_fault(
        &mut self,
        fault: crate::vm::fault::UserMemoryFault,
        frame: &mut crate::arch::Trapframe,
    ) -> Result<bool, &'static str> {
        let task = crate::task::mytask().ok_or("memory fault without task")?;
        self.0.bind_task_signals(&task);
        let result = signal::deliver_memory_fault(&self.0, &task, frame, fault);
        if !matches!(result, Ok(true)) {
            task.mark_signal_termination(11);
        }
        result
    }
    fn handle_execution_denial(
        &mut self,
        denial: crate::shield::execution::Denial,
        frame: &mut crate::arch::Trapframe,
    ) -> Result<usize, &'static str> {
        Ok(generic::seccomp::handle_denial(&mut self.0, denial, frame))
    }

    fn handle_syscall(
        &mut self,
        trapframe: &mut crate::arch::Trapframe,
    ) -> Result<usize, &'static str> {
        let syscall_number = trapframe.get_syscall_number();
        if let Some(task) = crate::task::mytask() {
            self.0.bind_task_signals(&task);
        }
        if syscall_number == 0 {
            return Ok(generic::unsupported_syscall(trapframe));
        }

        trace_kvm_compat_syscall(trapframe, syscall_number);

        if let Some(result) =
            generic::dispatch_common_syscall(&mut self.0, trapframe, syscall_number)
        {
            generic::signal::deliver_pending_signals(&mut self.0);
            return Ok(signal::deliver_pending_handler(&self.0, trapframe, result));
        }

        if let Some(result) = signal::dispatch_arch_syscall(self, trapframe, syscall_number) {
            generic::signal::deliver_pending_signals(&mut self.0);
            return Ok(signal::deliver_pending_handler(&self.0, trapframe, result));
        }

        crate::println!("Invalid Syscall number: {}", syscall_number);
        Ok(generic::unsupported_syscall(trapframe))
    }

    fn handle_event(
        &mut self,
        event: crate::ipc::Event,
        target_task_id: usize,
    ) -> Result<EventProcessOutcome, &'static str> {
        generic::signal::handle_event_for_task(
            &self.0,
            &event,
            target_task_id,
            signal::setup_signal_handler_with_info,
        )
    }

    fn on_task_cloned(
        &mut self,
        _parent_task: &crate::task::Task,
        _child_task: &crate::task::Task,
        _flags: crate::task::CloneFlags,
    ) -> Result<(), &'static str> {
        if !_flags.is_set(crate::task::CloneFlagsDef::Files) {
            self.0.unshare_fd_table();
        }
        if !_flags.is_set(crate::task::CloneFlagsDef::Thread) {
            self.0.reset_posix_timers();
            self.0.reset_record_locks();
        }
        let thread = _flags.is_set(crate::task::CloneFlagsDef::Thread);
        self.0.clone_signal_state_with_group(
            self.0.thread_state.pending_clone_share_sighand || thread,
            thread,
        );
        self.0.bind_task_signals(_child_task);

        let clear_child_tid = if _flags.is_set(crate::task::CloneFlagsDef::ClearChildTid) {
            self.0.thread_state.clear_child_tid_ptr
        } else {
            None
        };
        let mut ts = self.0.thread_state.clone();
        let parent_tgid = ts.tgid;
        let is_thread = ts.pending_clone_is_thread;

        ts.tgid = if is_thread {
            if parent_tgid != 0 {
                parent_tgid
            } else {
                _parent_task.get_namespace_id()
            }
        } else {
            0
        };

        ts.pending_clone_is_thread = false;
        ts.pending_clone_share_sighand = false;
        self.0.thread_state = ts;
        _child_task.set_linux_clear_child_tid(clear_child_tid);
        Ok(())
    }

    fn on_task_exit(&mut self, task: &crate::task::Task) {
        task.clear_linux_child_tid_on_exit();
        self.0.release_posix_timers_on_task_exit();
        self.0.reset_record_locks();
    }

    fn on_process_exit(&mut self, _task: &crate::task::Task) {
        self.0.cancel_posix_timers_on_process_exit();
        self.0.clear_record_locks();
    }

    fn on_exec_commit(&mut self, _task: &crate::task::Task) {
        self.0.commit_exec_record_locks();
    }

    fn get_task_namespace(&self) -> Arc<crate::task::namespace::TaskNamespace> {
        self.0.namespace.clone()
    }

    fn can_execute_binary(
        &self,
        file_object: &crate::object::KernelObject,
        file_path: &str,
        current_abi: Option<&(dyn AbiModule + Send + Sync)>,
    ) -> Option<u8> {
        let magic_score = match file_object.as_file() {
            Some(file_obj) => {
                let mut magic_buffer = [0u8; 4];
                file_obj.seek(SeekFrom::Start(0)).ok();
                match file_obj.read(&mut magic_buffer) {
                    Ok(bytes_read) if bytes_read >= 4 => {
                        if magic_buffer == [0x7F, b'E', b'L', b'F'] {
                            35
                        } else {
                            return None;
                        }
                    }
                    _ => return None,
                }
            }
            None => return None,
        };

        let mut confidence = magic_score;

        if let Some(file_obj) = file_object.as_file() {
            let mut osabi_buffer = [0u8; 1];
            file_obj.seek(SeekFrom::Start(7)).ok();
            match file_obj.read(&mut osabi_buffer) {
                Ok(bytes_read) if bytes_read == 1 => {
                    // ELFOSABI_NONE, or ELFOSABI_GNU: static glibc binaries
                    // that contain IFUNC relocations are marked GNU.
                    if matches!(osabi_buffer[0], 0 | 3) {
                        confidence += 50;
                    }
                }
                _ => return None,
            }
        } else {
            return None;
        }

        if file_path.contains("linux") || file_path.ends_with(".linux") {
            confidence += 20;
        } else if file_path.ends_with(".elf") {
            confidence += 5;
        }

        if let Some(abi) = current_abi {
            if abi.get_name() == self.get_name() {
                confidence += 15;
            }
        }

        // Generic ELF/path/inheritance heuristics must not tie with a derived
        // ABI's positive format identification (for example its interpreter).
        Some(confidence.min(95))
    }

    fn execute_binary(
        &self,
        file_object: &crate::object::KernelObject,
        argv: &[&str],
        envp: &[&str],
        task: &crate::task::Task,
        trapframe: &mut crate::arch::Trapframe,
    ) -> Result<(), &'static str> {
        match file_object.as_file() {
            Some(file_obj) => {
                task.text_size.store(0, Ordering::SeqCst);
                task.data_size.store(0, Ordering::SeqCst);
                task.stack_size.store(0, Ordering::SeqCst);
                task.brk
                    .store(usize::MAX, core::sync::atomic::Ordering::SeqCst);

                match analyze_and_load_mapped_elf(
                    file_obj,
                    file_object.as_memory_mappable_arc(),
                    task,
                    &LoadStrategy {
                        choose_base_address: |target, needs_relocation| match (
                            target,
                            needs_relocation,
                        ) {
                            (LoadTarget::MainProgram, false) => 0,
                            (LoadTarget::MainProgram, true) => 0x40000000,
                            (LoadTarget::Interpreter, _) => 0x40000000,
                            (LoadTarget::SharedLib, _) => 0x50000000,
                        },
                        resolve_interpreter: |requested| requested.map(ToString::to_string),
                    },
                ) {
                    Ok(load_result) => {
                        task.vm_manager.set_mmap_base(generic::mm::LINUX_MMAP_BASE);
                        *task.name.write() =
                            argv.get(0).map_or("linux".to_string(), |s| s.to_string());

                        let mut root_page_table =
                            arch::vm::get_root_pagetable(task.vm_manager.get_asid()).unwrap();
                        root_page_table.unmap_all_no_flush();
                        drop(root_page_table);
                        arch::vm::setup_trampoline_for_user(&task.vm_manager);
                        let (_, stack_top) = generic::exec::setup_exec_stack(task, argv, envp)?;
                        let mut sp = stack_top as usize;

                        if let ExecutionMode::Dynamic { .. } = &load_result.mode {
                            sp -= 96;
                            unsafe {
                                let kaddr = task.vm_manager.translate_to_kva(sp).unwrap();
                                let slice = core::slice::from_raw_parts_mut(kaddr as *mut u8, 96);
                                slice.fill(0);
                            }
                        }

                        // Linux places argv strings before envp strings, both
                        // in ascending address order. Push envp first because
                        // the stack grows down.
                        let env_vaddrs = generic::exec::push_string_vector(task, &mut sp, envp)?;
                        let arg_vaddrs = generic::exec::push_string_vector(task, &mut sp, argv)?;

                        sp = sp & !0xF;

                        use crate::task::elf_loader::build_auxiliary_vector;
                        let mut auxv = build_auxiliary_vector(&load_result);
                        advertise_host_pages(&mut auxv);
                        generic::credentials::update_auxv(task, &mut auxv);
                        generic::exec::add_clock_auxv(&mut auxv)?;
                        if let Some(base) = vdso::map_into(&task.vm_manager)? {
                            const AT_SYSINFO_EHDR: u64 = 33;
                            let end = auxv
                                .iter()
                                .position(|entry| entry.a_type == crate::task::elf_loader::AT_NULL)
                                .ok_or("Missing auxiliary vector terminator")?;
                            auxv.insert(
                                end,
                                crate::task::elf_loader::AuxVec::new(AT_SYSINFO_EHDR, base as u64),
                            );
                        }
                        generic::exec::add_random_auxv(task, &mut sp, &mut auxv)?;

                        let auxv_size = auxv.len() * 16;
                        let envp_size = (env_vaddrs.len() + 1) * 8;
                        let argv_size = (arg_vaddrs.len() + 1) * 8;
                        let argc_size = 8;
                        let total_structured_size = auxv_size + envp_size + argv_size + argc_size;

                        let aligned_size = (total_structured_size + 15) & !15;
                        sp -= aligned_size;
                        let final_sp = sp;
                        let mut current_pos = final_sp;

                        let argc = argv.len() as u64;
                        unsafe {
                            *(task.vm_manager.translate_to_kva(current_pos).unwrap() as *mut u64) =
                                argc;
                        }
                        current_pos += 8;

                        for &arg_vaddr in arg_vaddrs.iter() {
                            unsafe {
                                *(task.vm_manager.translate_to_kva(current_pos).unwrap()
                                    as *mut u64) = arg_vaddr;
                            }
                            current_pos += 8;
                        }
                        unsafe {
                            *(task.vm_manager.translate_to_kva(current_pos).unwrap() as *mut u64) =
                                0;
                        }
                        current_pos += 8;

                        for &env_vaddr in env_vaddrs.iter() {
                            unsafe {
                                *(task.vm_manager.translate_to_kva(current_pos).unwrap()
                                    as *mut u64) = env_vaddr;
                            }
                            current_pos += 8;
                        }
                        unsafe {
                            *(task.vm_manager.translate_to_kva(current_pos).unwrap() as *mut u64) =
                                0;
                        }
                        current_pos += 8;

                        generic::exec::write_auxiliary_vector(task, current_pos, &auxv)?;

                        sp = final_sp;
                        task.vm_manager.record_process_entry_stack(sp)?;

                        task.set_entry_point(load_result.entry_point as usize);
                        task.vcpu.lock().iregs = IntRegisters::new();
                        task.vcpu.lock().set_sp(sp);

                        trapframe.regs = task.vcpu.lock().iregs;
                        trapframe.set_pc(load_result.entry_point);

                        arch::vm::flush_all_tlb();
                        task.vcpu.lock().switch(trapframe);
                        Ok(())
                    }
                    Err(e) => {
                        crate::println!("Failed to load Linux ELF binary: {:?}", e);
                        if e.message == "interpreter execution disabled on mount"
                            || e.message == "execution disabled on mount"
                        {
                            Err("execution disabled on mount")
                        } else {
                            Err("Failed to load Linux ELF binary")
                        }
                    }
                }
            }
            None => Err("Invalid file object type for Linux binary execution"),
        }
    }

    fn prepare_exec_handles(
        &mut self,
        source: Option<&dyn AbiModule>,
        image: &crate::task::Task,
    ) -> Result<(), &'static str> {
        let old = source.and_then(crate::abi::abi_component::<Self>);
        self.0.prepare_exec_fds(old.map(|abi| &abi.0), image);
        Ok(())
    }

    fn initialize_from_existing_handles(
        &mut self,
        _task: &crate::task::Task,
    ) -> Result<(), &'static str> {
        self.0.init_std_fds(0, 1, 2);
        self.0.thread_state.tgid = _task.get_namespace_id();
        Ok(())
    }

    fn as_any(&self) -> &dyn core::any::Any {
        self
    }

    fn as_any_mut(&mut self) -> &mut dyn core::any::Any {
        self
    }
}

fn register_linux_abi() {
    register_abi!(LinuxAarch64Abi);
}

late_initcall!(register_linux_abi);

/// Tell Linux userspace the host's page size where the host protects memory
/// in larger pages than the guest's 4 KiB, unless `linux.page_size=4k` asks
/// for 4 KiB. Userspace then sizes its own mappings and guard pages in whole
/// host pages, which a hosted worker can map natively; a partly mapped host
/// page must be emulated on every access.
fn advertise_host_pages(auxv: &mut [crate::task::elf_loader::AuxVec]) {
    let page = generic::mm::page_size() as u64;
    for entry in auxv.iter_mut() {
        if entry.a_type == crate::task::elf_loader::AT_PAGESZ && entry.a_val < page {
            entry.a_val = page;
        }
    }
}
