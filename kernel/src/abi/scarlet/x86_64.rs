//! Scarlet Native ABI Module (x86-64)
//!
//! This module implements the Scarlet ABI for the Scarlet kernel.
//! It provides the necessary functionality for handling system calls
//! and interacting with the Scarlet kernel.

use alloc::{
    boxed::Box,
    collections::btree_map::BTreeMap,
    string::{String, ToString},
    vec::Vec,
};
use core::sync::atomic::Ordering;

use crate::{
    arch::{IntRegisters, Trapframe, fpu::FpuContext, registers::RFLAGS_DF, vm},
    fs::SeekFrom,
    ipc::event::{Event, EventContent, EventPriority, ProcessControlType},
    late_initcall,
    library::std::usercopy::{copy_from_user, copy_to_user},
    register_abi,
    syscall::syscall_handler,
    task::elf_loader::{
        LoadStrategy, LoadTarget, analyze_and_load_mapped_elf, setup_native_exec_stack,
    },
    vm::setup_user_stack,
};

use crate::abi::{AbiModule, EventProcessOutcome};

/// Maximum number of pending events that can be queued
/// When this limit is reached, oldest events are dropped
const MAX_PENDING_EVENTS: usize = 1024;

/// Size of the user-visible `EventInfo` passed to Scarlet event handlers.
const EVENT_INFO_SIZE: usize = 40;

/// Bytes below the stack pointer that belong to the interrupted function.
const RED_ZONE_SIZE: usize = 128;

/// What an event handler interrupts, saved on the user stack.
///
/// The return address of the handler is directly below it, so that the restorer
/// starts with the stack pointer at this frame.
#[repr(C)]
#[derive(Clone, Copy)]
struct SignalFrame {
    subtype: usize,
    content_type: usize,
    regs: IntRegisters,
    rip: usize,
    rflags: usize,
    rsp: usize,
    fpu: [u8; FpuContext::SIZE],
}

const SIGNAL_FRAME_SIZE: usize = core::mem::size_of::<SignalFrame>();
const SIGNAL_CONTEXT_OFFSET: usize = core::mem::offset_of!(SignalFrame, regs);
// The stack is aligned to 16 bytes at a call.
const _: () = assert!(SIGNAL_FRAME_SIZE.is_multiple_of(16));
// No padding, whose bytes would leak kernel memory.
const _: () = assert!(
    SIGNAL_FRAME_SIZE == 5 * size_of::<usize>() + size_of::<IntRegisters>() + FpuContext::SIZE
);

/// Event handler function pointer type (user-space address)
pub type EventHandler = usize;

/// Event handler registration entry
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct EventHandlerEntry {
    /// Handler function address in user space
    pub handler: EventHandler,
    /// Executable user-space stub that invokes the event-return syscall.
    /// Required: user stacks are not executable.
    pub restorer: Option<usize>,
    /// Whether this handler should be called synchronously
    pub synchronous: bool,
}

/// Event mask for filtering/blocking events
#[derive(Debug, Clone, Default)]
pub struct EventMask {
    /// Blocked event content types (ProcessControl types)
    pub blocked_process_control: u64,
    /// Blocked notification types
    pub blocked_notifications: u64,
    /// Blocked custom event namespaces
    pub blocked_namespaces: Vec<String>,
    /// Block all events flag
    pub block_all: bool,
}

impl EventMask {
    /// Create a new empty event mask (no events blocked)
    pub fn new() -> Self {
        Self::default()
    }

    /// Block all events
    pub fn block_all(&mut self) {
        self.block_all = true;
    }

    /// Unblock all events
    pub fn unblock_all(&mut self) {
        self.block_all = false;
        self.blocked_process_control = 0;
        self.blocked_notifications = 0;
        self.blocked_namespaces.clear();
    }

    /// Block a specific ProcessControlType
    pub fn block_process_control(&mut self, ptype: ProcessControlType) {
        let bit = Self::process_control_bit(ptype);
        self.blocked_process_control |= 1u64 << bit;
    }

    /// Unblock a specific ProcessControlType
    pub fn unblock_process_control(&mut self, ptype: ProcessControlType) {
        let bit = Self::process_control_bit(ptype);
        self.blocked_process_control &= !(1u64 << bit);
    }

    /// Check if a ProcessControlType is blocked
    pub fn is_process_control_blocked(&self, ptype: ProcessControlType) -> bool {
        if self.block_all {
            return true;
        }
        let bit = Self::process_control_bit(ptype);
        (self.blocked_process_control & (1u64 << bit)) != 0
    }

    fn process_control_bit(ptype: ProcessControlType) -> u32 {
        match ptype {
            ProcessControlType::Terminate => 0,
            ProcessControlType::Kill => 1,
            ProcessControlType::Stop => 2,
            ProcessControlType::Continue => 3,
            ProcessControlType::Interrupt => 4,
            ProcessControlType::Quit => 5,
            ProcessControlType::TerminalStop => 6,
            ProcessControlType::TerminalInput => 7,
            ProcessControlType::TerminalOutput => 8,
            ProcessControlType::WindowChange => 9,
            ProcessControlType::Hangup => 10,
            ProcessControlType::ChildExit => 11,
            ProcessControlType::PipeBroken => 12,
            ProcessControlType::Alarm => 13,
            ProcessControlType::IoReady => 14,
            ProcessControlType::User(n) => {
                // Constrain user signals to 0-20 to avoid collisions
                // User signals beyond 20 are treated as 20
                15 + n.min(20)
            }
        }
    }

    /// Check if an event content is blocked
    pub fn is_blocked(&self, content: &EventContent) -> bool {
        if self.block_all {
            return true;
        }
        match content {
            EventContent::ProcessControl(ptype) => self.is_process_control_blocked(*ptype),
            EventContent::Notification(ntype) => {
                let bit = *ntype as u64;
                (self.blocked_notifications & (1 << bit)) != 0
            }
            EventContent::Custom { namespace, .. } => {
                self.blocked_namespaces.iter().any(|ns| ns == namespace)
            }
            _ => false,
        }
    }
}

/// Scarlet Native ABI state
#[derive(Clone)]
pub struct ScarletAbi {
    /// TLS (Thread Local Storage) pointer for this task
    pub tls_pointer: Option<usize>,
    /// clear_child_tid pointer for thread exit notification (Linux-compatible)
    pub clear_child_tid_ptr: Option<usize>,
    /// Event handler table: EventContent discriminant -> handler entry
    pub event_handlers: BTreeMap<u8, EventHandlerEntry>,
    /// Default handler for unhandled events (None = ignore)
    pub default_event_handler: Option<EventHandlerEntry>,
    /// Event mask for blocking events
    pub event_mask: EventMask,
    /// Pending events that were blocked (stored for later delivery)
    pub pending_events: Vec<Event>,
}

impl Default for ScarletAbi {
    fn default() -> Self {
        Self {
            tls_pointer: None,
            clear_child_tid_ptr: None,
            event_handlers: BTreeMap::new(),
            default_event_handler: None,
            event_mask: EventMask::new(),
            pending_events: Vec::new(),
        }
    }
}

impl ScarletAbi {
    // This port has no native synchronous-fault context ABI yet.
    pub(super) fn register_fault_handler(
        &mut self,
        _task: &crate::task::Task,
        _trap: &mut Trapframe,
    ) -> usize {
        usize::MAX
    }

    pub(super) fn return_from_fault(
        &mut self,
        _task: &crate::task::Task,
        _trap: &mut Trapframe,
    ) -> usize {
        usize::MAX
    }

    /// Get the TLS pointer for this task
    pub fn tls_pointer(&self) -> Option<usize> {
        self.tls_pointer
    }

    /// Set the TLS pointer for this task
    pub fn set_tls_pointer(&mut self, ptr: usize) {
        self.tls_pointer = Some(ptr);
    }

    /// Clear the TLS pointer for this task
    pub fn clear_tls_pointer(&mut self) {
        self.tls_pointer = None;
    }

    /// Set the clear_child_tid pointer for thread exit notification
    pub fn set_clear_child_tid(&mut self, ptr: usize) {
        self.clear_child_tid_ptr = Some(ptr);
    }

    /// Handle task exit with TLS cleanup (Linux-compatible)
    pub fn on_task_exit(&mut self, task: &crate::task::Task) {
        // Linux-compatible behavior: write 0 to clear_child_tid and futex wake
        if let Some(ptr) = self.clear_child_tid_ptr {
            let _ = copy_to_user(&task, ptr, &0i32.to_ne_bytes());
            // Note: Futex wake for clear_child_tid is handled by the Linux ABI's
            // on_task_exit implementation. For Scarlet Native, we just clear the value.
        }
    }

    /// Register an event handler for a specific event content type
    pub fn register_event_handler(
        &mut self,
        content_type: u8,
        handler: EventHandler,
        synchronous: bool,
        restorer: Option<usize>,
    ) {
        self.event_handlers.insert(
            content_type,
            EventHandlerEntry {
                handler,
                restorer,
                synchronous,
            },
        );
    }

    /// Unregister an event handler for a specific event content type
    pub fn unregister_event_handler(&mut self, content_type: u8) {
        self.event_handlers.remove(&content_type);
    }

    /// Set the default event handler for unhandled events
    pub fn set_default_event_handler(
        &mut self,
        handler: EventHandler,
        synchronous: bool,
        restorer: Option<usize>,
    ) {
        self.default_event_handler = Some(EventHandlerEntry {
            handler,
            restorer,
            synchronous,
        });
    }

    /// Clear the default event handler
    pub fn clear_default_event_handler(&mut self) {
        self.default_event_handler = None;
    }

    /// Get the event handler for a specific event content type
    fn get_event_handler(&self, content: &EventContent) -> Option<EventHandlerEntry> {
        let content_type = content_type_discriminant(content);
        self.event_handlers
            .get(&content_type)
            .copied()
            .or(self.default_event_handler)
    }

    /// Handle an incoming event (called by EventManager)
    pub fn handle_incoming_event(
        &mut self,
        event: Event,
        task: &crate::task::Task,
    ) -> Result<EventProcessOutcome, &'static str> {
        // Check if event is blocked by mask
        if self.event_mask.is_blocked(&event.content) {
            // Store in pending queue for later delivery when unblocked
            // Enforce maximum queue length to prevent unbounded memory growth
            if self.pending_events.len() >= MAX_PENDING_EVENTS {
                // Drop oldest event (FIFO overflow policy)
                self.pending_events.remove(0);
                crate::println!(
                    "[ScarletAbi] Warning: Pending event queue overflow, dropping oldest event"
                );
            }
            self.pending_events.push(event);
            return Ok(EventProcessOutcome::Pending);
        }

        // Process the event immediately
        self.process_event(event, task)
    }

    /// Process a single event
    fn process_event(
        &self,
        event: Event,
        task: &crate::task::Task,
    ) -> Result<EventProcessOutcome, &'static str> {
        match &event.content {
            EventContent::ProcessControl(ptype) => self.handle_process_control_event(*ptype, task),
            EventContent::Message { .. } => {
                // Message events require a handler
                if let Some(handler) = self.get_event_handler(&event.content) {
                    self.invoke_user_handler(handler, event, task)
                } else {
                    Ok(EventProcessOutcome::Continue) // No handler, ignore
                }
            }
            EventContent::Notification(ntype) => self.handle_notification_event(*ntype, task),
            EventContent::Custom { .. } => {
                if let Some(handler) = self.get_event_handler(&event.content) {
                    self.invoke_user_handler(handler, event, task)
                } else {
                    Ok(EventProcessOutcome::Continue)
                }
            }
        }
    }

    /// Handle process control events
    fn handle_process_control_event(
        &self,
        ptype: ProcessControlType,
        task: &crate::task::Task,
    ) -> Result<EventProcessOutcome, &'static str> {
        match ptype {
            // As POSIX does for SIGTERM and SIGQUIT, a registered handler
            // receives these, so a program can pass them on or clean up.
            // Kill cannot be caught.
            ProcessControlType::Terminate | ProcessControlType::Quit
                if self
                    .get_event_handler(&EventContent::ProcessControl(ptype))
                    .is_some() =>
            {
                let handler = self
                    .get_event_handler(&EventContent::ProcessControl(ptype))
                    .unwrap();
                self.invoke_user_handler(
                    handler,
                    Event::direct_process_control(
                        task.get_id() as u32,
                        ptype,
                        EventPriority::High,
                        true,
                    ),
                    task,
                )
            }
            ProcessControlType::Terminate | ProcessControlType::Kill | ProcessControlType::Quit => {
                // Exit the task with appropriate status
                let exit_code = match ptype {
                    ProcessControlType::Kill => 128 + 9,       // SIGKILL-like
                    ProcessControlType::Terminate => 128 + 15, // SIGTERM-like
                    ProcessControlType::Quit => 128 + 3,       // SIGQUIT-like
                    _ => 1,
                };
                task.mark_signal_termination((exit_code - 128) as u8);
                Ok(EventProcessOutcome::Exited(exit_code))
            }
            ProcessControlType::Stop
            | ProcessControlType::TerminalStop
            | ProcessControlType::TerminalInput
            | ProcessControlType::TerminalOutput => {
                let event_queue = task.event_queue.lock();
                if event_queue.has_pending_continue() {
                    drop(event_queue);
                    Ok(EventProcessOutcome::Continue)
                } else {
                    task.mark_stopped(ptype.stop_signal().unwrap_or(19));
                    task.set_state(crate::task::TaskState::Blocked(
                        crate::task::BlockedType::Interruptible,
                    ));
                    crate::sched::scheduler::mark_blocked(task.get_id());
                    crate::sched::scheduler::remove_from_ready_queues(task.get_id());
                    drop(event_queue);
                    crate::task::wake_task_waiters(task.get_id());
                    if let Some(parent_id) = task.get_parent_id() {
                        crate::task::wake_parent_waiters(parent_id);
                    }
                    Ok(EventProcessOutcome::NeedReschedule)
                }
            }
            ProcessControlType::Continue => {
                task.clear_stopped();
                let current_state = task.get_state();
                if matches!(current_state, crate::task::TaskState::Blocked(_)) {
                    task.set_state(crate::task::TaskState::Ready);
                    crate::sched::scheduler::unmark_blocked(task.get_id());
                    crate::sched::scheduler::push_ready_task(
                        crate::arch::get_cpu().get_cpuid(),
                        task.get_id(),
                    );
                }
                Ok(EventProcessOutcome::Continue)
            }
            ProcessControlType::Interrupt => {
                // Call handler if registered, otherwise default action
                if let Some(handler) = self.get_event_handler(&EventContent::ProcessControl(ptype))
                {
                    self.invoke_user_handler(
                        handler,
                        Event::direct_process_control(
                            task.get_id() as u32,
                            ptype,
                            EventPriority::High,
                            true,
                        ),
                        task,
                    )
                } else {
                    // Default: terminate with SIGINT-like exit code
                    task.mark_signal_termination(2);
                    Ok(EventProcessOutcome::Exited(128 + 2))
                }
            }
            _ => {
                // Other control types: call handler if registered
                if let Some(handler) = self.get_event_handler(&EventContent::ProcessControl(ptype))
                {
                    self.invoke_user_handler(
                        handler,
                        Event::direct_process_control(
                            task.get_id() as u32,
                            ptype,
                            EventPriority::Normal,
                            false,
                        ),
                        task,
                    )
                } else {
                    Ok(EventProcessOutcome::Continue)
                }
            }
        }
    }

    /// Handle notification events
    fn handle_notification_event(
        &self,
        ntype: crate::ipc::event::NotificationType,
        task: &crate::task::Task,
    ) -> Result<EventProcessOutcome, &'static str> {
        // Check if there's a handler registered
        if let Some(handler) = self.get_event_handler(&EventContent::Notification(ntype)) {
            self.invoke_user_handler(
                handler,
                Event::notification_to_task(task.get_id() as u32, ntype),
                task,
            )
        } else {
            // Default handling for specific notifications
            match ntype {
                crate::ipc::event::NotificationType::TaskCompleted => {
                    // Wake up parent if waiting
                    if let Some(parent_id) = task.get_parent_id() {
                        crate::task::wake_task_waiters(task.get_id());
                        crate::task::wake_parent_waiters(parent_id);
                    }
                }
                _ => {}
            }
            Ok(EventProcessOutcome::Continue)
        }
    }

    /// Invoke a user-space event handler
    ///
    /// Saves the interrupted context in a [`SignalFrame`] on the user stack,
    /// below the red zone and an `EventInfo`, and makes the trapframe enter the
    /// handler as if the restorer had called it. The restorer then invokes
    /// `event_return` with the stack pointer at the frame.
    ///
    /// # Arguments passed to handler
    /// - rdi: pointer to EventInfo
    /// - rsi: event subtype
    /// - rdx: pointer to the saved registers on the stack
    fn invoke_user_handler(
        &self,
        handler: EventHandlerEntry,
        event: Event,
        task: &crate::task::Task,
    ) -> Result<EventProcessOutcome, &'static str> {
        let restorer = handler
            .restorer
            .ok_or("Event handler has no return function")?;
        let trapframe = task.get_trapframe();

        let (content_type, subtype) = match &event.content {
            EventContent::ProcessControl(ptype) => {
                let sub = match ptype {
                    ProcessControlType::Terminate => 0,
                    ProcessControlType::Kill => 1,
                    ProcessControlType::Stop => 2,
                    ProcessControlType::Continue => 3,
                    ProcessControlType::Interrupt => 4,
                    ProcessControlType::Quit => 5,
                    ProcessControlType::Hangup => 6,
                    ProcessControlType::ChildExit => 7,
                    ProcessControlType::PipeBroken => 8,
                    ProcessControlType::Alarm => 9,
                    ProcessControlType::IoReady => 10,
                    ProcessControlType::TerminalStop => 11,
                    ProcessControlType::TerminalInput => 12,
                    ProcessControlType::TerminalOutput => 13,
                    ProcessControlType::WindowChange => 14,
                    ProcessControlType::User(id) => 256 + *id as usize,
                };
                (0usize, sub)
            }
            EventContent::Message { .. } => (1usize, 0usize),
            EventContent::Notification(ntype) => (2usize, *ntype as usize),
            EventContent::Custom { event_id, .. } => (3usize, *event_id as usize),
        };

        let event_info_addr = trapframe
            .rsp
            .checked_sub(RED_ZONE_SIZE + EVENT_INFO_SIZE)
            .ok_or("Insufficient address space for event frame")?
            & !0xf;
        let frame_base = event_info_addr
            .checked_sub(SIGNAL_FRAME_SIZE)
            .ok_or("Insufficient address space for event frame")?;
        let return_slot = frame_base
            .checked_sub(size_of::<usize>())
            .ok_or("Insufficient address space for event frame")?;

        // The task is running, so the registers hold its state.
        let mut fpu = FpuContext::new();
        fpu.save();
        let frame = SignalFrame {
            subtype,
            content_type,
            regs: trapframe.regs,
            rip: trapframe.rip,
            rflags: trapframe.rflags,
            rsp: trapframe.rsp,
            fpu: *fpu.as_bytes(),
        };
        // SAFETY: the structure consists of integers without padding between
        // them, as the constants above check.
        let bytes: [u8; SIGNAL_FRAME_SIZE] = unsafe { core::mem::transmute(frame) };
        copy_to_user(task, frame_base, &bytes).map_err(|_| "Failed to write signal frame")?;
        copy_to_user(task, return_slot, &restorer.to_ne_bytes())
            .map_err(|_| "Failed to write signal frame")?;
        write_event_info(task, event_info_addr, content_type, subtype)?;

        trapframe.rip = handler.handler;
        trapframe.rsp = return_slot;
        // Functions start with the direction flag clear.
        trapframe.rflags &= !RFLAGS_DF;
        trapframe.regs.rdi = event_info_addr;
        trapframe.regs.rsi = subtype;
        trapframe.regs.rdx = frame_base + SIGNAL_CONTEXT_OFFSET;

        Ok(EventProcessOutcome::UserHandlerArmed)
    }

    /// Restore the context saved by `invoke_user_handler` (syscall 643 — event_return).
    ///
    /// The frame is user-writable. The return to user mode takes only the
    /// arithmetic flags from it and checks the program counter.
    pub fn event_return(
        trapframe: &mut crate::arch::Trapframe,
        task: &crate::task::Task,
    ) -> Result<(), &'static str> {
        let mut bytes = [0u8; SIGNAL_FRAME_SIZE];
        copy_from_user(task, trapframe.rsp, &mut bytes)
            .map_err(|_| "Failed to read signal frame")?;
        // SAFETY: every bit pattern is a valid value of these integers.
        let frame: SignalFrame = unsafe { core::mem::transmute(bytes) };

        FpuContext::from_untrusted(frame.fpu).restore();
        trapframe.regs = frame.regs;
        trapframe.rip = frame.rip;
        trapframe.rflags = frame.rflags;
        trapframe.rsp = frame.rsp;
        Ok(())
    }

    /// Process any pending events (called when mask changes)
    pub fn process_pending_events(
        &mut self,
        task: &crate::task::Task,
    ) -> Result<EventProcessOutcome, &'static str> {
        // We must not drop events that are still blocked; they should remain pending
        // until the event mask allows them to be delivered.
        let pending_events = core::mem::take(&mut self.pending_events);
        let mut pending_iter = pending_events.into_iter();

        while let Some(event) = pending_iter.next() {
            if self.event_mask.is_blocked(&event.content) {
                self.pending_events.push(event);
                continue;
            }

            let outcome = self.process_event(event, task)?;
            match outcome {
                EventProcessOutcome::Continue | EventProcessOutcome::Pending => {}
                EventProcessOutcome::UserHandlerArmed
                | EventProcessOutcome::NeedReschedule
                | EventProcessOutcome::Exited(_) => {
                    self.pending_events.extend(pending_iter);
                    return Ok(outcome);
                }
            }
        }

        Ok(EventProcessOutcome::Continue)
    }
}

/// Get the discriminant value for an EventContent variant
fn content_type_discriminant(content: &EventContent) -> u8 {
    match content {
        EventContent::ProcessControl(_) => 0,
        EventContent::Message { .. } => 1,
        EventContent::Notification(_) => 2,
        EventContent::Custom { .. } => 3,
    }
}

/// Write the user-visible EventInfo structure for a Scarlet event handler.
fn write_event_info(
    task: &crate::task::Task,
    event_info_addr: usize,
    content_type: usize,
    subtype: usize,
) -> Result<(), &'static str> {
    let mut event_info = [0u8; EVENT_INFO_SIZE];
    event_info[0..8].copy_from_slice(&(content_type as u8 as u64).to_ne_bytes());
    for i in 0..4 {
        let value = if i == 0 { subtype as u64 } else { 0 };
        let offset = 8 + i * 8;
        event_info[offset..offset + 8].copy_from_slice(&value.to_ne_bytes());
    }

    if copy_to_user(&task, event_info_addr, &event_info).is_err() {
        return Err("Failed to write event info");
    }

    Ok(())
}

impl AbiModule for ScarletAbi {
    fn name() -> &'static str {
        "scarlet"
    }

    fn get_name(&self) -> alloc::string::String {
        Self::name().to_string()
    }

    fn clone_boxed(&self) -> Box<dyn AbiModule + Send + Sync> {
        Box::new(self.clone()) // ScarletAbi is Copy, so we can dereference and copy
    }

    fn handle_syscall(&mut self, trapframe: &mut Trapframe) -> Result<usize, &'static str> {
        if let Some(result) =
            super::fault::handle_syscall(self, trapframe, trapframe.get_syscall_number())
        {
            return Ok(result);
        }
        syscall_handler(trapframe)
    }

    fn can_execute_binary(
        &self,
        file_object: &crate::object::KernelObject,
        file_path: &str,
        current_abi: Option<&(dyn crate::abi::AbiModule + Send + Sync)>,
    ) -> Option<u8> {
        // Stage 1: Basic format validation
        let magic_score = match file_object.as_file() {
            Some(file_obj) => {
                // Check ELF magic bytes (0x7F, 'E', 'L', 'F')
                let mut magic_buffer = [0u8; 4];
                file_obj.seek(SeekFrom::Start(0)).ok(); // Reset to start
                match file_obj.read(&mut magic_buffer) {
                    Ok(bytes_read) if bytes_read >= 4 => {
                        if magic_buffer == [0x7F, b'E', b'L', b'F'] {
                            30 // Basic ELF format compatibility
                        } else {
                            return None; // Not an ELF file, cannot execute
                        }
                    }
                    _ => return None, // Read failed, cannot determine
                }
            }
            None => return None, // Not a file object
        };

        let mut confidence = magic_score;

        // Stage 2: ELF header checks
        if let Some(file_obj) = file_object.as_file() {
            // Check ELF header for Scarlet-specific OSABI (83)
            let mut osabi_buffer = [0u8; 1];
            file_obj.seek(SeekFrom::Start(7)).ok(); // OSABI is at
            match file_obj.read(&mut osabi_buffer) {
                Ok(bytes_read) if bytes_read == 1 => {
                    if osabi_buffer[0] == 83 {
                        // Scarlet OSABI
                        confidence += 70; // Strong indicator for Scarlet ABI
                    }
                }
                _ => return None, // Read failed, cannot determine
            }
        } else {
            return None; // Not a file object
        }

        // Stage 3: File path hints
        if file_path.ends_with(".elf") || file_path.contains("scarlet") {
            confidence += 15; // Scarlet-specific path indicators
        }

        // Stage 4: ABI inheritance bonus - high priority for same ABI
        if let Some(abi) = current_abi {
            if abi.get_name() == self.get_name() {
                confidence += 40; // Strong inheritance bonus for Scarlet Native
            }
        }

        Some(confidence.min(100))
    }

    fn get_runtime_config(
        &self,
        file_object: &crate::object::KernelObject,
        file_path: &str,
    ) -> Option<crate::abi::RuntimeConfig> {
        // Example: Delegate WebAssembly binaries to a Scarlet-native Wasm runtime
        // This demonstrates how to configure runtime delegation

        // Check for Wasm magic bytes (0x00 0x61 0x73 0x6D) or .wasm extension
        let is_wasm = if let Some(file_obj) = file_object.as_file() {
            let mut magic_buffer = [0u8; 4];
            // Save current position to restore later
            let original_pos = file_obj.seek(SeekFrom::Current(0)).ok();

            // Check magic bytes
            let has_wasm_magic = if file_obj.seek(SeekFrom::Start(0)).is_ok() {
                match file_obj.read(&mut magic_buffer) {
                    Ok(bytes_read) if bytes_read >= 4 => {
                        magic_buffer == [0x00, 0x61, 0x73, 0x6D] // Wasm magic "\0asm"
                    }
                    _ => false,
                }
            } else {
                false
            };

            // Restore original file position
            if let Some(pos) = original_pos {
                let _ = file_obj.seek(SeekFrom::Start(pos));
            }

            has_wasm_magic
        } else {
            false
        } || file_path.ends_with(".wasm");

        if is_wasm {
            // Delegate to Scarlet-native Wasm runtime
            Some(crate::abi::RuntimeConfig {
                runtime_path: "/bin/wasm-runtime".to_string(),
                runtime_abi: None, // Auto-detect (will be Scarlet native)
                runtime_args: alloc::vec!["--wasm".to_string()],
            })
        } else {
            // Not a Wasm binary, execute directly (or return None for unknown formats)
            None
        }
    }

    fn execute_binary(
        &self,
        file_object: &crate::object::KernelObject,
        argv: &[&str],
        envp: &[&str],
        task: &crate::task::Task,
        trapframe: &mut Trapframe,
    ) -> Result<(), &'static str> {
        // Get file object from KernelObject::File
        match file_object.as_file() {
            Some(file_obj) => {
                task.text_size.store(0, Ordering::SeqCst);
                task.data_size.store(0, Ordering::SeqCst);
                task.stack_size.store(0, Ordering::SeqCst);
                task.brk
                    .store(usize::MAX, core::sync::atomic::Ordering::SeqCst);

                // Create Scarlet-specific loading strategy
                let strategy = LoadStrategy {
                    choose_base_address: |target, needs_relocation| match (target, needs_relocation)
                    {
                        (LoadTarget::MainProgram, false) => 0, // ET_EXEC: absolute
                        (LoadTarget::MainProgram, true) => 0x10000, // ET_DYN: PIE
                        (LoadTarget::Interpreter, _) => 0x40000000, // Dynamic linker
                        (LoadTarget::SharedLib, _) => 0x50000000, // Shared libraries
                    },
                    resolve_interpreter: |requested| {
                        // Scarlet ABI: use interpreter as specified in ELF
                        requested.map(|s| s.to_string())
                    },
                };

                // Load and analyze the ELF file with Scarlet strategy
                match analyze_and_load_mapped_elf(
                    file_obj,
                    file_object.as_memory_mappable_arc(),
                    task,
                    &strategy,
                ) {
                    Ok(elf_result) => {
                        if elf_result.tls.is_some() {
                            return Err("Executables with ELF TLS are not supported yet");
                        }

                        // Set the name from argv[0] or use default
                        *task.name.write() = argv
                            .get(0)
                            .map_or("Unnamed Task".to_string(), |s| s.to_string());

                        // Clear old page table entries without flushing the TLB.
                        // New mappings are installed immediately after; one TLB
                        // shootdown is issued once all mappings are in place.
                        let mut root_page_table =
                            vm::get_root_pagetable(task.vm_manager.get_asid()).unwrap();
                        root_page_table.unmap_all_no_flush();
                        drop(root_page_table);

                        // Setup the new memory environment
                        vm::setup_trampoline_for_user(&task.vm_manager);
                        let stack_pointer = setup_user_stack(task)?.1;

                        task.set_entry_point(
                            usize::try_from(elf_result.entry_point)
                                .map_err(|_| "ELF entry exceeds native address width")?,
                        );

                        // Reset task's registers for clean start
                        task.vcpu.lock().reset_iregs();
                        task.vcpu.lock().set_tls_pointer(0);
                        task.vcpu.lock().reset_fpu();
                        task.vcpu.lock().set_sp(stack_pointer);

                        // Setup argv/envp on stack following Unix conventions
                        let (adjusted_sp, argv_ptr) = setup_native_exec_stack(
                            task,
                            file_object,
                            argv,
                            envp,
                            stack_pointer,
                            &elf_result,
                        )?;
                        task.vcpu.lock().set_sp(adjusted_sp);

                        // The entry point is a function of argc and argv.
                        task.vcpu.lock().iregs.set_arg(0, argv.len());
                        task.vcpu.lock().iregs.set_arg(1, argv_ptr);

                        // Publish all deferred page-table changes with one TLB
                        // shootdown before switching to the new context.
                        crate::arch::vm::flush_all_tlb(task.vm_manager.get_asid());

                        // Switch to the new task
                        task.vcpu.lock().switch(trapframe);
                        Ok(())
                    }
                    Err(e) => {
                        // Log error details
                        crate::println!("ELF loading failed: {}", e.message);
                        Err("Failed to load ELF binary")
                    }
                }
            }
            None => Err("Invalid file object type for binary execution"),
        }
    }

    fn choose_load_address(
        &self,
        elf_type: u16,
        target: crate::task::elf_loader::LoadTarget,
    ) -> Option<u64> {
        use crate::task::elf_loader::{ET_DYN, LoadTarget};

        // Scarlet Native ABI uses standard Linux-style memory layout
        if elf_type == ET_DYN {
            match target {
                LoadTarget::MainProgram => {
                    // PIE main program: low memory area, avoiding null pointer region
                    Some(0x10000) // 64KB base
                }
                LoadTarget::Interpreter => {
                    // Dynamic linker: high memory area to avoid conflicts with main program
                    Some(0x40000000) // 1GB base
                }
                LoadTarget::SharedLib => {
                    // Shared libraries: medium memory area
                    Some(0x50000000) // 1.25GB base
                }
            }
        } else {
            None // Use kernel default for ET_EXEC and other types
        }
    }

    fn on_task_exit(&mut self, task: &crate::task::Task) {
        // Delegate to the implementation method
        self.on_task_exit(task);
    }

    fn set_tls_pointer(&mut self, ptr: usize) {
        self.tls_pointer = Some(ptr);
    }

    fn get_tls_pointer(&self) -> Option<usize> {
        self.tls_pointer
    }

    fn set_clear_child_tid(&mut self, ptr: usize) {
        self.clear_child_tid_ptr = Some(ptr);
    }

    fn handle_event(
        &mut self,
        event: crate::ipc::Event,
        _target_task_id: usize,
    ) -> Result<EventProcessOutcome, &'static str> {
        // Get the current task to process the event
        if let Some(task) = crate::task::mytask() {
            self.handle_incoming_event(event, &task)
        } else {
            Err("No current task to handle event")
        }
    }

    fn as_any(&self) -> &dyn core::any::Any {
        self
    }

    fn as_any_mut(&mut self) -> &mut dyn core::any::Any {
        self
    }
}

fn register_scarlet_abi() {
    register_abi!(ScarletAbi);
}

late_initcall!(register_scarlet_abi);
