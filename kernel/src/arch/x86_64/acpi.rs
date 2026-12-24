//! What the kernel needs to know from the ACPI tables.
//!
//! The tables are only mapped in the bootloader's address space, so the boot
//! code copies the facts out of them. There is no AML interpreter.

use alloc::{vec, vec::Vec};

use crate::device::platform::PlatformDeviceInfo;
use crate::device::platform::resource::{PlatformDeviceResource, PlatformDeviceResourceType};
use crate::sync::Once;

pub const MAX_IOAPICS: usize = 16;
pub const ISA_IRQS: usize = 16;

/// How an interrupt line signals.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Trigger {
    pub level: bool,
    pub active_low: bool,
}

impl Trigger {
    pub const ISA: Self = Self {
        level: false,
        active_low: false,
    };
    pub const PCI: Self = Self {
        level: true,
        active_low: true,
    };

    /// Decode the flags of an interrupt source override on the ISA bus.
    fn from_mps_flags(flags: u16) -> Self {
        Self {
            active_low: flags & 0b11 == 0b11,
            level: flags >> 2 & 0b11 == 0b11,
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct IoApic {
    pub address: u64,
    /// Global system interrupt of its first input.
    pub gsi_base: u32,
}

/// Where an ISA interrupt arrives.
#[derive(Clone, Copy, Debug)]
pub struct IsaRoute {
    pub gsi: u32,
    pub trigger: Trigger,
}

/// The memory-mapped configuration space of PCI segment 0.
#[derive(Clone, Copy, Debug)]
pub struct PciEcam {
    /// Address of bus 0, whether or not that is a bus of the segment.
    pub address: u64,
    pub start_bus: u8,
    pub end_bus: u8,
}

/// Registers that change the power state.
#[derive(Clone, Copy, Debug, Default)]
pub struct Power {
    pub pm1a_control: u16,
    pub pm1b_control: u16,
    /// Port and value that switch the machine to ACPI mode.
    pub enable: Option<(u16, u8)>,
    /// Sleep types for the soft-off state.
    pub soft_off: Option<(u8, u8)>,
    /// Port and value that reset the machine.
    pub reset: Option<(u16, u8)>,
}

#[derive(Debug)]
pub struct AcpiInfo {
    ioapics: [Option<IoApic>; MAX_IOAPICS],
    pub isa_routes: [IsaRoute; ISA_IRQS],
    pub pci: Option<PciEcam>,
    /// Port of the power-management timer.
    pub pm_timer: Option<u16>,
    pub power: Power,
}

impl AcpiInfo {
    fn new() -> Self {
        Self {
            ioapics: [None; MAX_IOAPICS],
            isa_routes: core::array::from_fn(|irq| IsaRoute {
                gsi: irq as u32,
                trigger: Trigger::ISA,
            }),
            pci: None,
            pm_timer: None,
            power: Power::default(),
        }
    }

    pub fn ioapics(&self) -> impl Iterator<Item = IoApic> + '_ {
        self.ioapics.iter().flatten().copied()
    }
}

static INFO: Once<AcpiInfo> = Once::new();

/// The facts [`capture`] found, if the machine has ACPI tables.
pub fn info() -> Option<&'static AcpiInfo> {
    INFO.get()
}

/// The devices of a PC that no bus announces.
pub(crate) fn platform_devices() -> Vec<PlatformDeviceInfo> {
    use super::earlycon::{COM1, has_active_uart};
    const COM1_IRQ: usize = 4;
    let resource = |res_type, start, end| PlatformDeviceResource {
        res_type,
        start,
        end,
        irq_metadata: None,
        irq_parent: None,
    };
    let mut devices = Vec::new();
    let Some(info) = info() else { return devices };
    if info.ioapics().next().is_some() {
        devices.push(PlatformDeviceInfo::new(
            "ioapic",
            devices.len(),
            vec!["intel,ioapic"],
            Vec::new(),
            Vec::new(),
            None,
        ));
    }
    if has_active_uart() {
        let gsi = info.isa_routes[COM1_IRQ].gsi as u64;
        devices.push(PlatformDeviceInfo::new(
            "com1",
            devices.len(),
            vec!["ns16550a"],
            vec![
                resource(PlatformDeviceResourceType::IO, COM1 as u64, COM1 as u64 + 7),
                resource(PlatformDeviceResourceType::IRQ, gsi, gsi),
            ],
            Vec::new(),
            None,
        ));
    }
    devices
}

/// A bounds-checked little-endian reader. Table fields need not be aligned.
#[derive(Clone, Copy)]
struct Bytes<'a>(&'a [u8]);

impl<'a> Bytes<'a> {
    fn array<const N: usize>(self, offset: usize) -> Option<[u8; N]> {
        self.0.get(offset..offset.checked_add(N)?)?.try_into().ok()
    }

    fn u8(self, offset: usize) -> Option<u8> {
        self.0.get(offset).copied()
    }

    fn u16(self, offset: usize) -> Option<u16> {
        self.array(offset).map(u16::from_le_bytes)
    }

    fn u32(self, offset: usize) -> Option<u32> {
        self.array(offset).map(u32::from_le_bytes)
    }

    fn u64(self, offset: usize) -> Option<u64> {
        self.array(offset).map(u64::from_le_bytes)
    }

    /// An I/O port in a generic address structure.
    fn port(self, offset: usize) -> Option<u16> {
        const SYSTEM_IO: u8 = 1;
        let port = u16::try_from(self.u64(offset + 4)?).ok()?;
        (self.u8(offset)? == SYSTEM_IO && port != 0).then_some(port)
    }
}

const HEADER_SIZE: usize = 36;

fn checksum_ok(bytes: &[u8]) -> bool {
    bytes.iter().fold(0u8, |sum, &byte| sum.wrapping_add(byte)) == 0
}

/// Copy what the kernel needs out of the ACPI tables.
///
/// `root` is the address of the root pointer, and `map` turns a physical
/// address and a size into a readable address.
///
/// # Safety
/// `root` and everything `map` returns must be readable during the call.
pub(super) unsafe fn capture(root: *const u8, map: impl Fn(u64, usize) -> Option<*const u8>) {
    let table = |address: u64, signature: Option<&[u8; 4]>| -> Option<Bytes<'static>> {
        // Some firmware leaves empty entries in the root table.
        if address == 0 {
            return None;
        }
        // SAFETY: `map` returns readable memory; see the contract. No reference
        // outlives this call, as `INFO` holds copies only.
        let header =
            unsafe { core::slice::from_raw_parts(map(address, HEADER_SIZE)?, HEADER_SIZE) };
        if signature.is_some_and(|signature| header[..4] != *signature) {
            return None;
        }
        let length = Bytes(header).u32(4)? as usize;
        if length < HEADER_SIZE {
            return None;
        }
        // SAFETY: as above.
        let bytes = unsafe { core::slice::from_raw_parts(map(address, length)?, length) };
        checksum_ok(bytes).then_some(Bytes(bytes))
    };

    // SAFETY: the first version of the structure has 20 bytes, the second 36.
    let revision = unsafe { root.add(15).read() };
    let size = if revision >= 2 { 36 } else { 20 };
    // SAFETY: see above.
    let root = Bytes(unsafe { core::slice::from_raw_parts(root, size) });
    if root.array(0) != Some(*b"RSD PTR ") || !checksum_ok(&root.0[..20]) {
        crate::println!("[acpi] invalid root pointer");
        return;
    }
    let extended = (revision >= 2)
        .then(|| root.u64(24))
        .flatten()
        .and_then(|address| table(address, Some(b"XSDT")));
    let (list, entry_size) = match extended {
        Some(list) => (list, 8),
        None => match root
            .u32(16)
            .and_then(|address| table(address as u64, Some(b"RSDT")))
        {
            Some(list) => (list, 4),
            None => {
                crate::println!("[acpi] invalid root table");
                return;
            }
        },
    };

    let mut info = AcpiInfo::new();
    for offset in (HEADER_SIZE..list.0.len()).step_by(entry_size) {
        let address = if entry_size == 8 {
            list.u64(offset)
        } else {
            list.u32(offset).map(u64::from)
        };
        let Some(found) = address.and_then(|address| table(address, None)) else {
            continue;
        };
        match &found.0[..4] {
            b"APIC" => parse_madt(found, &mut info),
            b"MCFG" => parse_mcfg(found, &mut info),
            b"FACP" => {
                if parse_fadt(found, &mut info, |address| table(address, Some(b"DSDT"))).is_none() {
                    crate::println!("[acpi] truncated FADT");
                }
            }
            _ => {}
        }
    }
    INFO.call_once(|| info);
}

fn parse_madt(table: Bytes, info: &mut AcpiInfo) {
    const IOAPIC: u8 = 1;
    const SOURCE_OVERRIDE: u8 = 2;
    let mut offset = HEADER_SIZE + 8;
    while let (Some(kind), Some(length)) = (table.u8(offset), table.u8(offset + 1)) {
        let end = offset + length as usize;
        if length < 2 || end > table.0.len() {
            crate::println!("[acpi] malformed MADT");
            return;
        }
        let entry = Bytes(&table.0[offset..end]);
        match kind {
            IOAPIC => {
                if let (Some(address), Some(gsi_base)) = (entry.u32(4), entry.u32(8)) {
                    let found = IoApic {
                        address: address as u64,
                        gsi_base,
                    };
                    match info.ioapics.iter_mut().find(|slot| slot.is_none()) {
                        Some(slot) => *slot = Some(found),
                        None => crate::println!("[acpi] ignoring surplus {:?}", found),
                    }
                }
            }
            SOURCE_OVERRIDE => {
                if let (Some(0), Some(irq), Some(gsi), Some(flags)) =
                    (entry.u8(2), entry.u8(3), entry.u32(4), entry.u16(8))
                    && let Some(route) = info.isa_routes.get_mut(irq as usize)
                {
                    *route = IsaRoute {
                        gsi,
                        trigger: Trigger::from_mps_flags(flags),
                    };
                }
            }
            _ => {}
        }
        offset = end;
    }
}

fn parse_mcfg(table: Bytes, info: &mut AcpiInfo) {
    for offset in (HEADER_SIZE + 8..table.0.len()).step_by(16) {
        if let (Some(address), Some(0), Some(start_bus), Some(end_bus)) = (
            table.u64(offset),
            table.u16(offset + 8),
            table.u8(offset + 10),
            table.u8(offset + 11),
        ) {
            info.pci = Some(PciEcam {
                address,
                start_bus,
                end_bus,
            });
            return;
        }
    }
}

fn parse_fadt<'a>(
    table: Bytes<'a>,
    info: &mut AcpiInfo,
    dsdt: impl Fn(u64) -> Option<Bytes<'a>>,
) -> Option<()> {
    let port = |offset| table.u32(offset).and_then(|port| u16::try_from(port).ok());
    let power = &mut info.power;
    power.pm1a_control = port(64)?;
    power.pm1b_control = port(68)?;
    let command = port(48)?;
    let enable = table.u8(52)?;
    if command != 0 && enable != 0 {
        power.enable = Some((command, enable));
    }
    info.pm_timer = port(76).filter(|&port| port != 0);

    // The reset register came with the second revision.
    const RESET_SUPPORTED: u32 = 1 << 10;
    if table.u32(112)? & RESET_SUPPORTED != 0
        && let (Some(port), Some(value)) = (table.port(116), table.u8(128))
    {
        power.reset = Some((port, value));
    }

    let dsdt = table
        .u64(140)
        .filter(|&address| address != 0)
        .or(table.u32(40).map(u64::from))
        .and_then(dsdt)?;
    power.soft_off = find_soft_off(dsdt.0);
    Some(())
}

/// Find the sleep types of the soft-off state.
///
/// The object is a package of constants, `Name (_S5, Package () {a, b, ...})`,
/// which can be recognized without running any code.
fn find_soft_off(aml: &[u8]) -> Option<(u8, u8)> {
    const NAME: u8 = 0x08;
    const PACKAGE: u8 = 0x12;
    const BYTE_PREFIX: u8 = 0x0a;
    fn constant(aml: &[u8]) -> Option<(u8, &[u8])> {
        match aml {
            [BYTE_PREFIX, value, rest @ ..] => Some((*value, rest)),
            [value @ (0 | 1), rest @ ..] => Some((*value, rest)),
            _ => None,
        }
    }
    aml.windows(5).enumerate().find_map(|(offset, name)| {
        if &name[1..] != b"_S5_" {
            return None;
        }
        // The name may be written as one relative to the root.
        let named =
            name[0] == NAME || name[0] == b'\\' && aml.get(offset.wrapping_sub(1)) == Some(&NAME);
        let [PACKAGE, package @ ..] = aml.get(offset + 5..)? else {
            return None;
        };
        if !named {
            return None;
        }
        // The top two bits of the length count the bytes that follow it; then
        // comes the number of elements.
        let elements = package.get(2 + (package.first()? >> 6) as usize..)?;
        let (first, rest) = constant(elements)?;
        let (second, _) = constant(rest)?;
        Some((first, second))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test_case]
    fn source_overrides_change_isa_routes() {
        let mut madt = alloc::vec![0u8; HEADER_SIZE + 8];
        madt.extend_from_slice(&[2, 10, 0, 0, 2, 0, 0, 0, 0, 0]);
        madt.extend_from_slice(&[2, 10, 0, 9, 9, 0, 0, 0, 0x0d, 0]);
        madt.extend_from_slice(&[1, 12, 0, 0, 0, 0, 0xc0, 0xfe, 24, 0, 0, 0]);
        // A truncated entry ends the walk.
        madt.extend_from_slice(&[1, 12, 0]);
        let mut info = AcpiInfo::new();
        parse_madt(Bytes(&madt), &mut info);
        assert_eq!(info.isa_routes[0].gsi, 2);
        assert_eq!(info.isa_routes[0].trigger, Trigger::ISA);
        assert!(info.isa_routes[9].trigger.level);
        assert!(!info.isa_routes[9].trigger.active_low);
        assert_eq!(info.isa_routes[4].gsi, 4);
        let ioapics: alloc::vec::Vec<_> = info.ioapics().collect();
        assert_eq!(ioapics.len(), 1);
        assert_eq!((ioapics[0].address, ioapics[0].gsi_base), (0xfec0_0000, 24));
    }

    #[test_case]
    fn soft_off_types_are_read_from_the_package() {
        let package = [0x12, 0x06, 0x04, 0x0a, 0x05, 0x0a, 0x05, 0x00, 0x00];
        let mut aml = alloc::vec![0x08];
        aml.extend_from_slice(b"_S5_");
        aml.extend_from_slice(&package);
        assert_eq!(find_soft_off(&aml), Some((5, 5)));
        let mut rooted = alloc::vec![0x08, b'\\'];
        rooted.extend_from_slice(b"_S5_");
        rooted.extend_from_slice(&[0x12, 0x06, 0x04, 0x00, 0x01, 0x00, 0x00]);
        assert_eq!(find_soft_off(&rooted), Some((0, 1)));
        // Only a mention of the name.
        assert_eq!(find_soft_off(b"\x10_S5_\x12\x06\x04\x00\x00"), None);
        assert_eq!(find_soft_off(b"\x08_S5_\x12"), None);
    }
}
