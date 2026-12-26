//! Native ELF process loading. Headers are decoded as ELF32 or ELF64, then
//! checked against the selected native machine and ABI before mapping PT_LOAD.
//! PT_INTERP transfers control to a userspace linker; symbol resolution and
//! library relocation remain the linker's responsibility.

use crate::environment::PAGE_SIZE;
use crate::fs::{FileObject, SeekFrom};
use crate::object::capability::memory_mapping::MemoryMappingOps;
use crate::task::Task;
use crate::vm::execution_page_size as image_page_size;
use crate::vm::vmem::{MemoryArea, VirtualMemoryMap, VirtualMemoryPermission};
use alloc::collections::BTreeMap;
use alloc::string::{String, ToString};
use alloc::sync::Arc;
use alloc::vec::Vec;
use alloc::{format, vec};
use core::ops::Range;
use core::sync::atomic::Ordering;

use super::TaskType;

#[cfg(feature = "hosted")]
pub(crate) mod hosted;

// ELF Magic Number
const ELFMAG: [u8; 4] = [0x7F, b'E', b'L', b'F'];
// ELF Class
const ELFCLASS32: u8 = 1; // 32-bit
const ELFCLASS64: u8 = 2; // 64-bit
// ELF Data Endian
const ELFDATA2LSB: u8 = 1; // Little Endian
// const ELFDATA2MSB: u8 = 2; // Big Endian

// ELF File Type
pub const ET_EXEC: u16 = 2; // Executable file
pub const ET_DYN: u16 = 3; // Shared object file / Position Independent Executable

// Program Header Type
const PT_LOAD: u32 = 1; // Loadable segment
const PT_INTERP: u32 = 3; // Interpreter path
const SCARLET_INTERPRETER: &str = "/bin/scarlet-ld";

#[derive(Clone, Copy)]
enum ImageRole {
    Main,
    DeferredMain,
    Interpreter,
}

#[cfg(all(feature = "hosted", not(target_os = "scarlet")))]
fn executable_load_bias(requested: u64) -> u64 {
    requested.max(crate::environment::HOSTED_PIE_BASE)
}

#[cfg(any(not(feature = "hosted"), target_os = "scarlet"))]
fn executable_load_bias(requested: u64) -> u64 {
    requested
}

/// Target type for ELF loading (determines base address strategy)
#[derive(Debug, Clone, Copy)]
pub enum LoadTarget {
    MainProgram, // Main executable being loaded
    Interpreter, // Dynamic linker/interpreter
    SharedLib,   // Shared library (future use)
}

/// Binary loading strategy (format-agnostic)
///
/// This structure allows ABI modules to customize how binaries are loaded
/// without being tied to specific binary formats like ELF.
pub struct LoadStrategy {
    pub choose_base_address: fn(target: LoadTarget, needs_relocation: bool) -> u64,
    pub resolve_interpreter: fn(requested: Option<&str>) -> Option<String>,
}

impl Default for LoadStrategy {
    fn default() -> Self {
        Self {
            choose_base_address: |target, needs_relocation| {
                match (target, needs_relocation) {
                    (LoadTarget::MainProgram, false) => 0, // Absolute addresses
                    (LoadTarget::MainProgram, true) => 0x10000, // PIE executable
                    (LoadTarget::Interpreter, _) => 0x40000000, // Dynamic linker
                    (LoadTarget::SharedLib, _) => 0x50000000, // Shared libraries
                }
            },
            resolve_interpreter: |requested| requested.map(|s| s.to_string()),
        }
    }
}

/// Execution mode determined by ELF analysis
#[derive(Debug, Clone)]
pub enum ExecutionMode {
    /// Static linking - direct execution
    Static,
    /// Dynamic linking - needs interpreter
    Dynamic { interpreter_path: String },
}

/// Result of ELF loading analysis
#[derive(Debug, Clone)]
pub struct LoadElfResult {
    /// Execution mode (static or dynamic)
    pub mode: ExecutionMode,
    /// Protection granule used by the executable and its dynamic linker.
    pub page_size: usize,
    /// Entry point (either main program or interpreter)
    pub entry_point: u64,
    /// Original program entry point (for AT_ENTRY in dynamic linking)
    pub original_entry_point: Option<u64>,
    /// Base address where main program was loaded (for auxiliary vector)
    pub base_address: Option<u64>,
    /// Base address where interpreter was loaded (for AT_BASE)
    pub interpreter_base: Option<u64>,
    /// Program headers info (for auxiliary vector)
    pub program_headers: ProgramHeadersInfo,
    pub tls: Option<ElfTlsImage>,
}

/// Main executable TLS template, read through its relocated user mapping.
#[derive(Debug, Clone)]
pub struct ElfTlsImage {
    pub address: usize,
    pub file_size: usize,
    pub memory_size: usize,
    pub alignment: usize,
}

/// Program headers information for auxiliary vector
#[derive(Debug, Clone)]
pub struct ProgramHeadersInfo {
    pub phdr_addr: u64,  // Address of program headers in memory
    pub phdr_size: u64,  // Size of program header entry
    pub phdr_count: u64, // Number of program headers
}

// Auxiliary Vector (auxv) types for dynamic linking
/// Auxiliary Vector entry type constants
pub const AT_NULL: u64 = 0; // End of vector
pub const AT_IGNORE: u64 = 1; // Entry should be ignored
pub const AT_EXECFD: u64 = 2; // File descriptor of program
pub const AT_PHDR: u64 = 3; // Program headers for program
pub const AT_PHENT: u64 = 4; // Size of program header entry
pub const AT_PHNUM: u64 = 5; // Number of program headers
pub const AT_PAGESZ: u64 = 6; // System page size
pub const AT_BASE: u64 = 7; // Base address of interpreter
pub const AT_FLAGS: u64 = 8; // Flags
pub const AT_ENTRY: u64 = 9; // Entry point of program
pub const AT_NOTELF: u64 = 10; // Program is not ELF
pub const AT_UID: u64 = 11; // Real uid
pub const AT_EUID: u64 = 12; // Effective uid
pub const AT_GID: u64 = 13; // Real gid
pub const AT_EGID: u64 = 14; // Effective gid
pub const AT_PLATFORM: u64 = 15; // String identifying platform
pub const AT_HWCAP: u64 = 16; // Machine dependent hints about processor capabilities
pub const AT_CLKTCK: u64 = 17; // Frequency of times()
pub const AT_SECURE: u64 = 23; // Whether exec changed security credentials
pub const AT_RANDOM: u64 = 25; // Address of 16 random bytes
pub const AT_HWCAP2: u64 = 26; // Second hardware capability word
pub const AT_EXECFN: u64 = 31; // Executable pathname in the process filesystem view

/// Auxiliary Vector entry
#[derive(Debug, Clone, Copy)]
pub struct AuxVec {
    pub a_type: u64,
    pub a_val: u64,
}

impl AuxVec {
    pub fn new(a_type: u64, a_val: u64) -> Self {
        Self { a_type, a_val }
    }
}

// Segment Flags
pub const PF_X: u32 = 1; // Executable
pub const PF_W: u32 = 2; // Writable
pub const PF_R: u32 = 4; // Readable

// ELF Identifier Indices
const EI_MAG0: usize = 0;
const EI_MAG1: usize = 1;
const EI_MAG2: usize = 2;
const EI_MAG3: usize = 3;
const EI_CLASS: usize = 4;
const EI_DATA: usize = 5;
const EI_OSABI: usize = 7;
const ELFOSABI_SCARLET: u8 = 83;
// const EI_VERSION: usize = 6;

// Endian-aware data reading functions
fn read_u16(buffer: &[u8], offset: usize, is_little_endian: bool) -> u16 {
    let bytes = buffer[offset..offset + 2].try_into().unwrap();
    if is_little_endian {
        u16::from_le_bytes(bytes)
    } else {
        u16::from_be_bytes(bytes)
    }
}

fn read_u32(buffer: &[u8], offset: usize, is_little_endian: bool) -> u32 {
    let bytes = buffer[offset..offset + 4].try_into().unwrap();
    if is_little_endian {
        u32::from_le_bytes(bytes)
    } else {
        u32::from_be_bytes(bytes)
    }
}

fn read_u64(buffer: &[u8], offset: usize, is_little_endian: bool) -> u64 {
    let bytes = buffer[offset..offset + 8].try_into().unwrap();
    if is_little_endian {
        u64::from_le_bytes(bytes)
    } else {
        u64::from_be_bytes(bytes)
    }
}

#[derive(Debug)]
pub struct ElfHeader {
    pub ei_osabi: u8,
    pub ei_class: u8,     // 32-bit or 64-bit (EI_CLASS)
    pub ei_data: u8,      // Endianness (EI_DATA)
    pub e_type: u16,      // File type
    pub e_machine: u16,   // Machine type
    pub e_version: u32,   // ELF version
    pub e_entry: u64,     // Entry point address
    pub e_phoff: u64,     // Program header table file offset
    pub e_shoff: u64,     // Section header table file offset
    pub e_flags: u32,     // Processor-specific flags
    pub e_ehsize: u16,    // ELF header size
    pub e_phentsize: u16, // Program header table entry size
    pub e_phnum: u16,     // Number of program header entries
    pub e_shentsize: u16, // Section header table entry size
    pub e_shnum: u16,     // Number of section header entries
    pub e_shstrndx: u16,  // Section header string table index
}

#[derive(Debug)]
pub struct ProgramHeader {
    pub p_type: u32,   // Segment type
    pub p_flags: u32,  // Segment flags
    pub p_offset: u64, // Segment offset in file
    pub p_vaddr: u64,  // Segment virtual address for loading
    pub p_paddr: u64,  // Segment physical address (usually unused)
    pub p_filesz: u64, // Segment size in file
    pub p_memsz: u64,  // Segment size in memory
    pub p_align: u64,  // Segment alignment
}

#[derive(Debug)]
pub enum ElfHeaderParseErrorKind {
    InvalidMagicNumber,
    UnsupportedClass,
    InvalidData,
    Other(String),
}

#[derive(Debug)]
pub struct ElfHeaderParseError {
    pub kind: ElfHeaderParseErrorKind,
    pub message: String,
}

#[derive(Debug)]
pub enum ProgramHeaderParseErrorKind {
    InvalidSize,
    Other(String),
}

#[derive(Debug)]
pub struct ProgramHeaderParseError {
    pub kind: ProgramHeaderParseErrorKind,
    pub message: String,
}

#[derive(Debug)]
pub struct ElfLoaderError {
    pub message: String,
}

fn elf_sizes(class: u8) -> Option<(usize, usize)> {
    match class {
        ELFCLASS32 => Some((52, 32)),
        ELFCLASS64 => Some((64, 56)),
        _ => None,
    }
}

impl ElfHeader {
    /// Decode the file's own class, independently of the host pointer width.
    pub fn parse(buffer: &[u8]) -> Result<Self, ElfHeaderParseError> {
        let invalid = |message: &str| ElfHeaderParseError {
            kind: ElfHeaderParseErrorKind::InvalidData,
            message: message.to_string(),
        };
        if buffer.len() < 16 {
            return Err(invalid("ELF identification is truncated"));
        }
        if buffer[..4] != ELFMAG {
            return Err(ElfHeaderParseError {
                kind: ElfHeaderParseErrorKind::InvalidMagicNumber,
                message: "Invalid ELF magic number".to_string(),
            });
        }
        let ei_class = buffer[EI_CLASS];
        let (header_size, ph_size) = elf_sizes(ei_class).ok_or_else(|| ElfHeaderParseError {
            kind: ElfHeaderParseErrorKind::UnsupportedClass,
            message: "Unknown ELF class".to_string(),
        })?;
        if buffer.len() < header_size {
            return Err(invalid("ELF header is truncated"));
        }
        let ei_data = buffer[EI_DATA];
        if !matches!(ei_data, 1 | 2) || buffer[6] != 1 {
            return Err(invalid("Invalid ELF encoding or identification version"));
        }
        let le = ei_data == ELFDATA2LSB;
        let (e_entry, e_phoff, e_shoff, tail) = match ei_class {
            ELFCLASS32 => (
                read_u32(buffer, 24, le) as u64,
                read_u32(buffer, 28, le) as u64,
                read_u32(buffer, 32, le) as u64,
                36,
            ),
            ELFCLASS64 => (
                read_u64(buffer, 24, le),
                read_u64(buffer, 32, le),
                read_u64(buffer, 40, le),
                48,
            ),
            _ => unreachable!(),
        };
        let header = Self {
            ei_osabi: buffer[EI_OSABI],
            ei_class,
            ei_data,
            e_type: read_u16(buffer, 16, le),
            e_machine: read_u16(buffer, 18, le),
            e_version: read_u32(buffer, 20, le),
            e_entry,
            e_phoff,
            e_shoff,
            e_flags: read_u32(buffer, tail, le),
            e_ehsize: read_u16(buffer, tail + 4, le),
            e_phentsize: read_u16(buffer, tail + 6, le),
            e_phnum: read_u16(buffer, tail + 8, le),
            e_shentsize: read_u16(buffer, tail + 10, le),
            e_shnum: read_u16(buffer, tail + 12, le),
            e_shstrndx: read_u16(buffer, tail + 14, le),
        };
        if header.e_version != 1
            || header.e_ehsize as usize != header_size
            || (header.e_phnum != 0 && header.e_phentsize as usize != ph_size)
        {
            return Err(invalid("ELF version or header entry sizes are invalid"));
        }
        Ok(header)
    }

    fn validate_executable(&self) -> Result<(), ElfLoaderError> {
        let class = if usize::BITS == 32 {
            ELFCLASS32
        } else {
            ELFCLASS64
        };
        #[cfg(any(target_arch = "riscv32", target_arch = "riscv64"))]
        let machine = 243;
        #[cfg(target_arch = "aarch64")]
        let machine = 183;
        #[cfg(target_arch = "x86_64")]
        let machine = 62;
        if self.ei_class != class || self.e_machine != machine || self.ei_data != ELFDATA2LSB {
            return Err(elf_error(
                "ELF class, machine or byte order does not match the execution architecture",
            ));
        }
        if !matches!(self.e_type, ET_EXEC | ET_DYN) || self.e_phnum == 0 || self.e_phnum == u16::MAX
        {
            return Err(elf_error(
                "ELF is not an executable with a supported program-header table",
            ));
        }
        self.e_phoff
            .checked_add(self.e_phnum as u64 * self.e_phentsize as u64)
            .ok_or_else(|| elf_error("ELF program-header table overflows"))?;
        #[cfg(any(target_arch = "riscv32", target_arch = "riscv64"))]
        {
            use crate::arch::riscv::fdt::all_cpus_have_isa_extension_from_fdt as all_have;
            let float_abi = self.e_flags & 6;
            if self.e_flags & !0x1f != 0
                || self.e_flags & 8 != 0
                || float_abi == 6
                || (float_abi != 0 && !crate::arch::user_fpu_enabled())
                || (self.e_flags & 1 != 0
                    && !(all_have("c").unwrap_or(false) || all_have("zca").unwrap_or(false)))
                || (self.e_flags & 0x10 != 0 && !all_have("ztso").unwrap_or(false))
            {
                return Err(elf_error(
                    "RISC-V ELF ABI flags require unsupported register state or ISA features",
                ));
            }
        }
        Ok(())
    }
}

impl ProgramHeader {
    pub fn parse(buffer: &[u8], class: u8, le: bool) -> Result<Self, ProgramHeaderParseError> {
        let invalid = || ProgramHeaderParseError {
            kind: ProgramHeaderParseErrorKind::InvalidSize,
            message: "Unsupported or truncated program header".to_string(),
        };
        let (_, size) = elf_sizes(class).ok_or_else(invalid)?;
        if buffer.len() < size {
            return Err(invalid());
        }
        Ok(match class {
            ELFCLASS32 => Self {
                p_type: read_u32(buffer, 0, le),
                p_offset: read_u32(buffer, 4, le) as u64,
                p_vaddr: read_u32(buffer, 8, le) as u64,
                p_paddr: read_u32(buffer, 12, le) as u64,
                p_filesz: read_u32(buffer, 16, le) as u64,
                p_memsz: read_u32(buffer, 20, le) as u64,
                p_flags: read_u32(buffer, 24, le),
                p_align: read_u32(buffer, 28, le) as u64,
            },
            ELFCLASS64 => Self {
                p_type: read_u32(buffer, 0, le),
                p_flags: read_u32(buffer, 4, le),
                p_offset: read_u64(buffer, 8, le),
                p_vaddr: read_u64(buffer, 16, le),
                p_paddr: read_u64(buffer, 24, le),
                p_filesz: read_u64(buffer, 32, le),
                p_memsz: read_u64(buffer, 40, le),
                p_align: read_u64(buffer, 48, le),
            },
            _ => unreachable!(),
        })
    }
}

fn elf_error(message: &str) -> ElfLoaderError {
    ElfLoaderError {
        message: message.to_string(),
    }
}

fn read_exact(file: &dyn FileObject, mut buffer: &mut [u8]) -> Result<(), ElfLoaderError> {
    while !buffer.is_empty() {
        let read = file.read(buffer).map_err(|error| ElfLoaderError {
            message: format!("ELF read failed: {:?}", error),
        })?;
        if read == 0 || read > buffer.len() {
            return Err(elf_error("ELF file is truncated"));
        }
        buffer = &mut buffer[read..];
    }
    Ok(())
}

pub(crate) fn read_elf_header(file: &dyn FileObject) -> Result<ElfHeader, ElfLoaderError> {
    file.seek(SeekFrom::Start(0))
        .map_err(|_| elf_error("ELF header seek failed"))?;
    let mut bytes = [0u8; 64];
    read_exact(file, &mut bytes[..16])?;
    let (size, _) = elf_sizes(bytes[EI_CLASS]).ok_or_else(|| elf_error("Unsupported ELF class"))?;
    read_exact(file, &mut bytes[16..size])?;
    let header = ElfHeader::parse(&bytes[..size]).map_err(|error| ElfLoaderError {
        message: error.message,
    })?;
    header.validate_executable()?;
    Ok(header)
}

/// Read and parse a program header at the specified index
fn read_program_header(
    header: &ElfHeader,
    file_obj: &dyn FileObject,
    index: u16,
) -> Result<ProgramHeader, ElfLoaderError> {
    if index >= header.e_phnum {
        return Err(elf_error("Program header index out of bounds"));
    }
    let offset = header
        .e_phoff
        .checked_add(index as u64 * header.e_phentsize as u64)
        .ok_or_else(|| elf_error("Program header offset overflows"))?;
    file_obj
        .seek(SeekFrom::Start(offset))
        .map_err(|e| ElfLoaderError {
            message: format!("Failed to seek to program header {}: {:?}", index, e),
        })?;

    let mut ph_buffer = vec![0u8; header.e_phentsize as usize];
    read_exact(file_obj, &mut ph_buffer)?;
    let ph = ProgramHeader::parse(&ph_buffer, header.ei_class, header.ei_data == ELFDATA2LSB)
        .map_err(|error| ElfLoaderError {
            message: error.message,
        })?;
    if ph.p_type == PT_LOAD {
        if ph.p_filesz > ph.p_memsz
            || (ph.p_align > 1
                && (!ph.p_align.is_power_of_two()
                    || ph.p_vaddr % ph.p_align != ph.p_offset % ph.p_align))
        {
            return Err(elf_error("Invalid ELF segment size or alignment"));
        }
        ph.p_vaddr
            .checked_add(ph.p_memsz)
            .ok_or_else(|| elf_error("ELF segment address overflows"))?;
    }
    ph.p_offset
        .checked_add(ph.p_filesz)
        .ok_or_else(|| elf_error("ELF segment file range overflows"))?;
    Ok(ph)
}

/// Iterate through all program headers and call a closure for each one
fn for_each_program_header<F>(
    header: &ElfHeader,
    file_obj: &dyn FileObject,
    mut callback: F,
) -> Result<(), ElfLoaderError>
where
    F: FnMut(u16, &ProgramHeader) -> Result<bool, ElfLoaderError>, // Return false to break early
{
    for i in 0..header.e_phnum {
        let ph = read_program_header(header, file_obj, i)?;
        let should_continue = callback(i, &ph)?;
        if !should_continue {
            break;
        }
    }
    Ok(())
}

#[derive(Debug)]
pub struct LoadedSegment {
    pub vaddr: u64, // Virtual address
    pub size: u64,  // Size
    pub flags: u32, // Flags (R/W/X)
}

/// Load an ELF file into a task's memory space
///
/// # Arguments
///
/// * `file`: A mutable reference to a file object containing the ELF file
/// * `task`: A mutable reference to the task into which the ELF file will be loaded
///
/// # Returns
///
/// * `Result<u64, ElfLoaderError>`: The entry point address of the loaded ELF file on success,
///  or an `ElfLoaderError` on failure
///
/// # Errors
///
/// * `ElfLoaderError`: If any error occurs during the loading process, such as file read errors,
///  parsing errors, or memory allocation errors
///
/// Load ELF file into task (backward compatibility wrapper)
///
/// This function provides backward compatibility with the existing API.
/// It calls the new analyze_and_load_elf function and returns only the entry point.
///
pub fn load_elf_into_task(file_obj: &dyn FileObject, task: &Task) -> Result<u64, ElfLoaderError> {
    let result = analyze_and_load_elf(file_obj, task)?;
    Ok(result.entry_point)
}

/// Analyze ELF file and load it with dynamic linking support
///
/// This function determines whether the ELF file requires dynamic linking by checking
/// for PT_INTERP segment, then loads either the interpreter (dynamic linker) or the
/// main program directly (static linking).
///
/// # Arguments
///
/// * `file_obj`: A reference to the file object containing the ELF data
/// * `task`: A mutable reference to the task into which the ELF file will be loaded
///
/// # Returns
///
/// * `Result<LoadElfResult, ElfLoaderError>`: Information about the loaded ELF including
///   execution mode, entry point, and auxiliary vector data
///
pub fn analyze_and_load_elf(
    file_obj: &dyn FileObject,
    task: &Task,
) -> Result<LoadElfResult, ElfLoaderError> {
    analyze_and_load_elf_with_strategy(file_obj, task, &LoadStrategy::default())
}

/// Analyze ELF file and load it with custom loading strategy
///
/// This function determines whether the ELF file requires dynamic linking by checking
/// for PT_INTERP segment, then loads either the interpreter (dynamic linker) or the
/// main program directly (static linking) using the provided strategy.
///
/// # Arguments
///
/// * `file_obj`: A reference to the file object containing the ELF data
/// * `task`: A mutable reference to the task into which the ELF file will be loaded
/// * `strategy`: Loading strategy provided by ABI module
///
/// # Returns
///
/// * `Result<LoadElfResult, ElfLoaderError>`: Information about the loaded ELF including
///   execution mode, entry point, and auxiliary vector data
///
pub fn analyze_and_load_elf_with_strategy(
    file_obj: &dyn FileObject,
    task: &Task,
    strategy: &LoadStrategy,
) -> Result<LoadElfResult, ElfLoaderError> {
    analyze_and_load_mapped_elf(file_obj, None, task, strategy)
}

/// [`analyze_and_load_elf_with_strategy`], with the image's file as a
/// mapping owner: read-only segments are then mapped from its page cache,
/// as Linux does, instead of copied in whole.
pub fn analyze_and_load_mapped_elf(
    file_obj: &dyn FileObject,
    mapping_owner: Option<Arc<dyn MemoryMappingOps>>,
    task: &Task,
    strategy: &LoadStrategy,
) -> Result<LoadElfResult, ElfLoaderError> {
    file_obj.check_image_execution().map_err(elf_error)?;
    let header = read_elf_header(file_obj)?;
    let interpreter = match find_interpreter_path(&header, file_obj)? {
        Some(path) => Some(
            (strategy.resolve_interpreter)(Some(&path))
                .ok_or_else(|| elf_error("Dynamic linking not supported by current ABI"))?,
        ),
        None => None,
    };
    let needs_relocation = header.e_type == ET_DYN;
    let base = if needs_relocation {
        executable_load_bias((strategy.choose_base_address)(
            LoadTarget::MainProgram,
            true,
        ))
    } else {
        0
    };
    // scarlet-ld verifies the mapped bytes against AT_EXECFD and grants
    // execute permission after relocation. Up to that transition a hosted
    // worker must see the original text as readable data.
    let role = if cfg!(feature = "hosted") && interpreter.as_deref() == Some(SCARLET_INTERPRETER) {
        ImageRole::DeferredMain
    } else {
        ImageRole::Main
    };
    let self_contained = interpreter.is_none() && header.e_type == ET_EXEC;
    let page_size = if self_contained {
        fixed_image_page_size(&header, file_obj)?
    } else {
        PAGE_SIZE
    };
    #[cfg(feature = "hosted")]
    let page_size = if matches!(role, ImageRole::DeferredMain)
        && hosted::use_native_load_pages(&header, file_obj, base)?
    {
        image_page_size()
    } else {
        page_size
    };
    #[cfg(feature = "hosted")]
    task.vm_manager
        .hosted_image()
        .set_guest_page_size(page_size);
    load_elf_segments_with_base(
        &header,
        file_obj,
        mapping_owner.as_ref(),
        task,
        base,
        role,
        page_size,
    )?;
    let entry = executable_entry(&header, file_obj, task, base)?;
    let phdr_info = ProgramHeadersInfo {
        phdr_addr: program_headers_address(&header, file_obj, task, base)?,
        phdr_size: header.e_phentsize as u64,
        phdr_count: header.e_phnum as u64,
    };
    let mut tls = None;
    for_each_program_header(&header, file_obj, |_, ph| {
        if ph.p_type == 7 {
            if tls.is_some()
                || ph.p_filesz > ph.p_memsz
                || (ph.p_align > 1 && !ph.p_align.is_power_of_two())
            {
                return Err(elf_error("Invalid or duplicate PT_TLS"));
            }
            if ph.p_filesz != 0 {
                let mut file_backed = false;
                for_each_program_header(&header, file_obj, |_, load| {
                    if load.p_type == 1 && load.p_flags & 4 != 0 {
                        if let Some(offset) = ph.p_vaddr.checked_sub(load.p_vaddr) {
                            file_backed |= offset
                                .checked_add(ph.p_filesz)
                                .is_some_and(|end| end <= load.p_filesz)
                                && load.p_offset.checked_add(offset) == Some(ph.p_offset);
                        }
                    }
                    Ok(!file_backed)
                })?;
                if !file_backed {
                    return Err(elf_error(
                        "PT_TLS template is outside readable file-backed PT_LOAD",
                    ));
                }
            }
            tls = Some(ElfTlsImage {
                address: usize::try_from(
                    base.checked_add(ph.p_vaddr)
                        .ok_or_else(|| elf_error("TLS address overflow"))?,
                )
                .map_err(|_| elf_error("TLS address width"))?,
                file_size: usize::try_from(ph.p_filesz).map_err(|_| elf_error("TLS size width"))?,
                memory_size: usize::try_from(ph.p_memsz)
                    .map_err(|_| elf_error("TLS size width"))?,
                alignment: usize::try_from(ph.p_align.max(1))
                    .map_err(|_| elf_error("TLS alignment width"))?,
            });
        }
        Ok(true)
    })?;
    if let Some(path) = interpreter {
        let (interpreter_entry, interpreter_base) = load_interpreter(&path, task)?;
        Ok(LoadElfResult {
            page_size,
            mode: ExecutionMode::Dynamic {
                interpreter_path: path,
            },
            entry_point: interpreter_entry,
            original_entry_point: Some(entry),
            base_address: Some(base),
            interpreter_base: Some(interpreter_base),
            program_headers: phdr_info,
            tls,
        })
    } else {
        Ok(LoadElfResult {
            page_size,
            mode: ExecutionMode::Static,
            entry_point: entry,
            original_entry_point: None,
            base_address: needs_relocation.then_some(base),
            interpreter_base: None,
            program_headers: phdr_info,
            tls,
        })
    }
}

/// Find PT_INTERP segment and extract interpreter path
pub(crate) fn find_interpreter_path(
    header: &ElfHeader,
    file_obj: &dyn FileObject,
) -> Result<Option<String>, ElfLoaderError> {
    let mut result = None;

    for_each_program_header(header, file_obj, |_i, ph| {
        if ph.p_type == PT_INTERP {
            // Read interpreter path
            file_obj
                .seek(SeekFrom::Start(ph.p_offset))
                .map_err(|e| ElfLoaderError {
                    message: format!("Failed to seek to interpreter path: {:?}", e),
                })?;

            let size = usize::try_from(ph.p_filesz)
                .map_err(|_| elf_error("ELF interpreter path exceeds pointer width"))?;
            if size == 0 || size > 4096 {
                return Err(elf_error("ELF interpreter path length is invalid"));
            }
            let mut interp_buffer = vec![0u8; size];
            read_exact(file_obj, &mut interp_buffer)?;
            if interp_buffer.last() != Some(&0)
                || size == 1
                || interp_buffer[..size - 1].contains(&0)
            {
                return Err(elf_error(
                    "ELF interpreter path must be one nonempty NUL-terminated string",
                ));
            }
            interp_buffer.pop();

            let path = core::str::from_utf8(&interp_buffer)
                .map_err(|_| ElfLoaderError {
                    message: "Invalid UTF-8 in interpreter path".to_string(),
                })?
                .to_string();

            result = Some(path);
            return Ok(false); // Break early
        }
        Ok(true) // Continue iteration
    })?;

    Ok(result)
}

/// Load one userspace interpreter and return its entry and additive load bias.
fn load_interpreter(interpreter_path: &str, task: &Task) -> Result<(u64, u64), ElfLoaderError> {
    // Step 1: Open interpreter file from VFS
    let vfs = task.get_vfs().ok_or_else(|| ElfLoaderError {
        message: "Task VFS not available for interpreter loading".to_string(),
    })?;

    let file_obj = vfs
        .open_executable(interpreter_path)
        .map_err(|fs_err| ElfLoaderError {
            message: format!(
                "Failed to open interpreter '{}': {:?}",
                interpreter_path, fs_err
            ),
        })?;

    // Extract FileObject from KernelObject and keep it alive
    let file_arc = match file_obj {
        crate::object::KernelObject::File(file_ref) => file_ref,
        _ => {
            return Err(ElfLoaderError {
                message: "Invalid kernel object type for interpreter file".to_string(),
            });
        }
    };

    let file_object: &dyn crate::fs::FileObject = file_arc.as_ref();
    file_object
        .check_image_execution()
        .map_err(|reason| elf_error(&format!("interpreter {reason}")))?;

    // Step 2: Read ELF header data from file
    file_object
        .seek(crate::fs::SeekFrom::Start(0))
        .map_err(|e| ElfLoaderError {
            message: format!("Failed to seek to start of interpreter file: {:?}", e),
        })?;

    let interp_header = read_elf_header(file_object)?;

    // A process has one AT_BASE/AT_ENTRY handoff. Chaining interpreters would
    // require a separate contract; silently skipping the requested linker is invalid.
    if find_interpreter_path(&interp_header, file_object)?.is_some() {
        return Err(elf_error("Nested ELF interpreters are unsupported"));
    }
    let interp_needs_relocation = interp_header.e_type == ET_DYN;

    // Determine total span of PT_LOAD segments to avoid overlap
    let mut min_vaddr: u64 = u64::MAX;
    let mut max_end: u64 = 0;
    let mut align = image_page_size();
    for_each_program_header(&interp_header, file_object, |_i, ph| {
        if ph.p_type == PT_LOAD && ph.p_memsz != 0 {
            align = align.max(
                usize::try_from(ph.p_align)
                    .map_err(|_| elf_error("Interpreter alignment exceeds pointer width"))?,
            );
            if ph.p_vaddr < min_vaddr {
                min_vaddr = ph.p_vaddr;
            }
            let end = ph
                .p_vaddr
                .checked_add(ph.p_memsz)
                .ok_or_else(|| elf_error("Interpreter segment overflows"))?;
            if end > max_end {
                max_end = end;
            }
        }
        Ok(true)
    })?;

    if min_vaddr == u64::MAX {
        return Err(ElfLoaderError {
            message: "Interpreter has no PT_LOAD segments".to_string(),
        });
    }

    let min_vaddr = min_vaddr & !(align as u64 - 1);
    let span = usize::try_from(
        max_end
            .checked_sub(min_vaddr)
            .ok_or_else(|| elf_error("ELF interpreter range reversed"))?,
    )
    .map_err(|_| elf_error("ELF interpreter range exceeds pointer width"))?;
    let span_aligned = span
        .checked_add(align - 1)
        .ok_or_else(|| elf_error("ELF interpreter pages overflow"))?
        & !(align - 1);

    let interpreter_base_add = if interp_needs_relocation {
        let start = task
            .vm_manager
            .find_unmapped_area(span_aligned, align)
            .ok_or_else(|| elf_error("No unmapped area available for interpreter"))?
            as u64;
        start
            .checked_sub(min_vaddr)
            .ok_or_else(|| elf_error("Interpreter load bias cannot be represented"))?
    } else {
        0
    };
    let interpreter_owner = Arc::clone(&file_arc) as Arc<dyn MemoryMappingOps>;
    load_elf_segments_with_base(
        &interp_header,
        file_object,
        Some(&interpreter_owner),
        task,
        interpreter_base_add,
        ImageRole::Interpreter,
        if interp_header.e_type == ET_EXEC {
            fixed_image_page_size(&interp_header, file_object)?
        } else {
            PAGE_SIZE
        },
    )?;
    let entry = executable_entry(&interp_header, file_object, task, interpreter_base_add)?;
    Ok((entry, interpreter_base_add))
}

/// A fixed image explicitly linked at native page boundaries retains its
/// native PT_LOAD layout. PIEs and unaligned images use guest-page boundaries.
/// In particular, the installed bootstrap and fixed interpreter have separate
/// native text/data pages, including the last page of each segment.
fn fixed_image_page_size(
    header: &ElfHeader,
    file: &dyn FileObject,
) -> Result<usize, ElfLoaderError> {
    let native = image_page_size();
    if header.ei_osabi != ELFOSABI_SCARLET || native == PAGE_SIZE {
        return Ok(PAGE_SIZE);
    }
    let mut aligned = true;
    for_each_program_header(header, file, |_, ph| {
        if ph.p_type == PT_LOAD && ph.p_memsz != 0 {
            aligned = ph.p_align >= native as u64 && ph.p_vaddr.is_multiple_of(native as u64);
        }
        Ok(aligned)
    })?;
    Ok(if aligned { native } else { PAGE_SIZE })
}

/// Load all the program's segments at the selected bias.
fn load_elf_segments_with_base(
    header: &ElfHeader,
    file_obj: &dyn FileObject,
    mapping_owner: Option<&Arc<dyn MemoryMappingOps>>,
    task: &Task,
    base_address: u64,
    role: ImageRole,
    page_size: usize,
) -> Result<(), ElfLoaderError> {
    let mut extents = Vec::new();
    for_each_program_header(header, file_obj, |_i, ph| {
        if ph.p_type == PT_LOAD && ph.p_memsz != 0 {
            if ph.p_align > 1 && base_address % ph.p_align != 0 {
                return Err(elf_error("ELF load bias violates segment alignment"));
            }
            let segment_addr = base_address
                .checked_add(ph.p_vaddr)
                .ok_or_else(|| elf_error("ELF relocation overflows"))?;
            extents.push(segment_extent(ph, segment_addr, page_size)?);
        }
        Ok(true)
    })?;
    #[cfg(feature = "hosted")]
    if let Some(low) = extents
        .iter()
        .find(|extent| extent.start < crate::hosted::lowest_guest_address())
    {
        return Err(elf_error(&format!(
            "the image is linked at {:#x}, below {:#x}, the lowest address this host lets a guest use",
            low.start,
            crate::hosted::lowest_guest_address()
        )));
    }

    // A host page that is only partly mapped cannot be given to the guest
    // natively: every access to it would stop and be emulated. Where no other
    // segment or mapping shares the host page, the segment covers all of it,
    // as a kernel with that page size would map it.
    let granule = image_page_size();
    if granule > page_size {
        let mut widened = extents.clone();
        widen_to_host_pages(&mut widened, granule);
        for (extent, wide) in extents.iter_mut().zip(widened) {
            let free = |range: Range<usize>| {
                range
                    .step_by(PAGE_SIZE)
                    .all(|page| task.vm_manager.search_memory_map(page).is_none())
            };
            if free(wide.start..extent.start) && free(extent.end..wide.end) {
                *extent = wide;
            }
        }
    }

    // A segment can be mapped from the file only where no other segment
    // shares one of its pages.
    let alone: Vec<bool> = extents
        .iter()
        .enumerate()
        .map(|(index, extent)| {
            !extents.iter().enumerate().any(|(other, range)| {
                other != index && range.start < extent.end && extent.start < range.end
            })
        })
        .collect();
    let mut alone = alone.into_iter();
    // Adjacent guest VMAs can occupy different quarters of the same backing.
    let mut edge_pages = BTreeMap::new();
    let mut extents = extents.into_iter();
    for_each_program_header(header, file_obj, |_i, ph| {
        if ph.p_type == PT_LOAD && ph.p_memsz != 0 {
            let segment_addr = base_address + ph.p_vaddr;
            let extent = extents
                .next()
                .expect("PT_LOAD headers changed while loading");
            let owner = mapping_owner.filter(|_| alone.next() == Some(true));
            load_elf_segment_at_address(
                ph,
                file_obj,
                owner,
                task,
                segment_addr,
                extent,
                role,
                &mut edge_pages,
            )?;
        }
        Ok(true) // Continue iteration
    })?;

    #[cfg(feature = "hosted")]
    {
        hosted::record_instructions(header, file_obj, task, base_address)?;
        hosted::seal_static_relro(header, file_obj, task)?;
    }
    Ok(())
}

/// Validate the relocated entry against an actual executable PT_LOAD range.
fn executable_entry(
    header: &ElfHeader,
    file_obj: &dyn FileObject,
    task: &Task,
    base: u64,
) -> Result<u64, ElfLoaderError> {
    let entry = base
        .checked_add(header.e_entry)
        .ok_or_else(|| elf_error("ELF entry relocation overflows"))?;
    let address =
        usize::try_from(entry).map_err(|_| elf_error("ELF entry exceeds pointer width"))?;
    let mut executable_entry = false;
    for_each_program_header(header, file_obj, |_i, ph| {
        if ph.p_type == PT_LOAD && ph.p_flags & PF_X != 0 {
            let start = base
                .checked_add(ph.p_vaddr)
                .ok_or_else(|| elf_error("ELF relocation overflows"))?;
            let end = start
                .checked_add(ph.p_memsz)
                .ok_or_else(|| elf_error("ELF segment end overflows"))?;
            executable_entry |= start <= entry && entry < end;
        }
        Ok(true)
    })?;
    if !executable_entry || task.vm_manager.translate_to_kva(address).is_none() {
        return Err(elf_error("ELF entry is outside loaded executable segments"));
    }
    Ok(entry)
}

/// Locate the header table by its file range, not by assuming that the first
/// PT_LOAD begins at file offset zero or at the additive relocation bias.
fn program_headers_address(
    header: &ElfHeader,
    file: &dyn FileObject,
    task: &Task,
    base: u64,
) -> Result<u64, ElfLoaderError> {
    let end = header
        .e_phoff
        .checked_add(header.e_phnum as u64 * header.e_phentsize as u64)
        .ok_or_else(|| elf_error("Program-header file range overflows"))?;
    let mut address = None;
    for_each_program_header(header, file, |_, ph| {
        if ph.p_type == PT_LOAD && ph.p_offset <= header.e_phoff && end <= ph.p_offset + ph.p_filesz
        {
            address = Some(
                base.checked_add(ph.p_vaddr)
                    .and_then(|start| start.checked_add(header.e_phoff - ph.p_offset))
                    .ok_or_else(|| elf_error("Program-header address overflows"))?,
            );
            return Ok(false);
        }
        Ok(true)
    })?;
    match address {
        Some(address) => Ok(address),
        None => load_program_headers_into_memory(header, file, task),
    }
}

fn load_program_headers_into_memory(
    header: &ElfHeader,
    file_obj: &dyn FileObject,
    task: &Task,
) -> Result<u64, ElfLoaderError> {
    // Calculate total size of program headers
    let phdr_table_size = (header.e_phentsize as u64) * (header.e_phnum as u64);

    if phdr_table_size == 0 {
        return Err(ElfLoaderError {
            message: "No program headers to load".to_string(),
        });
    }

    let table_size = usize::try_from(phdr_table_size)
        .map_err(|_| elf_error("Program-header size exceeds pointer width"))?;
    let page_size = image_page_size();
    let page_aligned_size = table_size
        .checked_next_multiple_of(page_size)
        .ok_or_else(|| elf_error("Program-header mapping overflows"))?;
    let phdr_vaddr =
        task.vm_manager
            .find_unmapped_area(page_aligned_size, page_size)
            .ok_or_else(|| elf_error("No unmapped area for program headers"))? as u64;

    // Map memory for program headers (read-only for security)
    map_elf_segment(
        task,
        phdr_vaddr as usize,
        page_aligned_size,
        page_size,
        PF_R,
        &mut BTreeMap::new(),
    )
    .map_err(|e| ElfLoaderError {
        message: format!("Failed to map memory for program headers: {}", e),
    })?;

    // Read program headers from file
    file_obj
        .seek(SeekFrom::Start(header.e_phoff))
        .map_err(|e| ElfLoaderError {
            message: format!("Failed to seek to program headers: {:?}", e),
        })?;

    let mut phdr_data = vec![0u8; phdr_table_size as usize];
    read_exact(file_obj, &mut phdr_data)?;

    copy_to_elf_mapping(task, phdr_vaddr as usize, &phdr_data, false)?;
    Ok(phdr_vaddr)
}

fn copy_to_elf_mapping(
    task: &Task,
    mut vaddr: usize,
    mut data: &[u8],
    executable: bool,
) -> Result<(), ElfLoaderError> {
    while !data.is_empty() {
        let chunk = data.len().min(PAGE_SIZE - (vaddr & (PAGE_SIZE - 1)));
        let kaddr = task
            .vm_manager
            .translate_to_kva(vaddr)
            .ok_or_else(|| ElfLoaderError {
                message: format!(
                    "Failed to translate virtual address {:#x} for ELF loading",
                    vaddr
                ),
            })?;
        unsafe {
            core::ptr::copy_nonoverlapping(data.as_ptr(), kaddr as *mut u8, chunk);
        }
        if executable {
            crate::arch::sync_icache_for_execution(kaddr, chunk);
        }
        vaddr += chunk;
        data = &data[chunk..];
    }
    Ok(())
}

/// Map `extent` from `owner`, the image file, at `offset`, privately and
/// read-only; false when the file cannot be mapped so, leaving nothing
/// mapped, and the segment is then copied in.
#[cfg(not(feature = "hosted"))]
fn map_elf_file_segment(
    task: &Task,
    owner: &Arc<dyn MemoryMappingOps>,
    extent: Range<usize>,
    offset: usize,
    flags: u32,
) -> bool {
    use crate::object::capability::memory_mapping::MappingRequest;
    let length = extent.end - extent.start;
    let mut prot = 0;
    if flags & PF_R != 0 {
        prot |= VirtualMemoryPermission::Read as usize;
    }
    if flags & PF_X != 0 {
        prot |= VirtualMemoryPermission::Execute as usize;
    }
    let Ok(prepared) = owner.prepare_mapping(MappingRequest {
        offset,
        length,
        is_shared: false,
        permissions: prot,
        private_demand: true,
        allow_shorter: false,
    }) else {
        return false;
    };
    if prepared.length != length || prepared.info.is_some() {
        return false;
    }
    let mut permissions = prot;
    if task.task_type == TaskType::User {
        permissions |= VirtualMemoryPermission::User as usize;
    }
    let map = VirtualMemoryMap {
        vmarea: MemoryArea::new(extent.start, extent.end - 1),
        pmarea: crate::vm::vmem::PhysicalMemoryArea { start: 0, end: 0 },
        vm_start: extent.start,
        mapping_origin: crate::vm::vmem::MappingOrigin::new(),
        maximum_permissions: prepared.maximum_permissions,
        permissions,
        is_shared: false,
        memory_attribute: crate::vm::vmem::MemoryAttribute::Normal,
        owner: Some(prepared.owner.clone().unwrap_or_else(|| Arc::clone(owner))),
    };
    if task.vm_manager.add_memory_map(map).is_err() {
        return false;
    }
    prepared
        .notification
        .as_deref()
        .unwrap_or(owner.as_ref())
        .on_mapped(extent.start, 0, length, offset);
    true
}

fn map_elf_segment(
    task: &Task,
    vaddr: usize,
    size: usize,
    align: usize,
    flags: u32,
    edge_pages: &mut BTreeMap<usize, u64>,
) -> Result<(), &'static str> {
    // Ensure alignment is greater than zero
    if align == 0 {
        return Err("Alignment must be greater than zero");
    }

    // Ensure alignment is a power of 2 and at least PAGE_SIZE
    if !align.is_power_of_two() || align < PAGE_SIZE {
        return Err("Invalid alignment: must be power of 2 and at least PAGE_SIZE");
    }

    // Check if the size is valid (must be page-aligned for memory mapping)
    if size == 0 || size % PAGE_SIZE != 0 {
        return Err("Invalid size: must be non-zero and page-aligned");
    }

    let page_size = image_page_size();
    if !vaddr.is_multiple_of(PAGE_SIZE) {
        return Err("Unaligned ELF guest page");
    }

    // Convert flags to VirtualMemoryPermission
    let mut permissions = 0;
    if flags & PF_R != 0 {
        permissions |= VirtualMemoryPermission::Read as usize;
    }
    if flags & PF_W != 0 {
        permissions |= VirtualMemoryPermission::Write as usize;
    }
    if flags & PF_X != 0 {
        permissions |= VirtualMemoryPermission::Execute as usize;
    }
    if task.task_type == TaskType::User {
        permissions |= VirtualMemoryPermission::User as usize;
    }

    // Create memory area
    let end = vaddr.checked_add(size - 1).ok_or("ELF mapping overflows")?;
    if end >= crate::environment::USER_LOWER_CANONICAL_END {
        return Err("ELF mapping exceeds user address space");
    }
    let vmarea = MemoryArea { start: vaddr, end };

    // Check if the area is overlapping with existing mappings
    if let Some(_existing) = task.vm_manager.search_memory_map(vaddr) {
        // crate::println!("[ELF Loader] ERROR: Memory area {:#x}-{:#x} overlaps with existing mapping {:#x}-{:#x}",
        //     vaddr, vaddr + size - 1, existing.vmarea.start, existing.vmarea.end);
        return Err("Memory area overlaps with existing mapping");
    }

    // A large PT_LOAD must not require one physically contiguous allocation.
    // Re-executing Chromium can leave plenty of free memory but no single
    // contiguous extent large enough for its text segment.
    let mapping_origin = crate::vm::vmem::MappingOrigin::new();
    let mut next_vaddr = vaddr;
    let mut max_pages = 4096;
    while next_vaddr <= end {
        use crate::mem::page::ContiguousPages;
        let host_base = next_vaddr & !(page_size - 1);
        let offset = next_vaddr - host_base;
        let remaining = end - next_vaddr + 1;
        let (pm_start, chunk_size) = if offset != 0 || remaining < page_size {
            let base = match edge_pages.entry(host_base) {
                alloc::collections::btree_map::Entry::Occupied(page) => *page.get(),
                alloc::collections::btree_map::Entry::Vacant(slot) => {
                    let page = ContiguousPages::new_aligned(page_size / PAGE_SIZE, page_size)
                        .ok_or("Failed to allocate ELF boundary page")?;
                    let base = page.as_paddr();
                    task.page_allocations.write().push(page);
                    *slot.insert(base)
                }
            };
            (base + offset as u64, remaining.min(page_size - offset))
        } else {
            let granules = (remaining / page_size).min(max_pages / (page_size / PAGE_SIZE));
            let mut count = granules;
            let pages = loop {
                let pages = count * (page_size / PAGE_SIZE);
                let allocation = if page_size == PAGE_SIZE {
                    ContiguousPages::new(pages)
                } else {
                    ContiguousPages::new_aligned(pages, page_size)
                };
                if let Some(allocation) = allocation {
                    break allocation;
                }
                if count == 1 {
                    return Err("Failed to allocate memory");
                }
                count /= 2;
                max_pages = count * (page_size / PAGE_SIZE);
            };
            let base = pages.as_paddr();
            task.page_allocations.write().push(pages);
            (base, count * page_size)
        };
        let map = VirtualMemoryMap {
            vmarea: MemoryArea::new(next_vaddr, next_vaddr + chunk_size - 1),
            pmarea: crate::vm::vmem::PhysicalMemoryArea::new(
                pm_start,
                pm_start + chunk_size as u64 - 1,
            ),
            vm_start: vmarea.start,
            mapping_origin,
            maximum_permissions: usize::MAX,
            permissions,
            is_shared: false,
            memory_attribute: crate::vm::vmem::MemoryAttribute::Normal,
            owner: None,
        };
        task.vm_manager.add_memory_map(map)?;
        next_vaddr += chunk_size;
    }

    Ok(())
}

/// Build auxiliary vector for dynamic linking
pub fn build_auxiliary_vector(load_result: &LoadElfResult) -> alloc::vec::Vec<AuxVec> {
    let mut auxv = alloc::vec::Vec::new();

    // Program headers information
    auxv.push(AuxVec::new(AT_PHDR, load_result.program_headers.phdr_addr));
    auxv.push(AuxVec::new(AT_PHENT, load_result.program_headers.phdr_size));
    auxv.push(AuxVec::new(
        AT_PHNUM,
        load_result.program_headers.phdr_count,
    ));

    // System information
    auxv.push(AuxVec::new(AT_PAGESZ, load_result.page_size as u64));
    if let Some(capabilities) = crate::arch::user_cpu_capabilities() {
        auxv.push(AuxVec::new(AT_HWCAP, capabilities.hwcap));
        auxv.push(AuxVec::new(AT_HWCAP2, capabilities.hwcap2));
    }

    // Entry point of main program (not the interpreter)
    // For dynamic executables, AT_ENTRY should be the original program's entry point
    match &load_result.mode {
        ExecutionMode::Dynamic { .. } => {
            // For dynamic executables, use the original program's entry point
            if let Some(orig_entry) = load_result.original_entry_point {
                auxv.push(AuxVec::new(AT_ENTRY, orig_entry));
            }
        }
        ExecutionMode::Static => {
            // For static executables, entry point is load_result.entry_point
            auxv.push(AuxVec::new(AT_ENTRY, load_result.entry_point));
        }
    }

    // Base address of interpreter (if dynamically linked)
    if let Some(interp_base) = load_result.interpreter_base {
        auxv.push(AuxVec::new(AT_BASE, interp_base));
    }

    // Add UID/GID entries to prevent musl secure mode
    // Set all IDs to 0 (root) to make real and effective IDs equal
    // This prevents libc.secure from being set to true
    auxv.push(AuxVec::new(AT_UID, 0)); // Real user ID
    auxv.push(AuxVec::new(AT_EUID, 0)); // Effective user ID
    auxv.push(AuxVec::new(AT_GID, 0)); // Real group ID
    auxv.push(AuxVec::new(AT_EGID, 0)); // Effective group ID
    // Exec currently performs no set-ID/capability privilege transition. Bionic
    // requires this entry to exist, even when its value is zero; omission makes
    // libc abort before main. Revisit alongside credential-changing exec.
    auxv.push(AuxVec::new(AT_SECURE, 0));

    // TODO: Add more auxiliary vector entries as needed:
    // AT_RANDOM storage is added by the Linux ABI's exec-stack builder.
    // - AT_PLATFORM: Platform string

    // Terminate auxiliary vector
    auxv.push(AuxVec::new(AT_NULL, 0));

    auxv
}

/// Encode the selected ABI's word pairs, without exposing the in-kernel
/// representation or silently narrowing addresses in ELF32 auxiliary entries.
fn encode_auxiliary_vector(
    auxv: &[AuxVec],
    model: scarlet_abi::data_model::AbiDataModel,
) -> Result<alloc::vec::Vec<u8>, ElfLoaderError> {
    let word = model.word_width.bytes();
    let size = auxv
        .len()
        .checked_mul(2 * word)
        .ok_or_else(|| elf_error("Auxiliary vector size overflows"))?;
    let mut bytes = vec![0; size];
    for (index, entry) in auxv.iter().enumerate() {
        model
            .write_word(&mut bytes, index * 2 * word, entry.a_type)
            .and_then(|_| model.write_word(&mut bytes, (index * 2 + 1) * word, entry.a_val))
            .map_err(|_| elf_error("Auxiliary vector value exceeds ABI word width"))?;
    }
    Ok(bytes)
}

/// Return an executable path only when it names this exact VFS node in the
/// new process view. Environment exec may carry a file from another view;
/// neither its source pathname nor argv[0] identifies a target-view path.
fn native_executable_path(file: &dyn FileObject, task: &Task) -> Option<String> {
    let file = file
        .as_any()
        .downcast_ref::<crate::fs::vfs_v2::core::VfsFileObject>()?;
    let vfs = task.get_vfs()?;
    let path = vfs.build_absolute_path(file.get_vfs_entry(), file.get_mount_point());
    let (resolved, _) = vfs.resolve_path(&path).ok()?;
    let expected = file.get_vfs_entry().node();
    let actual = resolved.node();
    if expected.id() != actual.id()
        || !alloc::sync::Weak::ptr_eq(&expected.filesystem()?, &actual.filesystem()?)
    {
        return None;
    }
    Some(path)
}

/// Add the authoritative main-image handle for a native interpreter. The
/// caller is constructing an unpublished exec image with an exclusive handle
/// table. The interpreter owns AT_EXECFD, must seek to zero before reading,
/// and closes it after loading. CLOEXEC also prevents later exec leakage.
/// AT_EXECFN is optional origin metadata; it never replaces the held file.
pub(crate) fn setup_native_exec_stack(
    task: &Task,
    file: &crate::object::KernelObject,
    argv: &[&str],
    envp: &[&str],
    top: usize,
    load_result: &LoadElfResult,
) -> Result<(usize, usize), &'static str> {
    use crate::object::handle::{
        AccessMode, HandleMetadata, HandleTable, HandleType, SpecialSemantics,
    };
    let mut auxv = build_auxiliary_vector(load_result);
    let execfn = file
        .as_file()
        .and_then(|file| native_executable_path(file, task));
    let handle = if matches!(load_result.mode, ExecutionMode::Dynamic { .. }) {
        // Never consume a vacant standard-stream slot in the new image.
        let handle = (3..HandleTable::MAX_HANDLES as u32)
            .find(|handle| !task.handle_table.is_valid_handle(*handle))
            .ok_or("No handle available for executable handoff")?;
        task.handle_table.insert_exec_handle(
            handle,
            file.clone(),
            HandleMetadata {
                handle_type: HandleType::Regular,
                access_mode: AccessMode::ReadOnly,
                special_semantics: Some(SpecialSemantics::CloseOnExec),
            },
        )?;
        auxv.insert(auxv.len() - 1, AuxVec::new(AT_EXECFD, handle as u64));
        Some(handle)
    } else {
        None
    };
    let result = setup_native_stack(task, argv, envp, top, &auxv, execfn.as_deref()).and_then(
        |(sp, argv)| {
            task.vm_manager.record_process_entry_stack(sp)?;
            Ok((sp, argv))
        },
    );
    if result.is_err() {
        if let Some(handle) = handle {
            drop(task.handle_table.remove(handle));
        }
    }
    result
}

/// Construct one native process-start stack: argc, argv, NULL, envp, NULL,
/// auxv, then string storage. Metadata always uses native words and the stack
/// pointer is aligned to 16 bytes. RISC-V and AArch64 share this layout.
pub(crate) fn setup_native_stack(
    task: &Task,
    argv: &[&str],
    envp: &[&str],
    top: usize,
    auxv: &[AuxVec],
    execfn: Option<&str>,
) -> Result<(usize, usize), &'static str> {
    let mut auxv = auxv.to_vec();
    if execfn.is_some() {
        if auxv.last().map(|entry| entry.a_type) != Some(AT_NULL) {
            return Err("Native auxiliary vector is unterminated");
        }
        auxv.insert(auxv.len() - 1, AuxVec::new(AT_EXECFN, 0));
    }
    let model = scarlet_abi::data_model::AbiDataModel::NATIVE;
    let word = model.word_width.bytes();
    let mut aux_bytes =
        encode_auxiliary_vector(&auxv, model).map_err(|_| "Invalid native auxiliary vector")?;
    let strings_size = argv
        .iter()
        .chain(envp)
        .chain(execfn.iter())
        .try_fold(0usize, |size, string| {
            if string.as_bytes().contains(&0) {
                return None;
            }
            size.checked_add(string.len())?.checked_add(1)
        })
        .ok_or("Invalid or oversized process arguments")?;
    let pointer_bytes = argv
        .len()
        .checked_add(envp.len())
        .and_then(|n| n.checked_add(3))
        .and_then(|n| n.checked_mul(word))
        .ok_or("Process pointer arrays overflow")?;
    let metadata_size = pointer_bytes
        .checked_add(aux_bytes.len())
        .ok_or("Process metadata overflows")?;
    let total = metadata_size
        .checked_add(strings_size)
        .ok_or("Process stack size overflows")?;
    let start = top.checked_sub(total).ok_or("Process stack underflows")? & !15;
    let (stack_base, _) = task
        .vm_manager
        .user_mapping_bounds(top.checked_sub(1).ok_or("Empty process stack")?)
        .ok_or("Process stack is not mapped")?;
    if start < stack_base {
        return Err("Process arguments exceed stack mapping");
    }
    let mut bytes = vec![0; top - start];
    model
        .write_word(&mut bytes, 0, argv.len() as u64)
        .map_err(|_| "Invalid argument count")?;
    let mut pointer = word;
    let mut string_offset = metadata_size;
    for strings in [argv, envp] {
        for string in strings {
            model
                .write_word(&mut bytes, pointer, (start + string_offset) as u64)
                .map_err(|_| "Invalid process string address")?;
            bytes[string_offset..string_offset + string.len()].copy_from_slice(string.as_bytes());
            string_offset += string.len() + 1;
            pointer += word;
        }
        pointer += word; // Zero-filled argv/envp terminator.
    }
    if let Some(execfn) = execfn {
        bytes[string_offset..string_offset + execfn.len()].copy_from_slice(execfn.as_bytes());
        model
            .write_word(
                &mut aux_bytes,
                (auxv.len() - 2) * 2 * word + word,
                (start + string_offset) as u64,
            )
            .map_err(|_| "Invalid executable path address")?;
    }
    bytes[pointer..pointer + aux_bytes.len()].copy_from_slice(&aux_bytes);
    crate::library::std::usercopy::copy_to_user(task, start, &bytes)
        .map_err(|_| "Cannot write process stack")?;
    Ok((start, start + word))
}

#[cfg(test)]
mod tests;

/// The page-aligned addresses one PT_LOAD occupies at `segment_addr`.
fn segment_extent(
    ph: &ProgramHeader,
    segment_addr: u64,
    page_size: usize,
) -> Result<Range<usize>, ElfLoaderError> {
    let segment = usize::try_from(segment_addr)
        .map_err(|_| elf_error("ELF segment exceeds pointer width"))?;
    let size = usize::try_from(ph.p_memsz)
        .map_err(|_| elf_error("ELF segment size exceeds pointer width"))?;
    let page_offset = segment % page_size;
    let mapping_start = segment - page_offset;
    let mapping_end = size
        .checked_add(page_offset)
        .and_then(|size| size.checked_next_multiple_of(page_size))
        .and_then(|size| mapping_start.checked_add(size))
        .ok_or_else(|| elf_error("ELF page extent overflows"))?;
    if mapping_end > crate::environment::USER_LOWER_CANONICAL_END {
        return Err(elf_error("ELF mapping exceeds user address space"));
    }
    Ok(mapping_start..mapping_end)
}

/// Extend each extent to the `granule`-aligned pages around it, on each side
/// where no other extent reaches into that page.
fn widen_to_host_pages(extents: &mut [Range<usize>], granule: usize) {
    let original = extents.to_vec();
    let touches = |index: usize, range: Range<usize>| {
        original.iter().enumerate().any(|(other, extent)| {
            other != index && extent.start < range.end && range.start < extent.end
        })
    };
    for (index, extent) in extents.iter_mut().enumerate() {
        let start = extent.start & !(granule - 1);
        let Some(end) = extent.end.checked_next_multiple_of(granule) else {
            continue;
        };
        if !touches(index, start..extent.start) {
            extent.start = start;
        }
        if end <= crate::environment::USER_LOWER_CANONICAL_END && !touches(index, extent.end..end) {
            extent.end = end;
        }
    }
}

/// Load a single ELF segment into task memory over `extent`, which covers it.
fn load_elf_segment_at_address(
    ph: &ProgramHeader,
    file_obj: &dyn FileObject,
    mapping_owner: Option<&Arc<dyn MemoryMappingOps>>,
    task: &Task,
    segment_addr: u64,
    extent: Range<usize>,
    role: ImageRole,
    edge_pages: &mut BTreeMap<usize, u64>,
) -> Result<(), ElfLoaderError> {
    if ph.p_memsz == 0 {
        return Ok(());
    }
    let segment = usize::try_from(segment_addr)
        .map_err(|_| elf_error("ELF segment exceeds pointer width"))?;
    let size = usize::try_from(ph.p_memsz)
        .map_err(|_| elf_error("ELF segment size exceeds pointer width"))?;
    let file_size = usize::try_from(ph.p_filesz)
        .map_err(|_| elf_error("ELF file size exceeds pointer width"))?;
    if file_size > size {
        return Err(elf_error("ELF file data exceeds segment memory"));
    }
    let mapping_start = extent.start;
    let mapping_end = extent.end;
    let aligned_size = mapping_end - mapping_start;
    let align = usize::try_from(ph.p_align)
        .map_err(|_| elf_error("ELF alignment exceeds pointer width"))?
        .max(PAGE_SIZE);

    // Map segment with proper page alignment
    let flags = match role {
        ImageRole::DeferredMain => ph.p_flags & !PF_X,
        _ => ph.p_flags,
    };
    // A read-only segment that is all file data, page-aligned like its file
    // offset, maps the file's cached pages: only the pages the program
    // touches are read, none is copied.
    #[cfg(not(feature = "hosted"))]
    if let Some(owner) = mapping_owner
        && !matches!(role, ImageRole::DeferredMain)
        && ph.p_flags & PF_W == 0
        && file_size == size
        && mapping_start % PAGE_SIZE == 0
        && mapping_end % PAGE_SIZE == 0
        && image_page_size() == PAGE_SIZE
        && (segment - mapping_start) as u64 <= ph.p_offset
        && segment % PAGE_SIZE == (ph.p_offset % PAGE_SIZE as u64) as usize
        && map_elf_file_segment(
            task,
            owner,
            mapping_start..mapping_end,
            (ph.p_offset - (segment - mapping_start) as u64) as usize,
            flags,
        )
    {
        let old_brk = task.brk.load(Ordering::Relaxed);
        if !matches!(role, ImageRole::Interpreter)
            && (old_brk == usize::MAX || old_brk < mapping_end)
        {
            task.brk.store(
                mapping_end.next_multiple_of(image_page_size()),
                Ordering::Relaxed,
            );
        }
        if ph.p_flags & PF_X != 0 {
            task.text_size.fetch_add(aligned_size, Ordering::SeqCst);
        } else {
            task.data_size.fetch_add(aligned_size, Ordering::SeqCst);
        }
        return Ok(());
    }
    #[cfg(feature = "hosted")]
    let _ = mapping_owner;
    map_elf_segment(task, mapping_start, aligned_size, align, flags, edge_pages).map_err(|e| {
        ElfLoaderError {
            message: format!("Failed to map ELF segment at {:#x}: {:?}", mapping_start, e),
        }
    })?;

    // Copy file data to memory if there's any
    if ph.p_filesz > 0 {
        file_obj
            .seek(SeekFrom::Start(ph.p_offset))
            .map_err(|e| ElfLoaderError {
                message: format!("Failed to seek to segment data: {:?}", e),
            })?;
        let mut buffer = vec![0u8; 64 * 1024];
        let mut copied = 0usize;
        while copied < file_size {
            let chunk = (file_size - copied).min(buffer.len());
            read_exact(file_obj, &mut buffer[..chunk])?;
            copy_to_elf_mapping(task, segment + copied, &buffer[..chunk], flags & PF_X != 0)?;
            copied += chunk;
        }
    }

    let old_brk = task.brk.load(Ordering::Relaxed);
    if !matches!(role, ImageRole::Interpreter) && (old_brk == usize::MAX || old_brk < mapping_end) {
        task.brk.store(
            mapping_end.next_multiple_of(image_page_size()),
            Ordering::Relaxed,
        );
    }

    if ph.p_flags & PF_X != 0 {
        task.text_size.fetch_add(aligned_size, Ordering::SeqCst);
    } else if ph.p_flags & PF_W != 0 || ph.p_flags & PF_R != 0 {
        task.data_size.fetch_add(aligned_size, Ordering::SeqCst);
    }
    Ok(())
}
