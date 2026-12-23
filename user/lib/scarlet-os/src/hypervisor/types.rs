//! Shared types for Type-2 hypervisor (userspace)
//!
//! Mirror of kernel types in `kernel/src/hypervisor/types.rs`.

#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum VcpuExitReason {
    #[default]
    Unknown = 0,
    Io = 1,
    MmioRead = 2,
    MmioWrite = 3,
    Hlt = 4,
    Shutdown = 5,
    FailEntry = 6,
    InternalError = 7,
    FirmwareCall = 8,
    VirtualInstruction = 9,
    IllegalInstruction = 10,
    Breakpoint = 11,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct MmioInfo {
    pub address: u64,
    pub data: u64,
    pub reg: u32,
    pub size: u8,
    pub is_write: bool,
    /// How a read fills the rest of its register: see [`Self::loaded`].
    pub extend: u8,
    pub _padding: u8,
}

const _: () = {
    assert!(core::mem::size_of::<MmioInfo>() == 24);
    assert!(core::mem::align_of::<MmioInfo>() == 8);
    assert!(core::mem::offset_of!(MmioInfo, address) == 0);
    assert!(core::mem::offset_of!(MmioInfo, data) == 8);
    assert!(core::mem::offset_of!(MmioInfo, reg) == 16);
    assert!(core::mem::offset_of!(MmioInfo, size) == 20);
    assert!(core::mem::offset_of!(MmioInfo, is_write) == 21);
    assert!(core::mem::offset_of!(MmioInfo, extend) == 22);
};

impl MmioInfo {
    pub fn is_write(&self) -> bool {
        self.is_write
    }

    /// The value that the register `reg` gets from a read that found `data`.
    pub fn loaded(&self, data: u64) -> u64 {
        const SIGN_64: u8 = 1;
        const SIGN_32: u8 = 2;
        let unused = 64 - u32::from(self.size.clamp(1, 8)) * 8;
        let sign_extended = ((data << unused) as i64 >> unused) as u64;
        match self.extend {
            SIGN_64 => sign_extended,
            SIGN_32 => sign_extended & 0xffff_ffff,
            _ => data << unused >> unused,
        }
    }
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct InstructionInfo {
    pub inst: u32,
    pub inst_len: u8,
    pub has_inst: bool,
    pub _padding: [u8; 6],
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct VcpuExit {
    pub reason: VcpuExitReason,
    pub epc: u64,
    pub mmio: MmioInfo,
    pub inst: InstructionInfo,
    pub fail_code: u64,
}

impl Default for VcpuExit {
    fn default() -> Self {
        Self {
            reason: VcpuExitReason::Unknown,
            epc: 0,
            mmio: MmioInfo::default(),
            inst: InstructionInfo::default(),
            fail_code: 0,
        }
    }
}
