//! The system calls, and the only definition of their numbers and symbols.

use super::{
    ZirconAbi, arch,
    channel::{self, Channel, Message},
    event::{Event, EventPair},
    futex,
    object::{Base, Handle, Object, Signals, rights, signal},
    port::{self, Observer, Port},
    process::{Context, Process, Registers, Thread},
    status::{Result, Status},
    stream::{DebugLog, Stream},
    timer::Timer,
    vmar::{Request, Vmar},
    vmo::{self, Vmo},
};
use crate::{
    arch::Trapframe,
    environment::PAGE_SIZE,
    library::std::usercopy::{copy_from_user, copy_to_user},
    sched::scheduler,
    sync::{WaitResult, Waker},
    task::{CloneFlags, CloneFlagsDef, ExitStatusPolicy, Task},
    timer::{TimerPrecision, get_time_ns},
};
use alloc::{sync::Arc, vec, vec::Vec};
use core::{
    fmt::Write,
    sync::atomic::{AtomicBool, Ordering},
};

/// A system call: the value that goes out, or the status of a failure.
pub(super) type Handler = fn(&mut Call) -> Result<usize>;

/// Every system call that does something. A call's number is its index here;
/// the vDSO exports it under this name and under the name with `_` in front.
pub(super) const SYSCALLS: &[(&str, Handler)] = &[
    ("zx_process_exit", process_exit),
    ("zx_debug_write", debug_write),
    ("zx_channel_create", channel_create),
    ("zx_channel_read", channel_read),
    ("zx_channel_read_etc", channel_read_etc),
    ("zx_channel_write", channel_write),
    ("zx_channel_write_etc", channel_write_etc),
    ("zx_handle_check_valid", handle_check_valid),
    ("zx_handle_close", handle_close),
    ("zx_handle_close_many", handle_close_many),
    ("zx_handle_duplicate", handle_duplicate),
    ("zx_handle_replace", handle_replace),
    ("zx_object_get_info", object_get_info),
    ("zx_object_get_property", object_get_property),
    ("zx_object_set_property", object_set_property),
    ("zx_object_signal", object_signal),
    ("zx_object_wait_one", object_wait_one),
    ("zx_vmo_create", vmo_create),
    ("zx_vmo_create_child", vmo_create_child),
    ("zx_vmo_get_size", vmo_get_size),
    ("zx_vmo_get_stream_size", vmo_get_stream_size),
    ("zx_vmo_op_range", vmo_op_range),
    ("zx_vmo_read", vmo_read),
    ("zx_vmo_replace_as_executable", vmo_replace_as_executable),
    ("zx_vmo_set_size", vmo_set_size),
    ("zx_vmo_set_stream_size", vmo_set_stream_size),
    ("zx_vmo_write", vmo_write),
    ("zx_vmar_allocate", vmar_allocate),
    ("zx_vmar_destroy", vmar_destroy),
    ("zx_vmar_map", vmar_map),
    ("zx_vmar_op_range", vmar_op_range),
    ("zx_vmar_protect", vmar_protect),
    ("zx_vmar_unmap", vmar_unmap),
    ("zx_socket_read", socket_read),
    ("zx_socket_write", socket_write),
    ("zx_debuglog_create", debuglog_create),
    ("zx_debuglog_write", debuglog_write),
    ("zx_clock_get_boot", clock_get_boot),
    ("zx_clock_get_monotonic", clock_get_monotonic),
    ("zx_deadline_after", deadline_after),
    ("zx_nanosleep", nanosleep),
    ("zx_ticks_get", ticks_get),
    ("zx_ticks_get_boot", ticks_get_boot),
    ("zx_ticks_per_second", ticks_per_second),
    ("zx_cprng_draw", cprng_draw),
    (
        "zx_system_get_dcache_line_size",
        system_get_dcache_line_size,
    ),
    ("zx_system_get_features", system_get_features),
    ("zx_system_get_num_cpus", system_get_num_cpus),
    ("zx_system_get_page_size", system_get_page_size),
    ("zx_system_get_physmem", system_get_physmem),
    ("zx_object_signal_peer", object_signal_peer),
    ("zx_object_wait_many", object_wait_many),
    ("zx_event_create", event_create),
    ("zx_eventpair_create", eventpair_create),
    ("zx_futex_get_owner", futex_get_owner),
    ("zx_futex_requeue", futex_requeue),
    ("zx_futex_requeue_single_owner", futex_requeue_single_owner),
    ("zx_futex_wait", futex_wait),
    ("zx_futex_wake", futex_wake),
    (
        "zx_futex_wake_handle_close_thread_exit",
        futex_wake_handle_close_thread_exit,
    ),
    ("zx_futex_wake_single_owner", futex_wake_single_owner),
    ("zx_thread_create", thread_create),
    ("zx_thread_exit", thread_exit),
    ("zx_thread_legacy_yield", thread_legacy_yield),
    ("zx_thread_start", thread_start),
    ("zx_thread_start_regs", thread_start_regs),
    (
        "zx_vmar_unmap_handle_close_thread_exit",
        vmar_unmap_handle_close_thread_exit,
    ),
    ("zx_channel_call", channel_call),
    ("zx_channel_call_etc", channel_call_etc),
    ("zx_object_wait_async", object_wait_async),
    ("zx_port_cancel_key", port_cancel_key),
    ("zx_port_create", port_create),
    ("zx_port_queue", port_queue),
    ("zx_port_wait", port_wait),
    ("zx_timer_cancel", timer_cancel),
    ("zx_timer_create", timer_create),
    ("zx_timer_set", timer_set),
];

/// The rest of what Zircon's vDSO exports. The dynamic linker needs all symbols
/// that a library refers to, whether they are called or not. They are numbered
/// after [`SYSCALLS`] and return `ZX_ERR_NOT_SUPPORTED`.
pub(super) const UNIMPLEMENTED: &[&str] = &[
    "zx_bti_create",
    "zx_bti_pin",
    "zx_bti_release_quarantine",
    "zx_cache_flush",
    "zx_clock_create",
    "zx_clock_get_details",
    "zx_clock_get_details_mapped",
    "zx_clock_read",
    "zx_clock_read_mapped",
    "zx_clock_update",
    "zx_counter_add",
    "zx_counter_create",
    "zx_counter_read",
    "zx_counter_write",
    "zx_cprng_add_entropy",
    "zx_debug_read",
    "zx_debug_resume",
    "zx_debug_send_command",
    "zx_debug_suspend",
    "zx_debuglog_read",
    "zx_exception_get_process",
    "zx_exception_get_string",
    "zx_exception_get_thread",
    "zx_fifo_create",
    "zx_fifo_read",
    "zx_fifo_write",
    "zx_futex_swap",
    "zx_guest_create",
    "zx_guest_set_trap",
    "zx_interrupt_ack",
    "zx_interrupt_bind",
    "zx_interrupt_create",
    "zx_interrupt_destroy",
    "zx_interrupt_trigger",
    "zx_interrupt_wait",
    "zx_iob_allocate_id",
    "zx_iob_create",
    "zx_iob_create_shared_region",
    "zx_iob_writev",
    "zx_iommu_create",
    "zx_iommu_resume",
    "zx_iommu_suspend",
    "zx_ioports_release",
    "zx_ioports_request",
    "zx_job_create",
    "zx_job_set_critical",
    "zx_job_set_policy",
    "zx_job_suspend",
    "zx_ktrace_control",
    "zx_ktrace_read",
    "zx_membarrier_sync_process_data",
    "zx_membarrier_sync_process_insn",
    "zx_msi_allocate",
    "zx_msi_create",
    "zx_object_get_child",
    "zx_object_set_profile",
    "zx_pager_create",
    "zx_pager_create_vmo",
    "zx_pager_detach_vmo",
    "zx_pager_op_range",
    "zx_pager_query_dirty_ranges",
    "zx_pager_query_vmo_stats",
    "zx_pager_supply_pages",
    "zx_pmt_unpin",
    "zx_process_create",
    "zx_process_create_shared",
    "zx_process_read_memory",
    "zx_process_start",
    "zx_process_write_memory",
    "zx_profile_create",
    "zx_resource_create",
    "zx_restricted_bind_state",
    "zx_restricted_enter",
    "zx_restricted_kick",
    "zx_restricted_unbind_state",
    "zx_sampler_create",
    "zx_sampler_read",
    "zx_sampler_start",
    "zx_sampler_stop",
    "zx_smc_call",
    "zx_socket_create",
    "zx_socket_set_disposition",
    "zx_status_get_string",
    "zx_stream_create",
    "zx_stream_readv",
    "zx_stream_readv_at",
    "zx_stream_seek",
    "zx_stream_writev",
    "zx_stream_writev_at",
    "zx_syscall_next_1",
    "zx_syscall_test_0",
    "zx_syscall_test_1",
    "zx_syscall_test_2",
    "zx_syscall_test_3",
    "zx_syscall_test_4",
    "zx_syscall_test_5",
    "zx_syscall_test_6",
    "zx_syscall_test_7",
    "zx_syscall_test_8",
    "zx_syscall_test_handle_create",
    "zx_syscall_test_rust_0",
    "zx_syscall_test_rust_1",
    "zx_syscall_test_rust_2",
    "zx_syscall_test_rust_3",
    "zx_syscall_test_rust_4",
    "zx_syscall_test_rust_5",
    "zx_syscall_test_rust_6",
    "zx_syscall_test_rust_7",
    "zx_syscall_test_rust_8",
    "zx_syscall_test_rust_handle",
    "zx_syscall_test_rust_inoutptr",
    "zx_syscall_test_rust_inptr",
    "zx_syscall_test_rust_outptr",
    "zx_syscall_test_rust_wrapper",
    "zx_syscall_test_widening_signed_narrow",
    "zx_syscall_test_widening_signed_wide",
    "zx_syscall_test_widening_unsigned_narrow",
    "zx_syscall_test_widening_unsigned_wide",
    "zx_syscall_test_wrapper",
    "zx_system_get_event",
    "zx_system_get_performance_info",
    "zx_system_get_version_string",
    "zx_system_powerctl",
    "zx_system_set_performance_info",
    "zx_system_suspend_enter",
    "zx_system_watch_memory_stall",
    "zx_task_create_exception_channel",
    "zx_task_kill",
    "zx_task_suspend",
    "zx_thread_raise_exception",
    "zx_thread_read_state",
    "zx_thread_set_rseq",
    "zx_thread_write_state",
    "zx_vcpu_create",
    "zx_vcpu_enter",
    "zx_vcpu_interrupt",
    "zx_vcpu_kick",
    "zx_vcpu_read_state",
    "zx_vcpu_write_state",
    "zx_vmar_map_clock",
    "zx_vmar_map_iob",
    "zx_vmo_create_contiguous",
    "zx_vmo_create_physical",
    "zx_vmo_set_cache_policy",
    "zx_vmo_transfer_data",
];

/// The number of system calls.
pub(super) const COUNT: usize = SYSCALLS.len() + UNIMPLEMENTED.len();

/// Make the call numbered `number`, which has to be less than [`COUNT`].
pub(super) fn dispatch(number: usize, call: &mut Call) -> Result<usize> {
    match SYSCALLS.get(number) {
        Some((_, handler)) => handler(call),
        None => {
            crate::println!(
                "zircon: {} called {}, which is missing",
                call.task.name.read(),
                UNIMPLEMENTED[number - SYSCALLS.len()]
            );
            Err(Status::NotSupported)
        }
    }
}

/// A system call being made.
pub(super) struct Call<'a> {
    pub task: &'a Task,
    pub process: &'a Context,
    pub frame: &'a mut Trapframe,
    pub arguments: [usize; 8],
}

impl Call<'_> {
    fn read(&self, address: usize, buffer: &mut [u8]) -> Result<()> {
        copy_from_user(self.task, address, buffer).map_err(|_| Status::InvalidArgs)
    }

    /// `length` bytes at `address`. The caller limits `length`.
    fn read_vec(&self, address: usize, length: usize) -> Result<Vec<u8>> {
        let mut bytes = vec![0; length];
        self.read(address, &mut bytes)?;
        Ok(bytes)
    }

    fn write(&self, address: usize, bytes: &[u8]) -> Result<()> {
        copy_to_user(self.task, address, bytes).map_err(|_| Status::InvalidArgs)
    }

    /// Write an output that the program can leave out with a null pointer.
    fn write_optional(&self, address: usize, bytes: &[u8]) -> Result<()> {
        if address == 0 {
            return Ok(());
        }
        self.write(address, bytes)
    }

    /// Give the process `handle`, and write its value to `address`.
    fn give(&self, address: usize, handle: Handle) -> Result<()> {
        let value = self.process.handles.insert(handle)?;
        self.write(address, &value.to_le_bytes())
            .inspect_err(|_| drop(self.process.handles.remove(value)))
    }

    fn object<T: TryFrom<Object, Error = Status>>(
        &self,
        value: usize,
        rights: u32,
    ) -> Result<(T, u32)> {
        self.process.handles.object(value as u32, rights)
    }

    /// Block until `ready` or until `deadline`, a time of the monotonic clock.
    /// Can return early. `ready` runs while the task already counts as asleep, so
    /// it must not sleep: no user memory and no mutex.
    fn block(
        &mut self,
        waker: Arc<Waker>,
        deadline: i64,
        ready: impl FnOnce() -> bool,
    ) -> Result<()> {
        const INFINITE: i64 = i64::MAX;
        let id = self.task.get_id();
        let result = if deadline == INFINITE {
            waker.wait_result_until_owned(id, self.frame, ready)
        } else {
            let left = deadline.saturating_sub(now()).max(0) as u64;
            waker.wait_with_timeout_result_until_owned(id, self.frame, left, ready)
        };
        match result {
            WaitResult::Woken => Ok(()),
            WaitResult::TimedOut => Err(Status::TimedOut),
            WaitResult::Interrupted => Err(Status::Restart),
        }
    }
}

/// The monotonic clock.
fn now() -> i64 {
    get_time_ns() as i64
}

fn process_exit(call: &mut Call) -> Result<usize> {
    // Scarlet keeps 32 bits of an exit status.
    call.task
        .request_deferred_exit_group(call.arguments[0] as i32);
    Ok(0)
}

// Consoles.

fn debug_write(call: &mut Call) -> Result<usize> {
    let [mut address, mut left, ..] = call.arguments;
    let mut buffer = [0u8; 256];
    // Bytes at the start of `buffer` that begin a character still incomplete.
    let mut held = 0;
    while left != 0 {
        let count = left.min(buffer.len() - held);
        call.read(address, &mut buffer[held..held + count])?;
        (address, left) = (address + count, left - count);
        let filled = held + count;
        let ready = if left == 0 {
            filled
        } else {
            complete_text(&buffer[..filled])
        };
        crate::print!("{}", Text(&buffer[..ready]));
        buffer.copy_within(ready..filled, 0);
        held = filled - ready;
    }
    Ok(0)
}

/// How much of `bytes` to print before more follow: all but a character cut
/// off at the end.
fn complete_text(bytes: &[u8]) -> usize {
    match bytes.utf8_chunks().last() {
        Some(last)
            if core::str::from_utf8(last.invalid())
                .is_err_and(|error| error.error_len().is_none()) =>
        {
            bytes.len() - last.invalid().len()
        }
        _ => bytes.len(),
    }
}

/// Bytes from a program, with whatever is not UTF-8 replaced.
struct Text<'a>(&'a [u8]);

impl core::fmt::Display for Text<'_> {
    fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        for chunk in self.0.utf8_chunks() {
            formatter.write_str(chunk.valid())?;
            if !chunk.invalid().is_empty() {
                formatter.write_char(char::REPLACEMENT_CHARACTER)?;
            }
        }
        Ok(())
    }
}

fn debuglog_create(call: &mut Call) -> Result<usize> {
    let [_resource, _options, out, ..] = call.arguments;
    let log = DebugLog {
        base: Base::new(signal::WRITABLE),
    };
    call.give(
        out,
        Handle::new(Object::DebugLog(Arc::new(log)), rights::LOG),
    )?;
    Ok(0)
}

fn debuglog_write(call: &mut Call) -> Result<usize> {
    /// `ZX_LOG_RECORD_DATA_MAX`
    const MAX: usize = 216;
    let [handle, options, buffer, length, ..] = call.arguments;
    if options != 0 {
        return Err(Status::InvalidArgs);
    }
    call.object::<Arc<DebugLog>>(handle, rights::WRITE)?;
    // A record is a line, however it ends.
    let record = call.read_vec(buffer, length.min(MAX))?;
    let line = record.strip_suffix(b"\n").unwrap_or(&record);
    crate::println!("{}", Text(line));
    Ok(0)
}

fn socket_read(call: &mut Call) -> Result<usize> {
    let [handle, options, buffer, length, actual, ..] = call.arguments;
    if options != 0 {
        return Err(Status::NotSupported);
    }
    let (stream, _) = call.object::<Arc<Stream>>(handle, rights::READ)?;
    let mut bytes = vec![0; length.min(64 * 1024)];
    let count = stream.read(&mut bytes)?;
    call.write(buffer, &bytes[..count])?;
    call.write_optional(actual, &count.to_le_bytes())?;
    Ok(0)
}

fn socket_write(call: &mut Call) -> Result<usize> {
    let [handle, options, buffer, length, actual, ..] = call.arguments;
    if options != 0 {
        return Err(Status::NotSupported);
    }
    let (stream, _) = call.object::<Arc<Stream>>(handle, rights::WRITE)?;
    let bytes = call.read_vec(buffer, length.min(64 * 1024))?;
    let count = stream.write(&bytes)?;
    call.write_optional(actual, &count.to_le_bytes())?;
    Ok(0)
}

// Channels.

fn channel_create(call: &mut Call) -> Result<usize> {
    let [options, first, second, ..] = call.arguments;
    if options != 0 {
        return Err(Status::InvalidArgs);
    }
    let ends = Channel::pair();
    call.give(first, Handle::new(Object::Channel(ends.0), rights::CHANNEL))?;
    call.give(
        second,
        Handle::new(Object::Channel(ends.1), rights::CHANNEL),
    )?;
    Ok(0)
}

fn channel_read(call: &mut Call) -> Result<usize> {
    read_message(call, handle_value)
}

fn channel_read_etc(call: &mut Call) -> Result<usize> {
    read_message(call, handle_info)
}

/// What a program gets to know of a handle that it receives, with its value.
type Describe = fn(&Handle, u32) -> Vec<u8>;

fn handle_value(_: &Handle, value: u32) -> Vec<u8> {
    value.to_le_bytes().to_vec()
}

/// `zx_handle_info_t`
fn handle_info(handle: &Handle, value: u32) -> Vec<u8> {
    [value, handle.object.kind(), handle.rights, 0]
        .into_iter()
        .flat_map(u32::to_le_bytes)
        .collect()
}

fn read_message(call: &mut Call, describe: Describe) -> Result<usize> {
    const MAY_DISCARD: usize = 1;
    let [
        handle,
        options,
        bytes,
        handles,
        max_bytes,
        max_handles,
        actual_bytes,
        actual_handles,
    ] = call.arguments;
    if options & !MAY_DISCARD != 0 {
        return Err(Status::NotSupported);
    }
    let (channel, _) = call.object::<Arc<Channel>>(handle, rights::READ)?;
    let mut actual = None;
    let message = channel.read(options & MAY_DISCARD != 0, |bytes, handles| {
        actual = Some((bytes as u32, handles as u32));
        bytes <= max_bytes as u32 as usize && handles <= max_handles as u32 as usize
    });
    if let Some((bytes, handles)) = actual {
        call.write_optional(actual_bytes, &bytes.to_le_bytes())?;
        call.write_optional(actual_handles, &handles.to_le_bytes())?;
    }
    receive(call, message?, bytes, handles, describe)
}

/// Give the process `message`: its bytes to `bytes`, its handles to `handles`.
fn receive(
    call: &Call,
    message: Message,
    bytes: usize,
    handles: usize,
    describe: Describe,
) -> Result<usize> {
    call.write(bytes, &message.bytes)?;
    let mut at = handles;
    for handle in message.handles {
        let value = call.process.handles.insert(handle.clone())?;
        let info = describe(&handle, value);
        call.write(at, &info)?;
        at += info.len();
    }
    Ok(0)
}

fn channel_write(call: &mut Call) -> Result<usize> {
    write_message(call, take_values)
}

fn channel_write_etc(call: &mut Call) -> Result<usize> {
    write_message(call, take_dispositions)
}

/// Takes a number of handles for a message out of the process, where an array
/// at an address says which. They leave it whatever happens next.
type Take = fn(&Call, usize, usize) -> Result<Vec<Handle>>;

fn take_values(call: &Call, address: usize, count: usize) -> Result<Vec<Handle>> {
    let handles: Vec<_> = call
        .read_vec(address, count * 4)?
        .chunks_exact(4)
        .map(|value| take(call, word(value, 0)))
        .collect();
    handles
        .into_iter()
        .map(|handle| {
            handle.and_then(|handle| {
                if handle.rights & rights::TRANSFER == 0 {
                    return Err(Status::AccessDenied);
                }
                Ok(handle)
            })
        })
        .collect()
}

fn take_dispositions(call: &Call, address: usize, count: usize) -> Result<Vec<Handle>> {
    /// The size of a `zx_handle_disposition_t`, and where its result is.
    const SIZE: usize = 20;
    const RESULT: usize = 16;
    let dispositions = call.read_vec(address, count * SIZE)?;
    let handles: Vec<_> = dispositions
        .chunks_exact(SIZE)
        .map(|entry| {
            let [operation, value, kind, rights] = core::array::from_fn(|index| word(entry, index));
            let handle = match operation {
                0 => take(call, value)?,
                1 => {
                    let handle = call.process.handles.get(value)?;
                    if handle.rights & rights::DUPLICATE == 0 {
                        return Err(Status::AccessDenied);
                    }
                    handle
                }
                _ => return Err(Status::InvalidArgs),
            };
            if handle.rights & rights::TRANSFER == 0 {
                return Err(Status::AccessDenied);
            }
            if kind != 0 && kind != handle.object.kind() {
                return Err(Status::WrongType);
            }
            handle.restrict(rights)
        })
        .collect();
    for (index, handle) in handles.iter().enumerate() {
        let result = handle.as_ref().err().map_or(0, |status| *status as i32);
        if result != 0 {
            call.write(address + index * SIZE + RESULT, &result.to_le_bytes())?;
        }
    }
    handles.into_iter().collect()
}

fn word(bytes: &[u8], index: usize) -> u32 {
    let mut word = [0; 4];
    word.copy_from_slice(&bytes[index * 4..][..4]);
    u32::from_le_bytes(word)
}

fn long(bytes: &[u8], index: usize) -> usize {
    word(bytes, index * 2) as usize | (word(bytes, index * 2 + 1) as usize) << 32
}

fn take(call: &Call, value: u32) -> Result<Handle> {
    call.process.handles.remove(value)
}

fn write_message(call: &mut Call, take: Take) -> Result<usize> {
    let [handle, options, bytes, length, handles, count, ..] = call.arguments;
    let [length, count] = [length, count].map(|count| count as u32 as usize);
    let message = compose(call, options, (bytes, length), (handles, count), take)?;
    let (channel, _) = call.object::<Arc<Channel>>(handle, rights::WRITE)?;
    check_carries(&channel, &message)?;
    channel.write(message)?;
    Ok(0)
}

/// Make a message of what the program names by address and length.
fn compose(
    call: &Call,
    options: usize,
    (bytes, length): (usize, usize),
    (handles, count): (usize, usize),
    take: Take,
) -> Result<Message> {
    const USE_IOVEC: usize = 2;
    /// `ZX_CHANNEL_MAX_MSG_IOVECS`
    const MAX_VECTORS: usize = 8192;
    if count > channel::MAX_HANDLES {
        return Err(Status::OutOfRange);
    }
    let handles = if count == 0 {
        Vec::new()
    } else {
        take(call, handles, count)?
    };
    if options & !USE_IOVEC != 0 {
        return Err(Status::InvalidArgs);
    }
    let bytes = if options & USE_IOVEC == 0 {
        if length > channel::MAX_BYTES {
            return Err(Status::OutOfRange);
        }
        call.read_vec(bytes, length)?
    } else {
        if length > MAX_VECTORS {
            return Err(Status::OutOfRange);
        }
        let mut message = Vec::new();
        // `zx_channel_iovec_t`
        for vector in call.read_vec(bytes, length * 16)?.chunks_exact(16) {
            let size = word(vector, 2) as usize;
            if word(vector, 3) != 0 {
                return Err(Status::InvalidArgs);
            }
            if message.len() + size > channel::MAX_BYTES {
                return Err(Status::OutOfRange);
            }
            message.extend(call.read_vec(long(vector, 0), size)?);
        }
        message
    };
    Ok(Message { bytes, handles })
}

/// A channel cannot carry its own end.
fn check_carries(channel: &Channel, message: &Message) -> Result<()> {
    let mut handles = message.handles.iter();
    if handles.any(|handle| handle.object.base().koid == channel.base.koid) {
        return Err(Status::NotSupported);
    }
    Ok(())
}

fn channel_call(call: &mut Call) -> Result<usize> {
    call_channel(call, take_values, handle_value)
}

fn channel_call_etc(call: &mut Call) -> Result<usize> {
    call_channel(call, take_dispositions, handle_info)
}

fn call_channel(call: &mut Call, take: Take, describe: Describe) -> Result<usize> {
    /// The size of a `zx_channel_call_args_t`.
    const SIZE: usize = 48;
    let [
        handle,
        options,
        deadline,
        arguments,
        actual_bytes,
        actual_handles,
        ..,
    ] = call.arguments;
    let arguments = call.read_vec(arguments, SIZE)?;
    let [send_bytes, send_handles, bytes, handles] =
        core::array::from_fn(|index| long(&arguments, index));
    let [length, count, max_bytes, max_handles] =
        core::array::from_fn(|index| word(&arguments, 8 + index) as usize);
    let (channel, _) = call.object::<Arc<Channel>>(handle, rights::READ | rights::WRITE)?;
    let caller = call.task.get_id();
    // A call that was interrupted comes here again. It is sent already.
    if channel.answered(caller).is_none() {
        let message = compose(
            call,
            options,
            (send_bytes, length),
            (send_handles, count),
            take,
        )?;
        check_carries(&channel, &message)?;
        channel.call(caller, message)?;
    }
    let mut result = Ok(());
    while let Some(answered) = channel.answered(caller) {
        let signals = channel.base.signals.clone();
        let over =
            move || answered.load(Ordering::Acquire) || signals.get() & signal::PEER_CLOSED != 0;
        if over() || result.is_err() {
            break;
        }
        result = call.block(channel.base.signals.waker(), deadline as i64, over);
        if result == Err(Status::Restart) {
            return Err(Status::Restart);
        }
    }
    let Some(answer) = channel.answer(caller) else {
        return Err(result.err().unwrap_or(Status::PeerClosed));
    };
    let sizes = [answer.bytes.len(), answer.handles.len()];
    for (address, size) in [actual_bytes, actual_handles].into_iter().zip(sizes) {
        call.write_optional(address, &(size as u32).to_le_bytes())?;
    }
    if sizes[0] > max_bytes || sizes[1] > max_handles {
        return Err(Status::BufferTooSmall);
    }
    receive(call, answer, bytes, handles, describe)
}

// Handles and what all objects have.

fn handle_check_valid(call: &mut Call) -> Result<usize> {
    call.process.handles.get(call.arguments[0] as u32)?;
    Ok(0)
}

fn handle_close(call: &mut Call) -> Result<usize> {
    close(call, call.arguments[0])?;
    Ok(0)
}

/// Close a handle, which can be the invalid one.
fn close(call: &Call, handle: usize) -> Result<()> {
    if handle as u32 != 0 {
        take(call, handle as u32)?;
    }
    Ok(())
}

fn handle_close_many(call: &mut Call) -> Result<usize> {
    let [mut address, count, ..] = call.arguments;
    let mut result = Ok(0);
    for _ in 0..count {
        let mut value = [0; 4];
        call.read(address, &mut value)?;
        let value = u32::from_le_bytes(value);
        if value != 0 && take(call, value).is_err() {
            result = Err(Status::BadHandle);
        }
        address += 4;
    }
    result
}

fn handle_duplicate(call: &mut Call) -> Result<usize> {
    let [handle, rights, out, ..] = call.arguments;
    let handle = call.process.handles.get(handle as u32)?;
    if handle.rights & rights::DUPLICATE == 0 {
        return Err(Status::AccessDenied);
    }
    call.give(out, handle.restrict(rights as u32)?)?;
    Ok(0)
}

fn handle_replace(call: &mut Call) -> Result<usize> {
    let [handle, rights, out, ..] = call.arguments;
    // The old handle is gone even if the call fails.
    let handle = take(call, handle as u32)?;
    call.give(out, handle.restrict(rights as u32)?)?;
    Ok(0)
}

fn object_get_info(call: &mut Call) -> Result<usize> {
    const HANDLE_VALID: u32 = 1;
    const HANDLE_BASIC: u32 = 2;
    const VMAR: u32 = 7;
    const SOCKET: u32 = 22;
    let [handle, topic, buffer, size, actual, available] = call.arguments[..6] else {
        return Err(Status::InvalidArgs);
    };
    let handle = call.process.handles.get(handle as u32)?;
    let need = |rights: u32| {
        if handle.rights & rights != rights {
            return Err(Status::AccessDenied);
        }
        Ok(())
    };
    let record: Vec<u8> = match topic as u32 {
        HANDLE_VALID => return Ok(0),
        HANDLE_BASIC => {
            let words = [handle.rights, handle.object.kind()];
            let mut record = handle.object.base().koid.to_le_bytes().to_vec();
            record.extend(words.into_iter().flat_map(u32::to_le_bytes));
            record.extend(handle.object.related_koid().to_le_bytes());
            record.extend([0; 8]);
            record
        }
        VMAR => {
            let region: Arc<Vmar> = handle.object.clone().try_into()?;
            need(rights::INSPECT)?;
            [region.start, region.size]
                .into_iter()
                .flat_map(usize::to_le_bytes)
                .collect()
        }
        SOCKET => {
            let _: Arc<Stream> = handle.object.clone().try_into()?;
            need(rights::INSPECT)?;
            // Options, then for either direction what fits and what is in.
            const FITS: usize = 256 * 1024;
            [0, FITS, 0, 0, FITS, 0]
                .into_iter()
                .flat_map(usize::to_le_bytes)
                .collect()
        }
        topic => {
            crate::println!("zircon: unknown zx_object_get_info topic {:#x}", topic);
            return Err(Status::NotSupported);
        }
    };
    let fits = size >= record.len();
    if fits {
        call.write(buffer, &record)?;
    }
    call.write_optional(actual, &usize::from(fits).to_le_bytes())?;
    call.write_optional(available, &1usize.to_le_bytes())?;
    if !fits {
        return Err(Status::BufferTooSmall);
    }
    Ok(0)
}

/// `ZX_PROP_*`
mod property {
    pub const NAME: u32 = 3;
    pub const PROCESS_DEBUG_ADDRESS: u32 = 5;
    pub const PROCESS_VDSO: u32 = 6;
    pub const PROCESS_BREAK_ON_LOAD: u32 = 7;
}

fn object_get_property(call: &mut Call) -> Result<usize> {
    let [handle, property, buffer, size, ..] = call.arguments;
    let handle = call.process.handles.get(handle as u32)?;
    if handle.rights & rights::GET_PROPERTY == 0 {
        return Err(Status::AccessDenied);
    }
    let process = || Arc::<Process>::try_from(handle.object.clone());
    let value = match property as u32 {
        property::NAME => {
            if size < Base::NAME {
                return Err(Status::BufferTooSmall);
            }
            return call.write(buffer, &handle.object.base().name()).map(|()| 0);
        }
        property::PROCESS_DEBUG_ADDRESS => process()?.debug_address.load(Ordering::Relaxed),
        property::PROCESS_VDSO => process()?.vdso,
        property::PROCESS_BREAK_ON_LOAD => process().map(|_| 0)?,
        _ => return Err(Status::NotSupported),
    };
    if size < 8 {
        return Err(Status::BufferTooSmall);
    }
    call.write(buffer, &value.to_le_bytes())?;
    Ok(0)
}

fn object_set_property(call: &mut Call) -> Result<usize> {
    let [handle, property, buffer, size, ..] = call.arguments;
    let handle = call.process.handles.get(handle as u32)?;
    if handle.rights & rights::SET_PROPERTY == 0 {
        return Err(Status::AccessDenied);
    }
    match property as u32 {
        property::NAME => {
            let name = call.read_vec(buffer, size.min(Base::NAME))?;
            handle.object.base().set_name(&name);
        }
        property::PROCESS_DEBUG_ADDRESS => {
            let process: Arc<Process> = handle.object.try_into()?;
            if size < 8 {
                return Err(Status::BufferTooSmall);
            }
            let address = long(&call.read_vec(buffer, 8)?, 0);
            process.debug_address.store(address, Ordering::Relaxed);
        }
        _ => return Err(Status::NotSupported),
    }
    Ok(0)
}

fn object_signal(call: &mut Call) -> Result<usize> {
    let [handle, clear, set, ..] = call.arguments.map(|argument| argument as u32);
    let handle = call.process.handles.get(handle)?;
    if handle.rights & rights::SIGNAL == 0 {
        return Err(Status::AccessDenied);
    }
    if (clear | set) & !settable(&handle.object) != 0 {
        return Err(Status::InvalidArgs);
    }
    handle.object.base().signals.update(clear, set);
    Ok(0)
}

fn object_signal_peer(call: &mut Call) -> Result<usize> {
    let [handle, clear, set, ..] = call.arguments.map(|argument| argument as u32);
    let handle = call.process.handles.get(handle)?;
    if handle.rights & rights::SIGNAL_PEER == 0 {
        return Err(Status::AccessDenied);
    }
    if (clear | set) & !settable(&handle.object) != 0 {
        return Err(Status::InvalidArgs);
    }
    let peer = match handle.object {
        Object::Channel(channel) => channel.peer().map(Object::Channel),
        Object::EventPair(event) => event.peer().map(Object::EventPair),
        _ => return Err(Status::NotSupported),
    };
    let peer = peer.ok_or(Status::PeerClosed)?;
    peer.base().signals.update(clear, set);
    Ok(0)
}

/// The signals of `object` that programs can change.
fn settable(object: &Object) -> u32 {
    match object {
        Object::Event(_) | Object::EventPair(_) => signal::USER | signal::SIGNALED,
        _ => signal::USER,
    }
}

fn object_wait_one(call: &mut Call) -> Result<usize> {
    let [handle, wanted, deadline, observed, ..] = call.arguments;
    let wanted = wanted as u32;
    let mut known: Option<Arc<Signals>> = None;
    loop {
        // Look the object up again each time: a wait on a handle that is closed
        // meanwhile ends, and nothing is held while the task is blocked.
        let object = call.process.handles.get(handle as u32);
        let object = match object {
            Err(_) if known.is_some() => return Err(Status::Canceled),
            object => object?,
        };
        if object.rights & rights::WAIT == 0 {
            return Err(Status::AccessDenied);
        }
        let signals = object.object.base().signals.clone();
        drop(object);
        let asserted = signals.get();
        let result = if asserted & wanted != 0 {
            Ok(0)
        } else {
            known = Some(signals.clone());
            match call.block(signals.waker(), deadline as i64, move || {
                signals.get() & wanted != 0
            }) {
                Ok(()) => continue,
                Err(Status::Restart) => return Err(Status::Restart),
                Err(status) => Err(status),
            }
        };
        let asserted = known.map_or(asserted, |signals| signals.get());
        call.write_optional(observed, &asserted.to_le_bytes())?;
        return result;
    }
}

fn object_wait_many(call: &mut Call) -> Result<usize> {
    /// `ZX_WAIT_MANY_MAX_ITEMS`
    const MAX: usize = 64;
    /// The size of a `zx_wait_item_t`: handle, what to wait for, what is.
    const SIZE: usize = 12;
    let [items, count, deadline, ..] = call.arguments;
    if count > MAX {
        return Err(Status::OutOfRange);
    }
    let bytes = call.read_vec(items, count * SIZE)?;
    let mut objects = Vec::new();
    for item in bytes.chunks_exact(SIZE) {
        let handle = call.process.handles.get(word(item, 0))?;
        if handle.rights & rights::WAIT == 0 {
            return Err(Status::AccessDenied);
        }
        objects.push((handle.object.base().signals.clone(), word(item, 1)));
    }
    let waker = Arc::new(Waker::new_interruptible("zircon_wait_many"));
    let registrations: Vec<_> = objects
        .iter()
        .map(|(signals, _)| signals.waker().subscribe_readiness(&waker))
        .collect();
    let ready = || {
        objects
            .iter()
            .any(|(signals, wanted)| signals.get() & wanted != 0)
    };
    let mut result = Ok(0);
    while !ready() {
        match call.block(waker.clone(), deadline as i64, ready) {
            Ok(()) => {}
            Err(Status::Restart) => return Err(Status::Restart),
            Err(status) => {
                result = Err(status);
                break;
            }
        }
    }
    drop(registrations);
    for (index, (signals, _)) in objects.iter().enumerate() {
        call.write(items + index * SIZE + 8, &signals.get().to_le_bytes())?;
    }
    result
}

fn event_create(call: &mut Call) -> Result<usize> {
    let [options, out, ..] = call.arguments;
    if options != 0 {
        return Err(Status::InvalidArgs);
    }
    let event = Object::Event(Arc::new(Event { base: Base::new(0) }));
    call.give(out, Handle::new(event, rights::EVENT))?;
    Ok(0)
}

fn eventpair_create(call: &mut Call) -> Result<usize> {
    let [options, first, second, ..] = call.arguments;
    if options != 0 {
        return Err(Status::InvalidArgs);
    }
    let ends = EventPair::pair();
    for (out, end) in [(first, ends.0), (second, ends.1)] {
        call.give(out, Handle::new(Object::EventPair(end), rights::EVENT_PAIR))?;
    }
    Ok(0)
}

// Ports and timers.

fn port_create(call: &mut Call) -> Result<usize> {
    let [options, out, ..] = call.arguments;
    // The one option there is binds interrupts to the port.
    if options != 0 {
        return Err(Status::InvalidArgs);
    }
    let port = Object::Port(Arc::new(Port::new()));
    call.give(out, Handle::new(port, rights::PORT))?;
    Ok(0)
}

fn port_queue(call: &mut Call) -> Result<usize> {
    let [port, address, ..] = call.arguments;
    let (port, _) = call.object::<Arc<Port>>(port, rights::WRITE)?;
    let mut packet = [0; size_of::<port::Packet>()];
    call.read(address, &mut packet)?;
    if word(&packet, 2) != port::USER {
        return Err(Status::InvalidArgs);
    }
    port.queue(packet)?;
    Ok(0)
}

fn port_wait(call: &mut Call) -> Result<usize> {
    let [port, deadline, out, ..] = call.arguments;
    let (port, _) = call.object::<Arc<Port>>(port, rights::READ)?;
    loop {
        if let Some(packet) = port.take() {
            call.write_optional(out, &packet)?;
            return Ok(0);
        }
        let (waker, port) = (port.waker.clone(), port.clone());
        call.block(waker, deadline as i64, move || port.is_pending())?;
    }
}

fn port_cancel_key(call: &mut Call) -> Result<usize> {
    let [port, options, key, ..] = call.arguments;
    if options != 0 {
        return Err(Status::InvalidArgs);
    }
    let (port, _) = call.object::<Arc<Port>>(port, rights::WRITE)?;
    port.cancel(key as u64)?;
    Ok(0)
}

fn object_wait_async(call: &mut Call) -> Result<usize> {
    const TIMESTAMP: u32 = 1;
    const EDGE: u32 = 2;
    /// The boot clock is the monotonic clock here.
    const BOOT_TIMESTAMP: u32 = 4;
    let [value, port, key, wanted, options, ..] = call.arguments;
    let options = options as u32;
    let timestamp = options & (TIMESTAMP | BOOT_TIMESTAMP);
    if options & !(TIMESTAMP | EDGE | BOOT_TIMESTAMP) != 0 || timestamp.count_ones() > 1 {
        return Err(Status::InvalidArgs);
    }
    let (port, _) = call.object::<Arc<Port>>(port, rights::WRITE)?;
    let handle = call.process.handles.get(value as u32)?;
    if handle.rights & rights::WAIT == 0 {
        return Err(Status::AccessDenied);
    }
    let observer = Arc::new(Observer {
        port: Arc::downgrade(&port),
        key: key as u64,
        wanted: wanted as u32,
        edge: options & EDGE != 0,
        timestamp: timestamp != 0,
        handle: (call.process.handles.id, value as u32),
        over: AtomicBool::new(false),
    });
    port.expect(&observer);
    handle.object.base().signals.observe(observer.clone());
    // Another thread can have closed the handle before the object knew.
    if call.process.handles.get(value as u32).is_err() {
        observer.cancel();
    }
    Ok(0)
}

fn timer_create(call: &mut Call) -> Result<usize> {
    /// `ZX_TIMER_SLACK_LATE` and `ZX_CLOCK_BOOT`, the highest there are. The
    /// boot clock is the monotonic clock here.
    const LATE: usize = 2;
    const BOOT: usize = 1;
    let [options, clock, out, ..] = call.arguments;
    if options as u32 as usize > LATE || clock as u32 as usize > BOOT {
        return Err(Status::InvalidArgs);
    }
    let timer = Object::Timer(Arc::new(Timer::new()));
    call.give(out, Handle::new(timer, rights::TIMER))?;
    Ok(0)
}

fn timer_set(call: &mut Call) -> Result<usize> {
    let [timer, deadline, slack, ..] = call.arguments;
    let (timer, _) = call.object::<Arc<Timer>>(timer, rights::WRITE)?;
    let slack = u64::try_from(slack as i64).map_err(|_| Status::OutOfRange)?;
    // As much of the slack as the kernel can use, and always after the deadline.
    let precision = [TimerPrecision::Coarse, TimerPrecision::Normal]
        .into_iter()
        .find(|precision| precision.slack_ns() <= slack)
        .unwrap_or(TimerPrecision::Exact);
    timer.set(deadline as i64, precision);
    Ok(0)
}

fn timer_cancel(call: &mut Call) -> Result<usize> {
    let (timer, _) = call.object::<Arc<Timer>>(call.arguments[0], rights::WRITE)?;
    timer.cancel();
    Ok(0)
}

// Threads.

fn thread_create(call: &mut Call) -> Result<usize> {
    let [process, name, length, options, out, ..] = call.arguments;
    let (process, _) = call.object::<Arc<Process>>(process, rights::MANAGE_THREAD)?;
    if options != 0 {
        return Err(Status::InvalidArgs);
    }
    if !Arc::ptr_eq(&process, &call.process.object) {
        return Err(Status::NotSupported);
    }
    let thread = Thread {
        base: Base::new(0),
        started: AtomicBool::new(false),
    };
    thread
        .base
        .set_name(&call.read_vec(name, length.min(Base::NAME))?);
    call.give(
        out,
        Handle::new(Object::Thread(Arc::new(thread)), rights::THREAD),
    )?;
    Ok(0)
}

fn thread_start(call: &mut Call) -> Result<usize> {
    let [handle, entry, stack, first, second, ..] = call.arguments;
    let registers = Registers {
        entry,
        stack,
        arguments: [first, second],
        tls: 0,
        abi: 0,
    };
    start_thread(call, handle, &registers)
}

fn thread_start_regs(call: &mut Call) -> Result<usize> {
    let [handle, entry, stack, first, second, tls, abi, _] = call.arguments;
    let registers = Registers {
        entry,
        stack,
        arguments: [first, second],
        tls,
        abi,
    };
    start_thread(call, handle, &registers)
}

fn start_thread(call: &mut Call, handle: usize, registers: &Registers) -> Result<usize> {
    let (thread, _) = call.object::<Arc<Thread>>(handle, rights::MANAGE_THREAD)?;
    if thread.started.swap(true, Ordering::AcqRel) {
        return Err(Status::BadState);
    }
    let parent = call.task;
    parent.vcpu.lock().store(call.frame);
    let mut flags = CloneFlags::new();
    for flag in [
        CloneFlagsDef::Vm,
        CloneFlagsDef::Fs,
        CloneFlagsDef::Files,
        CloneFlagsDef::Thread,
    ] {
        flags.set(flag);
    }
    let child = parent.clone_task(flags).map_err(|_| {
        thread.started.store(false, Ordering::Release);
        Status::NoResources
    })?;
    let name = thread.base.name();
    let name = name.split(|&byte| byte == 0).next().unwrap_or(&[]);
    *child.name.write() = alloc::string::String::from_utf8_lossy(name).into_owned();
    // Programs wait for the thread object, never for the task.
    child.set_exit_status_policy(ExitStatusPolicy::Discard);
    arch::set_registers(&mut child.vcpu.lock(), registers);
    thread.base.signals.update(0, signal::THREAD_RUNNING);
    // SAFETY: the scheduler does not know the task yet.
    if let Some(abi) = unsafe { child.default_abi.get_mut() }
        .as_mut()
        .and_then(|abi| abi.as_any_mut().downcast_mut::<ZirconAbi>())
    {
        abi.become_thread(thread.clone());
    }
    let cpu = scheduler::select_cpu_for_task(&child);
    let id = scheduler::try_register_task(child).map_err(|_| {
        thread
            .base
            .signals
            .update(signal::THREAD_RUNNING, signal::TERMINATED);
        Status::NoResources
    })?;
    if let Some(child) = scheduler::get_task_by_id(id) {
        let _ = parent.adopt_registered_child(&child);
    }
    scheduler::enqueue_task(id, cpu);
    Ok(0)
}

fn thread_exit(call: &mut Call) -> Result<usize> {
    call.task.request_deferred_exit(0);
    Ok(0)
}

fn thread_legacy_yield(call: &mut Call) -> Result<usize> {
    // The least that lets the scheduler run something else.
    let waker = Arc::new(Waker::new_interruptible("zircon_yield"));
    match call.block(waker, now() + 1, || false) {
        Ok(()) | Err(Status::TimedOut) => Ok(0),
        Err(status) => Err(status),
    }
}

fn vmar_unmap_handle_close_thread_exit(call: &mut Call) -> Result<usize> {
    vmar_unmap(call)?;
    close(call, call.arguments[3])?;
    thread_exit(call)
}

// Futexes.

fn futex_wait(call: &mut Call) -> Result<usize> {
    let [address, expected, owner, deadline, ..] = call.arguments;
    owner_exists(call, owner)?;
    let waiting = call.process.futexes.wait(address)?;
    if futex::load(call.task, address)? != expected as u32 {
        return Err(Status::BadState);
    }
    // The check just before sleeping must not touch the program's memory,
    // which can sleep itself.
    call.block(waiting.waker(), deadline as i64, || waiting.is_over())?;
    Ok(0)
}

/// Futexes have owners only to lend them the waiter's priority, which Scarlet
/// does not do.
fn owner_exists(call: &Call, owner: usize) -> Result<()> {
    if owner as u32 != 0 {
        call.object::<Arc<Thread>>(owner, 0)?;
    }
    Ok(())
}

fn futex_wake(call: &mut Call) -> Result<usize> {
    let [address, count, ..] = call.arguments;
    call.process.futexes.wake(address, count as u32)?;
    Ok(0)
}

fn futex_wake_single_owner(call: &mut Call) -> Result<usize> {
    call.process.futexes.wake(call.arguments[0], 1)?;
    Ok(0)
}

fn futex_requeue(call: &mut Call) -> Result<usize> {
    let [address, wake, expected, target, requeue, owner, ..] = call.arguments;
    requeue_waiters(call, address, wake, expected, target, requeue, owner)
}

fn futex_requeue_single_owner(call: &mut Call) -> Result<usize> {
    let [address, expected, target, requeue, owner, ..] = call.arguments;
    requeue_waiters(call, address, 1, expected, target, requeue, owner)
}

/// Wake those that should move to `target` too. They find its value changed or
/// wait for it themselves, as after any early return of `zx_futex_wait`.
fn requeue_waiters(
    call: &mut Call,
    address: usize,
    wake: usize,
    expected: usize,
    target: usize,
    requeue: usize,
    owner: usize,
) -> Result<usize> {
    owner_exists(call, owner)?;
    if address == target || !target.is_multiple_of(4) {
        return Err(Status::InvalidArgs);
    }
    if futex::load(call.task, address)? != expected as u32 {
        return Err(Status::BadState);
    }
    let count = (wake as u32).saturating_add(requeue as u32);
    call.process.futexes.wake(address, count)?;
    Ok(0)
}

fn futex_get_owner(call: &mut Call) -> Result<usize> {
    let [address, out, ..] = call.arguments;
    futex::load(call.task, address)?;
    call.write(out, &0u64.to_le_bytes())?;
    Ok(0)
}

fn futex_wake_handle_close_thread_exit(call: &mut Call) -> Result<usize> {
    let [address, count, value, handle, ..] = call.arguments;
    // The call does not return, so that mistakes have no way out.
    if futex::store(call.task, address, value as u32).is_ok() {
        let _ = call.process.futexes.wake(address, count as u32);
    }
    let _ = close(call, handle);
    thread_exit(call)
}

// VMOs.

fn vmo_create(call: &mut Call) -> Result<usize> {
    const RESIZABLE: u32 = 1 << 1;
    const DISCARDABLE: u32 = 1 << 2;
    const UNBOUNDED: u32 = 1 << 4;
    let [size, options, out, ..] = call.arguments;
    let options = options as u32;
    if options & !(RESIZABLE | DISCARDABLE | UNBOUNDED) != 0 {
        return Err(Status::InvalidArgs);
    }
    let resizable = options & RESIZABLE != 0;
    let size = if options & UNBOUNDED != 0 {
        vmo::MAX_SIZE
    } else {
        size
    };
    let vmo = Vmo::new(size, resizable)?;
    call.give(
        out,
        Handle::new(Object::Vmo(vmo), rights::VMO | resize(resizable)),
    )?;
    Ok(0)
}

fn resize(resizable: bool) -> u32 {
    if resizable { rights::RESIZE } else { 0 }
}

fn vmo_create_child(call: &mut Call) -> Result<usize> {
    const SNAPSHOT: u32 = 1 << 0;
    const RESIZABLE: u32 = 1 << 2;
    const SNAPSHOT_AT_LEAST_ON_WRITE: u32 = 1 << 4;
    const NO_WRITE: u32 = 1 << 5;
    const SNAPSHOT_MODIFIED: u32 = 1 << 7;
    let [handle, options, offset, size, out, ..] = call.arguments;
    let options = options as u32;
    let (parent, inherited) = call.object::<Arc<Vmo>>(handle, rights::DUPLICATE | rights::READ)?;
    let resizable = options & RESIZABLE != 0;
    let child = match options & !(RESIZABLE | NO_WRITE) {
        SNAPSHOT | SNAPSHOT_MODIFIED => parent.snapshot(offset, size, resizable)?,
        SNAPSHOT_AT_LEAST_ON_WRITE => parent.snapshot_on_write(offset, size, resizable)?,
        // Slices and references would share pages with the parent.
        _ => return Err(Status::NotSupported),
    };
    child.base.set_name(&parent.base.name());
    let rights = (inherited | rights::PROPERTY) & !rights::RESIZE | resize(resizable);
    let rights = if options & NO_WRITE != 0 {
        rights & !rights::WRITE
    } else {
        rights & !rights::EXECUTE | rights::WRITE
    };
    call.give(out, Handle::new(Object::Vmo(child), rights))?;
    Ok(0)
}

fn vmo_get_size(call: &mut Call) -> Result<usize> {
    let [handle, out, ..] = call.arguments;
    let (vmo, _) = call.object::<Arc<Vmo>>(handle, 0)?;
    call.write(out, &vmo.size().to_le_bytes())?;
    Ok(0)
}

fn vmo_set_size(call: &mut Call) -> Result<usize> {
    let [handle, size, ..] = call.arguments;
    let (vmo, _) = call.object::<Arc<Vmo>>(handle, rights::WRITE | rights::RESIZE)?;
    vmo.set_size(size)?;
    Ok(0)
}

fn vmo_get_stream_size(call: &mut Call) -> Result<usize> {
    let [handle, out, ..] = call.arguments;
    let (vmo, _) = call.object::<Arc<Vmo>>(handle, 0)?;
    call.write(out, &vmo.stream_size().to_le_bytes())?;
    Ok(0)
}

fn vmo_set_stream_size(call: &mut Call) -> Result<usize> {
    let [handle, size, ..] = call.arguments;
    let (vmo, _) = call.object::<Arc<Vmo>>(handle, rights::WRITE)?;
    vmo.set_stream_size(size)?;
    Ok(0)
}

fn vmo_read(call: &mut Call) -> Result<usize> {
    let [handle, address, offset, length, ..] = call.arguments;
    let (vmo, _) = call.object::<Arc<Vmo>>(handle, rights::READ)?;
    if !vmo.contains(offset, length) {
        return Err(Status::OutOfRange);
    }
    let mut buffer = vec![0; PAGE_SIZE];
    for done in (0..length).step_by(PAGE_SIZE) {
        let part = &mut buffer[..PAGE_SIZE.min(length - done)];
        vmo.read(offset + done, part)?;
        call.write(address.wrapping_add(done), part)?;
    }
    Ok(0)
}

fn vmo_write(call: &mut Call) -> Result<usize> {
    let [handle, address, offset, length, ..] = call.arguments;
    let (vmo, _) = call.object::<Arc<Vmo>>(handle, rights::WRITE)?;
    if !vmo.contains(offset, length) {
        return Err(Status::OutOfRange);
    }
    let mut buffer = vec![0; PAGE_SIZE];
    for done in (0..length).step_by(PAGE_SIZE) {
        let part = &mut buffer[..PAGE_SIZE.min(length - done)];
        call.read(address.wrapping_add(done), part)?;
        vmo.write(offset + done, part)?;
    }
    Ok(0)
}

fn vmo_op_range(call: &mut Call) -> Result<usize> {
    const DECOMMIT: u32 = 2;
    const ZERO: u32 = 10;
    let [handle, operation, offset, length, ..] = call.arguments;
    let operation = operation as u32;
    let zero = matches!(operation, DECOMMIT | ZERO);
    let (vmo, _) = call.object::<Arc<Vmo>>(handle, if zero { rights::WRITE } else { 0 })?;
    if !vmo.contains(offset, length) {
        return Err(Status::OutOfRange);
    }
    match operation {
        DECOMMIT | ZERO => vmo.zero(offset, length)?,
        // Hints about pages and caches, which are coherent here.
        1 | 3 | 4 | 6..=9 | 11..=14 => {}
        _ => return Err(Status::InvalidArgs),
    }
    Ok(0)
}

fn vmo_replace_as_executable(call: &mut Call) -> Result<usize> {
    let [handle, _resource, out, ..] = call.arguments;
    // Zircon asks for a resource, or for a policy that this ABI does not have.
    call.object::<Arc<Vmo>>(handle, 0)?;
    let mut handle = take(call, handle as u32)?;
    handle.rights |= rights::EXECUTE;
    call.give(out, handle)?;
    Ok(0)
}

// VMARs.

fn vmar_allocate(call: &mut Call) -> Result<usize> {
    let [handle, options, offset, size, out, address, ..] = call.arguments;
    let (parent, inherited) = call.object::<Arc<Vmar>>(handle, 0)?;
    let region = parent.allocate(options as u32, offset, size)?;
    let start = region.start;
    call.give(out, Handle::new(Object::Vmar(region), inherited))?;
    call.write_optional(address, &start.to_le_bytes())?;
    Ok(0)
}

fn vmar_destroy(call: &mut Call) -> Result<usize> {
    let (region, _) = call.object::<Arc<Vmar>>(call.arguments[0], rights::OP_CHILDREN)?;
    region.destroy(&call.task.vm_manager)?;
    Ok(0)
}

fn vmar_map(call: &mut Call) -> Result<usize> {
    let [handle, options, offset, vmo, vmo_offset, length, out, ..] = call.arguments;
    let (region, _) = call.object::<Arc<Vmar>>(handle, 0)?;
    let (vmo, rights) = call.object::<Arc<Vmo>>(vmo, rights::MAP)?;
    let address = region.map(
        &call.task.vm_manager,
        Request {
            options: options as u32,
            offset,
            vmo: &vmo,
            rights,
            vmo_offset,
            length,
            fixed: false,
        },
    )?;
    call.write(out, &address.to_le_bytes())?;
    Ok(0)
}

fn vmar_protect(call: &mut Call) -> Result<usize> {
    let [handle, options, address, length, ..] = call.arguments;
    let (region, _) = call.object::<Arc<Vmar>>(handle, 0)?;
    region.protect(&call.task.vm_manager, options as u32, address, length)?;
    Ok(0)
}

fn vmar_unmap(call: &mut Call) -> Result<usize> {
    let [handle, address, length, ..] = call.arguments;
    let (region, _) = call.object::<Arc<Vmar>>(handle, 0)?;
    region.unmap(&call.task.vm_manager, address, length)?;
    Ok(0)
}

fn vmar_op_range(call: &mut Call) -> Result<usize> {
    let [handle, operation, ..] = call.arguments;
    call.object::<Arc<Vmar>>(handle, 0)?;
    match operation as u32 {
        // Commit, map what is there, prefetch, and hints: pages come when they
        // are touched.
        1 | 5 | 12..=14 => Ok(0),
        _ => Err(Status::NotSupported),
    }
}

// Time.

fn clock_get_monotonic(_: &mut Call) -> Result<usize> {
    Ok(now() as usize)
}

fn clock_get_boot(_: &mut Call) -> Result<usize> {
    Ok(now() as usize)
}

fn ticks_get(_: &mut Call) -> Result<usize> {
    Ok(now() as usize)
}

fn ticks_get_boot(_: &mut Call) -> Result<usize> {
    Ok(now() as usize)
}

fn ticks_per_second(_: &mut Call) -> Result<usize> {
    Ok(1_000_000_000)
}

fn deadline_after(call: &mut Call) -> Result<usize> {
    Ok(now().saturating_add(call.arguments[0] as i64) as usize)
}

fn nanosleep(call: &mut Call) -> Result<usize> {
    let deadline = call.arguments[0] as i64;
    while now() < deadline {
        let waker = Arc::new(Waker::new_interruptible("zircon_nanosleep"));
        match call.block(waker, deadline, || false) {
            Ok(()) | Err(Status::TimedOut) => {}
            Err(status) => return Err(status),
        }
    }
    Ok(0)
}

// The system.

fn cprng_draw(call: &mut Call) -> Result<usize> {
    let [address, length, ..] = call.arguments;
    let mut buffer = [0u8; 256];
    for done in (0..length).step_by(buffer.len()) {
        let part = &mut buffer[..256.min(length - done)];
        let ready = crate::random::RandomManager::get_random_bytes(part) == part.len();
        // The call has no way to fail, and what it returns must be random.
        if !ready || call.write(address.wrapping_add(done), part).is_err() {
            crate::println!(
                "zircon: no {} for zx_cprng_draw",
                if ready {
                    "valid buffer"
                } else {
                    "source of entropy"
                }
            );
            call.task
                .request_deferred_exit_group(super::RETCODE_EXCEPTION_KILL);
            break;
        }
    }
    Ok(0)
}

fn system_get_page_size(_: &mut Call) -> Result<usize> {
    Ok(PAGE_SIZE)
}

fn system_get_num_cpus(_: &mut Call) -> Result<usize> {
    Ok(scheduler::online_cpu_mask().count_ones() as usize)
}

fn system_get_physmem(_: &mut Call) -> Result<usize> {
    Ok(crate::mem::pmm::stats().0 * PAGE_SIZE)
}

fn system_get_dcache_line_size(_: &mut Call) -> Result<usize> {
    Ok(arch::dcache_line_size())
}

fn system_get_features(call: &mut Call) -> Result<usize> {
    let [kind, out, ..] = call.arguments;
    let features: u32 = match kind as u32 {
        0 => arch::cpu_features(),
        1..=5 => 0,
        _ => return Err(Status::NotSupported),
    };
    call.write(out, &features.to_le_bytes())?;
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test_case]
    fn debug_text_holds_back_only_a_cut_off_character() {
        assert_eq!(complete_text(b""), 0);
        assert_eq!(complete_text(b"abc"), 3);
        assert_eq!(complete_text("aあ".as_bytes()), 4);
        assert_eq!(complete_text(&"aあ".as_bytes()[..3]), 1);
        assert_eq!(complete_text(b"a\xff"), 2);
        assert_eq!(alloc::format!("{}", Text(b"a\xffb")), "a\u{fffd}b");
    }

    #[test_case]
    fn names_are_unique() {
        let mut names: Vec<_> = SYSCALLS
            .iter()
            .map(|(name, _)| *name)
            .chain(UNIMPLEMENTED.iter().copied())
            .collect();
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), COUNT);
    }
}
