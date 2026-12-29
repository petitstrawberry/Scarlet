use crate::arch::registers::IntRegisters;

#[derive(Debug, Clone, Copy)]
pub struct Segment {
    pub selector: u16,
    pub base: u64,
    pub limit: u32,
    /// In the format of the VMCS.
    pub access_rights: u32,
}

impl Segment {
    const fn reset(access_rights: u32) -> Self {
        Self { selector: 0, base: 0, limit: 0xffff, access_rights }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct DescriptorTable {
    pub base: u64,
    pub limit: u32,
}

/// The registers of a guest, with the values that the guest sees.
#[derive(Debug, Clone)]
pub struct GuestVcpu {
    pub iregs: IntRegisters,
    pub rsp: u64,
    pub rip: u64,
    pub rflags: u64,

    pub cr0: u64,
    pub cr3: u64,
    pub cr4: u64,
    pub efer: u64,

    pub es: Segment,
    pub cs: Segment,
    pub ss: Segment,
    pub ds: Segment,
    pub fs: Segment,
    pub gs: Segment,
    pub ldtr: Segment,
    pub tr: Segment,
    pub gdtr: DescriptorTable,
    pub idtr: DescriptorTable,
}

impl GuestVcpu {
    /// The state out of reset.
    pub fn new() -> Self {
        let data = Segment::reset(0x93);
        let table = DescriptorTable { base: 0, limit: 0xffff };
        Self {
            iregs: IntRegisters::new(),
            rsp: 0,
            rip: 0xfff0,
            rflags: 0x2,
            cr0: 0x6000_0010,
            cr3: 0,
            cr4: 0,
            efer: 0,
            es: data,
            cs: Segment { selector: 0xf000, base: 0xffff_0000, ..Segment::reset(0x9b) },
            ss: data,
            ds: data,
            fs: data,
            gs: data,
            ldtr: Segment::reset(0x82),
            tr: Segment::reset(0x8b),
            gdtr: table,
            idtr: table,
        }
    }

    pub fn reset(&mut self) {
        *self = Self::new();
    }
}