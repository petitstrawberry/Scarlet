//! Hypervisor.framework: one VM per process whose vCPUs run guest code.
//!
//! These are thin wrappers over the C API. A vCPU belongs to the thread that
//! created it: every call but [`kick`] must come from that thread, which
//! [`Vcpu`] enforces by being neither `Send` nor `Sync`.

use std::{ffi::c_void, io, marker::PhantomData};

#[repr(C)]
#[derive(Clone, Copy)]
struct ExceptionInfo {
    syndrome: u64,
    virtual_address: u64,
    physical_address: u64,
}

#[repr(C)]
struct ExitInfo {
    reason: u32,
    exception: ExceptionInfo,
}

#[link(name = "Hypervisor", kind = "framework")]
unsafe extern "C" {
    fn hv_vm_config_create() -> *mut c_void;
    fn hv_vm_config_get_max_ipa_size(bits: *mut u32) -> i32;
    fn hv_vm_config_set_ipa_size(config: *mut c_void, bits: u32) -> i32;
    fn hv_vm_create(config: *mut c_void) -> i32;
    fn hv_vm_map(addr: *mut c_void, ipa: u64, size: usize, flags: u64) -> i32;
    fn hv_vm_unmap(ipa: u64, size: usize) -> i32;
    fn hv_vcpu_create(vcpu: *mut u64, exit: *mut *const ExitInfo, config: *mut c_void) -> i32;
    fn hv_vcpu_destroy(vcpu: u64) -> i32;
    fn hv_vcpu_run(vcpu: u64) -> i32;
    fn hv_vcpus_exit(vcpus: *const u64, count: u32) -> i32;
    fn hv_vcpu_get_reg(vcpu: u64, reg: u32, value: *mut u64) -> i32;
    fn hv_vcpu_set_reg(vcpu: u64, reg: u32, value: u64) -> i32;
    fn hv_vcpu_get_sys_reg(vcpu: u64, reg: u16, value: *mut u64) -> i32;
    fn hv_vcpu_set_sys_reg(vcpu: u64, reg: u16, value: u64) -> i32;
    fn hv_vcpu_get_simd_fp_reg(vcpu: u64, reg: u32, value: *mut u128) -> i32;
    fn hv_vcpu_set_vtimer_offset(vcpu: u64, offset: u64) -> i32;
    // Takes its 128-bit value in q0; see set_simd_fp_reg.
    fn hv_vcpu_set_simd_fp_reg();
}

/// `hv_vcpu_set_simd_fp_reg(vcpu, reg, *value)`: Rust cannot yet pass a SIMD
/// vector by value through FFI, so load it into q0 and tail-call.
#[unsafe(naked)]
unsafe extern "C" fn set_simd_fp_reg(vcpu: u64, reg: u32, value: *const u128) -> i32 {
    std::arch::naked_asm!("ldr q0, [x2]", "b {set}", set = sym hv_vcpu_set_simd_fp_reg)
}

fn check(what: &str, status: i32) -> io::Result<()> {
    if status == 0 {
        Ok(())
    } else {
        Err(io::Error::other(format!("{what} failed: {status:#x}")))
    }
}

/// General registers, as `hv_reg_t` numbers them.
pub mod reg {
    pub const X0: u32 = 0;
    pub const PC: u32 = 31;
    pub const FPCR: u32 = 32;
    pub const FPSR: u32 = 33;
    pub const CPSR: u32 = 34;
}

/// System registers, as `hv_sys_reg_t` numbers them.
pub mod sys {
    pub const SCTLR_EL1: u16 = 0xc080;
    pub const CPACR_EL1: u16 = 0xc082;
    pub const TTBR0_EL1: u16 = 0xc100;
    pub const TTBR1_EL1: u16 = 0xc101;
    pub const TCR_EL1: u16 = 0xc102;
    pub const SPSR_EL1: u16 = 0xc200;
    pub const ELR_EL1: u16 = 0xc201;
    pub const SP_EL0: u16 = 0xc208;
    pub const ESR_EL1: u16 = 0xc290;
    pub const FAR_EL1: u16 = 0xc300;
    pub const MAIR_EL1: u16 = 0xc510;
    pub const VBAR_EL1: u16 = 0xc600;
    pub const CNTKCTL_EL1: u16 = 0xc708;
    pub const TPIDR_EL0: u16 = 0xde82;
    pub const SP_EL1: u16 = 0xe208;
}

unsafe extern "C" {
    fn mach_absolute_time() -> u64;
    fn mach_timebase_info(info: *mut [u32; 2]) -> i32;
}

/// The host's counter, which a vCPU whose virtual timer offset is 0 reads as
/// CNTVCT_EL0.
pub fn host_counter() -> u64 {
    // SAFETY: a plain C call.
    unsafe { mach_absolute_time() }
}

/// The counter's period as a fraction of a nanosecond: (numerator, denominator).
pub fn host_timebase() -> (u32, u32) {
    let mut info = [0u32; 2];
    // SAFETY: a plain C call writing two words.
    unsafe { mach_timebase_info(&mut info) };
    (info[0], info[1])
}

/// Create this process's VM with the largest intermediate physical address
/// space the host offers, and return its width in bits.
pub fn create_vm() -> io::Result<u32> {
    let mut bits = 0;
    // SAFETY: plain C calls; the config object is only passed to hv_vm_create.
    unsafe {
        check(
            "hv_vm_config_get_max_ipa_size",
            hv_vm_config_get_max_ipa_size(&mut bits),
        )?;
        let config = hv_vm_config_create();
        if config.is_null() {
            return Err(io::Error::other("hv_vm_config_create failed"));
        }
        check(
            "hv_vm_config_set_ipa_size",
            hv_vm_config_set_ipa_size(config, bits),
        )?;
        check("hv_vm_create", hv_vm_create(config))?;
    }
    Ok(bits)
}

/// Map `len` bytes of this process at `host` into the VM at `ipa`, readable,
/// writable and executable.
///
/// # Safety
/// The host range must stay mapped for as long as the VM may use it.
pub unsafe fn map(host: *mut c_void, ipa: u64, len: usize) -> io::Result<()> {
    const READ_WRITE_EXECUTE: u64 = 0b111;
    // SAFETY: the caller keeps the range live.
    check("hv_vm_map", unsafe {
        hv_vm_map(host, ipa, len, READ_WRITE_EXECUTE)
    })
}

/// Remove `len` bytes at `ipa` from the VM.
pub fn unmap(ipa: u64, len: usize) -> io::Result<()> {
    // SAFETY: a plain C call on the VM's own address space.
    check("hv_vm_unmap", unsafe { hv_vm_unmap(ipa, len) })
}

/// Stop vCPU `id` from any thread: its current run returns, or if it is not
/// running, its next one returns at once.
pub fn kick(id: u64) {
    // SAFETY: a plain C call on one vCPU identifier.
    unsafe { hv_vcpus_exit(&id, 1) };
}

/// Why [`Vcpu::run`] returned.
#[derive(Clone, Copy, Debug)]
pub enum Exit {
    /// [`kick`] stopped it.
    Canceled,
    /// The guest took an exception to EL2; `syndrome` is its ESR_EL2.
    Exception {
        syndrome: u64,
        address: u64,
        ipa: u64,
    },
    /// The guest's virtual timer fired.
    VirtualTimer,
    Unknown,
}

/// A vCPU of this process's VM, owned by the thread that created it.
pub struct Vcpu {
    id: u64,
    exit: *const ExitInfo,
    _thread: PhantomData<*const ()>,
}

impl Vcpu {
    pub fn create() -> io::Result<Self> {
        let mut id = 0;
        let mut exit = core::ptr::null();
        // SAFETY: both out-pointers are valid; a null config is the default.
        check("hv_vcpu_create", unsafe {
            hv_vcpu_create(&mut id, &mut exit, core::ptr::null_mut())
        })?;
        Ok(Self {
            id,
            exit,
            _thread: PhantomData,
        })
    }

    /// The identifier [`kick`] takes.
    pub fn id(&self) -> u64 {
        self.id
    }

    pub fn run(&mut self) -> io::Result<Exit> {
        // SAFETY: this thread owns the vCPU; the exit record lives as long.
        unsafe {
            check("hv_vcpu_run", hv_vcpu_run(self.id))?;
            let exit = &*self.exit;
            Ok(match exit.reason {
                0 => Exit::Canceled,
                1 => Exit::Exception {
                    syndrome: exit.exception.syndrome,
                    address: exit.exception.virtual_address,
                    ipa: exit.exception.physical_address,
                },
                2 => Exit::VirtualTimer,
                _ => Exit::Unknown,
            })
        }
    }

    pub fn reg(&self, reg: u32) -> u64 {
        let mut value = 0;
        // SAFETY: this thread owns the vCPU.
        unsafe { hv_vcpu_get_reg(self.id, reg, &mut value) };
        value
    }

    pub fn set_reg(&mut self, reg: u32, value: u64) {
        // SAFETY: this thread owns the vCPU.
        unsafe { hv_vcpu_set_reg(self.id, reg, value) };
    }

    pub fn sys_reg(&self, reg: u16) -> u64 {
        let mut value = 0;
        // SAFETY: this thread owns the vCPU.
        unsafe { hv_vcpu_get_sys_reg(self.id, reg, &mut value) };
        value
    }

    pub fn set_sys_reg(&mut self, reg: u16, value: u64) -> io::Result<()> {
        // SAFETY: this thread owns the vCPU.
        check("hv_vcpu_set_sys_reg", unsafe {
            hv_vcpu_set_sys_reg(self.id, reg, value)
        })
    }

    pub fn simd(&self, index: u32) -> u128 {
        let mut value = 0u128;
        // SAFETY: this thread owns the vCPU; the register is 16 plain bytes.
        unsafe { hv_vcpu_get_simd_fp_reg(self.id, index, &mut value) };
        value
    }

    /// Make the guest's CNTVCT_EL0 read the host counter less `offset`.
    pub fn set_vtimer_offset(&mut self, offset: u64) -> io::Result<()> {
        // SAFETY: this thread owns the vCPU.
        check("hv_vcpu_set_vtimer_offset", unsafe {
            hv_vcpu_set_vtimer_offset(self.id, offset)
        })
    }

    pub fn set_simd(&mut self, index: u32, value: u128) {
        // SAFETY: this thread owns the vCPU; the value outlives the call.
        unsafe { set_simd_fp_reg(self.id, index, &value) };
    }
}

impl Drop for Vcpu {
    fn drop(&mut self) {
        // SAFETY: this thread owns the vCPU and nothing uses it afterwards.
        unsafe { hv_vcpu_destroy(self.id) };
    }
}
