//! Processes: their objects, and how one is started from an ELF file.

use super::{
    arch,
    channel::{Channel, Message},
    futex::Futexes,
    loader,
    object::{Base, Handle, HandleTable, Object, rights, signal},
    status::{Result, Status},
    stream::{DebugLog, Stream},
    vdso,
    vmar::{Request, Vmar, option},
    vmo::{Vmo, round_up},
};
use crate::{
    environment::{PAGE_SIZE, USER_STACK_END},
    task::{
        Task,
        elf_loader::{ElfHeader, ProgramHeader},
    },
    vm::manager::VirtualMemoryManager,
};
use alloc::{string::String, sync::Arc, vec, vec::Vec};
use core::sync::atomic::{AtomicBool, AtomicUsize};

const DEFAULT_STACK: usize = 256 * 1024;
const MAX_STACK: usize = 1 << 30;

/// The process a task belongs to, as an object.
pub(super) struct Process {
    pub base: Base,
    /// `ZX_PROP_PROCESS_DEBUG_ADDR`, for debuggers.
    pub debug_address: AtomicUsize,
    pub vdso: usize,
}

/// A thread, as an object.
pub(super) struct Thread {
    pub base: Base,
    /// A thread can be started once.
    pub started: AtomicBool,
}

/// The job a process is in, as an object. Every process has one of its own.
pub(super) struct Job {
    pub base: Base,
}

/// What a process's threads share.
pub(super) struct Context {
    pub object: Arc<Process>,
    pub handles: HandleTable,
    pub futexes: Futexes,
    /// Where the vDSO's code is.
    pub vdso_text: usize,
}

/// How the first thread starts.
pub(super) struct Start {
    pub context: Context,
    pub thread: Arc<Thread>,
    pub registers: Registers,
}

/// What a thread starts with.
pub(in super::super) struct Registers {
    pub entry: usize,
    pub stack: usize,
    pub arguments: [usize; 2],
    pub tls: usize,
    /// For a register that the architecture's calling convention sets aside.
    pub abi: usize,
}

/// Fill `task`'s empty address space with `program`, and make the handles and
/// messages that it starts with.
pub(super) fn start(task: &Task, program: Arc<Vmo>, argv: &[&str], envp: &[&str]) -> Result<Start> {
    let vm = &task.vm_manager;
    let name = argv
        .first()
        .and_then(|path| path.rsplit('/').next())
        .unwrap_or("program");
    let root = Vmar::root(arch::USER_BASE, USER_STACK_END);
    let elf = Elf::parse(&program)?;
    let interpreter = match elf.interpreter.as_deref() {
        None => None,
        Some(name) => Some(loader::load(task, name)?),
    };
    let (region, entry) = match &interpreter {
        Some(interpreter) => Elf::parse(interpreter)?.map(vm, &root, interpreter)?,
        None => elf.map(vm, &root, &program)?,
    };
    let vdso = vdso::map(vm, &root)?;

    // The page below the stack stays unmapped.
    let size = round_up(match elf.stack {
        0 => DEFAULT_STACK,
        size => size.min(MAX_STACK),
    })?;
    let stack_vmo = Vmo::new(size, false)?;
    stack_vmo.base.set_name(b"stack");
    let stack = root.allocate(option::CAN_MAP, 0, size + PAGE_SIZE)?.map(
        vm,
        Request {
            options: option::READ | option::WRITE | option::SPECIFIC,
            offset: PAGE_SIZE,
            vmo: &stack_vmo,
            rights: rights::VMO,
            vmo_offset: 0,
            length: size,
            fixed: false,
        },
    )? + size;

    let process = Arc::new(Process {
        base: Base::named(0, name),
        debug_address: AtomicUsize::new(0),
        vdso: vdso.base,
    });
    let thread = Arc::new(Thread {
        base: Base::named(signal::THREAD_RUNNING, "initial-thread"),
        started: AtomicBool::new(true),
    });
    let own = |more: Vec<(u32, Handle)>| {
        let mut handles = vec![
            (
                info::PROCESS_SELF,
                Handle::new(Object::Process(process.clone()), rights::PROCESS),
            ),
            (
                info::THREAD_SELF,
                Handle::new(Object::Thread(thread.clone()), rights::THREAD),
            ),
            (
                info::VMAR_ROOT,
                Handle::new(
                    Object::Vmar(root.clone()),
                    rights::VMAR | rights::IO | rights::EXECUTE,
                ),
            ),
        ];
        handles.extend(more);
        handles
    };

    let (kernel, user) = Channel::pair();
    if interpreter.is_some() {
        // The dynamic linker takes a message of its own first.
        let handles = own(vec![
            (
                info::LOADER,
                Handle::new(
                    Object::Channel(Channel::to_service(loader::answer)),
                    rights::CHANNEL,
                ),
            ),
            (
                info::EXECUTABLE,
                Handle::new(Object::Vmo(program), loader::RIGHTS),
            ),
            (
                info::VMAR_LOADED,
                Handle::new(Object::Vmar(region), rights::VMAR),
            ),
        ]);
        kernel.write(arguments(handles, &[], envp))?;
    }
    let mut more = vec![
        (
            info::JOB,
            Handle::new(
                Object::Job(Arc::new(Job { base: Base::new(0) })),
                rights::JOB,
            ),
        ),
        (info::VDSO, Handle::new(Object::Vmo(vdso.vmo), vdso::RIGHTS)),
    ];
    more.extend(standard_streams(task));
    kernel.write(arguments(own(more), argv, envp))?;

    let handles = HandleTable::default();
    let bootstrap = handles.insert(Handle::new(Object::Channel(user), rights::CHANNEL))?;
    Ok(Start {
        context: Context {
            object: process.clone(),
            futexes: Futexes::default(),
            handles,
            vdso_text: vdso.text,
        },
        thread: thread.clone(),
        registers: Registers {
            entry,
            stack,
            arguments: [bootstrap as usize, vdso.base],
            tls: 0,
            abi: 0,
        },
    })
}

/// Scarlet's standard streams, moved out of `task`'s native handles 0 to 2.
/// Output that the process has nowhere to send goes to the debug log.
fn standard_streams(task: &Task) -> impl Iterator<Item = (u32, Handle)> {
    (0..3).filter_map(|number| {
        let inherited = task
            .handle_table
            .get_arc_clone(number)
            .is_some_and(|object| object.as_stream().is_some());
        let handle = if inherited {
            let stream = Stream::new(task.handle_table.remove(number)?);
            Handle::new(Object::Stream(Arc::new(stream)), rights::SOCKET)
        } else if number != 0 {
            let log = DebugLog {
                base: Base::new(signal::WRITABLE),
            };
            Handle::new(Object::DebugLog(Arc::new(log)), rights::LOG)
        } else {
            return None;
        };
        Some((info::FD | number << 16, handle))
    })
}

/// What a handle in a start message is for (`PA_*`).
mod info {
    pub const PROCESS_SELF: u32 = 0x01;
    pub const THREAD_SELF: u32 = 0x02;
    pub const JOB: u32 = 0x03;
    pub const VMAR_ROOT: u32 = 0x04;
    pub const VMAR_LOADED: u32 = 0x05;
    pub const LOADER: u32 = 0x10;
    pub const VDSO: u32 = 0x11;
    pub const EXECUTABLE: u32 = 0x14;
    /// The descriptor number goes into the upper half.
    pub const FD: u32 = 0x30;
}

/// A start message (`zx_proc_args_t`): handles and what they are for, the
/// arguments and the environment.
fn arguments(handles: Vec<(u32, Handle)>, argv: &[&str], envp: &[&str]) -> Message {
    const HEADER: usize = 9 * 4;
    let mut strings = Vec::new();
    let mut add = |list: &[&str]| {
        let at = HEADER + handles.len() * 4 + strings.len();
        for text in list {
            strings.extend_from_slice(text.as_bytes());
            strings.push(0);
        }
        at as u32
    };
    let (argv_at, envp_at, names_at) = (add(argv), add(envp), add(&[]));
    let header = [
        0x4150_585d, // ZX_PROCARGS_PROTOCOL
        0x1000,      // ZX_PROCARGS_VERSION
        HEADER as u32,
        argv_at,
        argv.len() as u32,
        envp_at,
        envp.len() as u32,
        names_at,
        0,
    ];
    let mut bytes: Vec<u8> = header
        .into_iter()
        .chain(handles.iter().map(|(info, _)| *info))
        .flat_map(u32::to_le_bytes)
        .collect();
    bytes.append(&mut strings);
    Message {
        bytes,
        handles: handles.into_iter().map(|(_, handle)| handle).collect(),
    }
}

/// What a program's ELF headers say.
struct Elf {
    entry: usize,
    segments: Vec<Segment>,
    /// The page the first segment starts in, and the end of the last.
    start: usize,
    end: usize,
    interpreter: Option<String>,
    /// The size of the stack it asks for, or zero.
    stack: usize,
}

struct Segment {
    address: usize,
    memory: usize,
    offset: usize,
    file: usize,
    /// `option::PERMISSIONS`
    permissions: u32,
}

impl Elf {
    /// Read the headers of the file in `vmo`. As in Zircon, only position
    /// independent files can be loaded.
    fn parse(vmo: &Vmo) -> Result<Self> {
        const SIZE: usize = 64;
        const ENTRY: usize = 56;
        let mut raw = [0; SIZE];
        vmo.read(0, &mut raw)?;
        let header = ElfHeader::parse(&raw).map_err(|_| Status::InvalidArgs)?;
        if header.ei_class != 2
            || header.ei_data != 1
            || header.e_machine != arch::MACHINE
            || header.e_type != 3
            || usize::from(header.e_phentsize) != ENTRY
            || !(1..=128).contains(&header.e_phnum)
        {
            return Err(Status::InvalidArgs);
        }
        let mut elf = Self {
            entry: header.e_entry as usize,
            segments: Vec::new(),
            start: usize::MAX,
            end: 0,
            interpreter: None,
            stack: 0,
        };
        for index in 0..usize::from(header.e_phnum) {
            let mut raw = [0; ENTRY];
            let at = (header.e_phoff as usize)
                .checked_add(index * ENTRY)
                .ok_or(Status::InvalidArgs)?;
            vmo.read(at, &mut raw)?;
            let part = ProgramHeader::parse(&raw, 2, true).map_err(|_| Status::InvalidArgs)?;
            let (address, memory) = (part.p_vaddr as usize, part.p_memsz as usize);
            let (offset, file) = (part.p_offset as usize, part.p_filesz as usize);
            match part.p_type {
                1 => {
                    let end = address
                        .checked_add(memory)
                        .filter(|&end| end <= 1 << 40)
                        .ok_or(Status::InvalidArgs)?;
                    // Pages of segments must not overlap, nor go backwards.
                    let first = address & !(PAGE_SIZE - 1);
                    if memory == 0
                        || file > memory
                        || !vmo.contains(offset, file)
                        || address % PAGE_SIZE != offset % PAGE_SIZE
                        || elf.end.next_multiple_of(PAGE_SIZE) > first
                    {
                        return Err(Status::InvalidArgs);
                    }
                    elf.start = elf.start.min(first);
                    elf.end = end;
                    elf.segments.push(Segment {
                        address,
                        memory,
                        offset,
                        file,
                        permissions: [(4, option::READ), (2, option::WRITE), (1, option::EXECUTE)]
                            .into_iter()
                            .filter(|(flag, _)| part.p_flags & flag != 0)
                            .fold(0, |all, (_, permission)| all | permission),
                    });
                }
                3 => {
                    if !(2..=256).contains(&file) {
                        return Err(Status::InvalidArgs);
                    }
                    let mut name = vec![0; file];
                    vmo.read(offset, &mut name)?;
                    name.pop();
                    elf.interpreter =
                        Some(String::from_utf8(name).map_err(|_| Status::InvalidArgs)?);
                }
                0x6474_e551 => elf.stack = memory,
                _ => {}
            }
        }
        if elf.segments.is_empty() {
            return Err(Status::InvalidArgs);
        }
        Ok(elf)
    }

    /// Map the segments of the file in `vmo` into a new region of `root`.
    /// Returns the region and the address of the entry point.
    fn map(
        &self,
        vm: &VirtualMemoryManager,
        root: &Vmar,
        vmo: &Arc<Vmo>,
    ) -> Result<(Arc<Vmar>, usize)> {
        let region = root.allocate(option::CAN_MAP, 0, self.end - self.start)?;
        for segment in &self.segments {
            let within = segment.address % PAGE_SIZE;
            let length = within + segment.memory;
            // What is written, or continues past the file, gets pages of its
            // own.
            let private = segment.permissions & option::WRITE != 0 || segment.file < segment.memory;
            let copy = if private {
                let copy = Vmo::new(length, false)?;
                let mut buffer = vec![0; PAGE_SIZE];
                for done in (0..segment.file).step_by(PAGE_SIZE) {
                    let part = &mut buffer[..PAGE_SIZE.min(segment.file - done)];
                    vmo.read(segment.offset + done, part)?;
                    copy.write(within + done, part)?;
                }
                Some(copy)
            } else {
                None
            };
            region.map(
                vm,
                Request {
                    options: segment.permissions | option::SPECIFIC,
                    offset: segment.address - within - self.start,
                    vmo: copy.as_ref().unwrap_or(vmo),
                    rights: rights::VMO | rights::EXECUTE,
                    vmo_offset: if private { 0 } else { segment.offset - within },
                    length,
                    fixed: false,
                },
            )?;
        }
        let entry = (region.start - self.start).wrapping_add(self.entry);
        Ok((region, entry))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test_case]
    fn start_messages_have_the_layout_programs_expect() {
        let log = Handle::new(
            Object::DebugLog(Arc::new(DebugLog { base: Base::new(0) })),
            rights::LOG,
        );
        let message = arguments(vec![(info::FD | 1 << 16, log)], &["a", "bc"], &["D=e"]);
        let word = |index: usize| {
            u32::from_le_bytes(message.bytes[index * 4..][..4].try_into().unwrap()) as usize
        };
        assert_eq!(message.handles.len(), 1);
        assert_eq!((word(2), word(4), word(6), word(8)), (36, 2, 1, 0));
        assert_eq!(word(9), 0x1_0030);
        assert_eq!(message.bytes[word(3)..word(5)], *b"a\0bc\0");
        assert_eq!(message.bytes[word(5)..word(7)], *b"D=e\0");
        assert_eq!(word(7), message.bytes.len());
    }
}
