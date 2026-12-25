//! Host-specific kernel platform setup.

pub(crate) mod cpu;
pub(crate) mod execution;
pub(crate) mod file_mapping;
pub(crate) mod interrupts;
mod memory;
#[cfg(target_os = "ios")]
pub(crate) mod signed_exec;

#[cfg(target_os = "ios")]
pub use execution::in_process::install_signed_text;
pub use interrupts::raise_external as raise_external_interrupt;
#[cfg(target_os = "ios")]
pub use signed_exec::register_signed_image;

use alloc::sync::Arc;
use core::ffi::c_void;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::{
    environment::MAX_NUM_CPUS,
    random::{EntropySource, RandomManager},
};

pub const DEFAULT_VCPUS: usize = if cfg!(target_os = "ios") { 1 } else { 4 };

/// How a hosted kernel runs guest code. It is chosen once, in [`prepare`],
/// and holds for the life of the instance.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExecutionBackend {
    /// One worker process per address space runs the guest's rewritten text
    /// natively; traps reach the kernel as host signals.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    Workers,
    /// Guest text runs on the kernel's own carrier thread.
    #[cfg(target_os = "ios")]
    InProcess,
    /// Guest EL0 code runs on Hypervisor.framework vCPUs; its exceptions
    /// return to the kernel on the same thread (#710).
    #[cfg(target_os = "macos")]
    Hvf,
    /// Guest code runs in address spaces of the Scarlet kernel below, on the
    /// kernel's own threads; its traps return there.
    #[cfg(target_os = "scarlet")]
    HostSpace,
}

static EXECUTION_BACKEND: std::sync::OnceLock<ExecutionBackend> = std::sync::OnceLock::new();

/// The backend [`prepare`] chose, if it has run.
pub(crate) fn chosen_execution_backend() -> Option<ExecutionBackend> {
    EXECUTION_BACKEND.get().copied()
}

/// The host wrote guest code. Under Hypervisor.framework every vCPU
/// invalidates its own instruction cache before it next runs guest code, so
/// there is nothing to do by address: returns whether that is the case.
#[cfg(target_os = "macos")]
pub(crate) fn guest_code_changed() -> bool {
    if EXECUTION_BACKEND.get() == Some(&ExecutionBackend::Hvf) {
        execution::hvf::code_changed();
        return true;
    }
    false
}

/// The backend [`prepare`] chose.
pub fn execution_backend() -> ExecutionBackend {
    *EXECUTION_BACKEND
        .get()
        .expect("The hosted execution backend is chosen in prepare")
}

/// Choose how guests run, once the RAM arena exists. On macOS that is
/// Hypervisor.framework when this process may use it (it needs the
/// `com.apple.security.hypervisor` entitlement), otherwise workers;
/// `SCARLET_HOSTED_BACKEND=hvf` or `=workers` insists on one.
fn choose_execution_backend() -> Result<ExecutionBackend, &'static str> {
    #[cfg(target_os = "ios")]
    return Ok(ExecutionBackend::InProcess);
    #[cfg(target_os = "linux")]
    return Ok(ExecutionBackend::Workers);
    #[cfg(target_os = "scarlet")]
    return Ok(ExecutionBackend::HostSpace);
    #[cfg(target_os = "macos")]
    {
        let requested = std::env::var("SCARLET_HOSTED_BACKEND");
        let backend = match requested.as_deref() {
            Ok("workers") => ExecutionBackend::Workers,
            Ok("hvf") => {
                execution::hvf::initialize()?;
                ExecutionBackend::Hvf
            }
            Ok(_) => return Err("SCARLET_HOSTED_BACKEND must be hvf or workers"),
            Err(_) => match execution::hvf::initialize() {
                Ok(()) => ExecutionBackend::Hvf,
                Err(reason) => {
                    std::eprintln!("scarlet: Hypervisor.framework is unavailable ({reason})");
                    ExecutionBackend::Workers
                }
            },
        };
        std::eprintln!(
            "scarlet: guests run {}",
            match backend {
                ExecutionBackend::Hvf => "on Hypervisor.framework vCPUs",
                _ => "in worker processes",
            }
        );
        Ok(backend)
    }
}

/// The counter guest user code reads, where it reads the host's: a
/// Hypervisor.framework vCPU's CNTVCT_EL0, whose virtual timer offset is 0.
/// The kernel's monotonic clock is the host's, so it follows the counter
/// by the host's timebase.
pub(crate) fn user_counter() -> Option<crate::time::user_clock::UserCounter> {
    #[cfg(target_os = "macos")]
    if chosen_execution_backend() == Some(ExecutionBackend::Hvf) {
        use scarlet_hosted_runtime::hvf::{host_counter, host_timebase};
        let (numerator, denominator) = host_timebase();
        let before = host_counter();
        let nanoseconds = crate::arch::timer::get_time();
        let after = host_counter();
        return Some(crate::time::user_clock::UserCounter {
            counter: before + (after - before) / 2,
            multiplier: ((u128::from(numerator) << 32) / u128::from(denominator)) as u64,
            nanoseconds,
        });
    }
    // A guest reads the hardware's counter, as this process does.
    #[cfg(target_os = "scarlet")]
    {
        let (before, multiplier) = crate::arch::timer::host_counter();
        let nanoseconds = crate::arch::timer::get_time();
        let (after, _) = crate::arch::timer::host_counter();
        return Some(crate::time::user_clock::UserCounter {
            counter: before + (after - before) / 2,
            multiplier,
            nanoseconds,
        });
    }
    #[cfg(not(target_os = "scarlet"))]
    None
}

/// The lowest address a guest image can be loaded at. A worker runs a guest
/// at its own addresses in a host process, and Darwin keeps the first 4 GiB
/// of every arm64 process for `__PAGEZERO` (a process with less is killed),
/// so there an image linked below that cannot run. A Hypervisor.framework
/// guest has its own page tables: as on Linux (mmap_min_addr), only the
/// first 64 KiB stay unmapped.
pub(crate) fn lowest_guest_address() -> usize {
    #[cfg(target_os = "macos")]
    if EXECUTION_BACKEND.get() == Some(&ExecutionBackend::Hvf) {
        return 0x1_0000;
    }
    if cfg!(target_vendor = "apple") {
        0x1_0000_0000
    } else if cfg!(target_os = "scarlet") {
        0x1_0000
    } else {
        0
    }
}

/// Minimum protection granule available to a hosted native executable: the
/// host's page for workers, Scarlet's own (4 KiB) on Hypervisor.framework,
/// whose stage-1 tables use a 4 KiB granule.
pub(crate) fn executable_page_size() -> usize {
    #[cfg(target_os = "macos")]
    if EXECUTION_BACKEND.get() == Some(&ExecutionBackend::Hvf) {
        return crate::environment::PAGE_SIZE;
    }
    scarlet_hosted_runtime::ram::host_page_size()
        .ok()
        .filter(|size| *size >= crate::environment::PAGE_SIZE)
        .expect("Invalid hosted executable page size")
}

/// The BSP thread's ownership of its logical CPU and the initialized kernel.
pub struct Platform {
    _bsp: cpu::CpuBinding,
    cpu_count: usize,
    aps_started: bool,
}

impl Platform {
    /// Enter the common kernel boot path with the BSP's initramfs and devices.
    pub fn boot(mut self, initramfs: &[u8], cmdline: &str, devices: crate::DeviceSource) -> ! {
        let area = crate::vm::vmem::MemoryArea::from_ptr(initramfs.as_ptr(), initramfs.len())
            .expect("Invalid initramfs range");
        crate::sched::scheduler::register_boot_cpu(0);
        crate::start_prepared_kernel(crate::PreparedBoot {
            cpu_id: 0,
            cpu_count: self.cpu_count,
            cmdline,
            device_source: devices,
            initramfs: Some(area),
            probe_buses: || {},
            seed_wall_clock: || {},
            probe_secondary_cpus: None,
            start_secondary_cpus: || {
                self.start_secondary_cpus()
                    .expect("Cannot start secondary vCPUs")
            },
        })
    }

    pub fn cpu_count(&self) -> usize {
        self.cpu_count
    }

    /// Bring up the secondary vCPUs after the BSP has claimed its first Task.
    /// No AP enters a Task until all configured CPUs have initialized their
    /// per-CPU interrupt controller, timer, and scheduler.
    pub fn start_secondary_cpus(&mut self) -> Result<(), &'static str> {
        use crate::sched::scheduler::{current_task_id, scheduler_ready, task_capacity_snapshot};

        if self.aps_started || !scheduler_ready(0) || current_task_id(0).is_none() {
            return Err("Secondary vCPUs require a claimed BSP Task and a single release");
        }

        let capacity = task_capacity_snapshot();
        let secondary_count = self.cpu_count - 1;
        if capacity.active_kernel + capacity.pending_kernel + secondary_count
            > capacity.limits.max_kernel
        {
            return Err("Task capacity cannot accommodate all secondary idle Tasks");
        }
        scarlet_hosted_runtime::smp::start_secondaries(
            1..self.cpu_count,
            cpu::CpuBinding::bind,
            prepare_secondary,
            |next| crate::enter_first_task(Some(next)),
        )?;
        self.aps_started = true;
        Ok(())
    }
}

fn prepare_secondary(cpu_id: usize) -> Result<usize, &'static str> {
    crate::interrupt::InterruptManager::global().init_controllers_for_cpu(cpu_id as u32);
    crate::timer::get_kernel_timer().init(cpu_id);
    crate::interrupt::enable_cpu_interrupts();
    crate::prepare_secondary_scheduler(cpu_id)
        .ok_or("Secondary scheduler did not claim an initial Task")
}

/// Initialize the host allocator boundary, vCPU identity, PMM, and initcalls.
pub fn prepare(cpu_count: usize, ram_bytes: usize) -> Result<Platform, &'static str> {
    if !(1..=MAX_NUM_CPUS).contains(&cpu_count) {
        return Err("Hosted vCPU count is outside Scarlet's supported range");
    }
    #[cfg(target_os = "ios")]
    if cpu_count != 1 {
        return Err("iOS hosted Scarlet requires one vCPU");
    }
    #[cfg(target_os = "linux")]
    if scarlet_hosted_runtime::ram::host_page_size().ok() != Some(crate::environment::PAGE_SIZE) {
        return Err("AArch64 Linux hosted Scarlet requires a 4 KiB host page size");
    }
    if EXECUTION_BACKEND.get().is_some() {
        return Err("A hosted instance is prepared once");
    }
    let bsp = cpu::CpuBinding::bind(0)?;
    let area = memory::initialize(ram_bytes)?;
    crate::mem::pmm::add_region(area)?;
    let backend = choose_execution_backend()?;
    EXECUTION_BACKEND
        .set(backend)
        .map_err(|_| "A hosted instance is prepared once")?;
    interrupts::initialize(cpu_count)?;
    seed_wall_clock()?;
    RandomManager::register_entropy_source(Arc::new(HostEntropy));
    crate::initcall::early::early_initcall_call();
    crate::initcall::driver::driver_initcall_call();
    #[cfg(target_os = "ios")]
    execution::in_process::prepare()?;
    Ok(Platform {
        _bsp: bsp,
        cpu_count,
        aps_started: false,
    })
}

fn seed_wall_clock() -> Result<(), &'static str> {
    let before = crate::time::current_time_ns();
    let utc = SystemTime::now();
    let after = crate::time::current_time_ns();
    let elapsed = utc
        .duration_since(UNIX_EPOCH)
        .map_err(|_| "Host clock predates the Unix epoch")?;
    let unix_ns =
        u64::try_from(elapsed.as_nanos()).map_err(|_| "Host clock exceeds the wall clock range")?;
    crate::time::initialize_wall_clock_from_rtc_sample(unix_ns, before, after)
}

struct HostEntropy;

#[cfg(not(target_os = "scarlet"))]
unsafe extern "C" {
    fn arc4random_buf(buffer: *mut c_void, size: usize);
}

impl EntropySource for HostEntropy {
    fn name(&self) -> &'static str {
        "host system entropy"
    }

    fn read_entropy(&self, buffer: &mut [u8]) -> usize {
        #[cfg(target_os = "scarlet")]
        return scarlet_hosted_runtime::scarlet::random(buffer);
        #[cfg(not(target_os = "scarlet"))]
        if !buffer.is_empty() {
            // SAFETY: The caller supplies writable storage for the entire length.
            unsafe { arc4random_buf(buffer.as_mut_ptr().cast(), buffer.len()) };
        }
        #[cfg(not(target_os = "scarlet"))]
        buffer.len()
    }

    fn is_available(&self) -> bool {
        true
    }
}

pub(crate) use memory::{SHARED_OBJECT_LIMIT, SharedBacking, alias_for, logical_address, ram_area};

/// Load a guest executable through the existing ELF loader and fault its
/// entry page into the software mapping table. This leaves it parked.
pub fn inspect_executable(
    vfs: alloc::sync::Arc<crate::fs::vfs_v2::manager::VfsManager>,
    path: &str,
) -> Result<u64, alloc::string::String> {
    use crate::{
        environment::PAGE_SIZE,
        object::capability::memory_mapping::{AccessKind, AccessOp},
        vm::vmem::{MemoryAttribute, VirtualMemoryPermission},
    };
    use alloc::{format, string::ToString};

    let object = vfs
        .open(path, 0)
        .map_err(|error| format!("{path}: {error:?}"))?;
    let file = object
        .as_file()
        .ok_or_else(|| format!("{path}: expected a file"))?;
    let task = crate::task::new_user_task(path.to_string(), 0);
    task.init();
    *task.vfs.write() = Some(vfs);
    let entry = crate::task::elf_loader::load_elf_into_task(file, &task)
        .map_err(|error| format!("{path}: {error:?}"))?;
    let address = usize::try_from(entry).map_err(|_| format!("{path}: invalid entry address"))?;
    task.vm_manager
        .lazy_map_page_with(AccessKind {
            op: AccessOp::Instruction,
            vaddr: address,
            size: Some(4),
        })
        .map_err(|error| format!("{path}: {error}"))?;
    let mut root = task
        .vm_manager
        .get_root_page_table()
        .ok_or("Missing hosted page table")?;
    let page_base = address & !(PAGE_SIZE - 1);
    let entry_page = root
        .resident_pages()
        .into_iter()
        .find_map(|(vaddr, page)| (vaddr == page_base).then_some(page))
        .ok_or("Entry page was not published")?;
    if !VirtualMemoryPermission::Execute.contained_in(entry_page.permissions)
        || entry_page.memory_attribute != MemoryAttribute::Normal
        || alias_for(entry_page.paddr).is_none()
    {
        return Err("Entry page lacks executable shared backing".into());
    }
    Ok(entry)
}
