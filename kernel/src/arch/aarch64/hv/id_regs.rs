//! The ID registers a guest sees.
//!
//! They start from the CPU's own, without the features whose state SHV does not
//! switch, or whose use it traps. Those are undefined for the guest.

use core::arch::asm;

const fn id_reg(crm: u32, op2: u32) -> u32 {
    (3 << 14) | (crm << 3) | op2
}

const ID_AA64PFR0: u32 = id_reg(4, 0);
const ID_AA64PFR1: u32 = id_reg(4, 1);
const ID_AA64DFR0: u32 = id_reg(5, 0);
const ID_AA64ISAR0: u32 = id_reg(6, 0);
const ID_AA64ISAR1: u32 = id_reg(6, 1);
const ID_AA64ISAR2: u32 = id_reg(6, 2);
const ID_AA64MMFR0: u32 = id_reg(7, 0);
const ID_AA64MMFR1: u32 = id_reg(7, 1);
const ID_AA64MMFR2: u32 = id_reg(7, 2);

/// `ID_AA64PFR0_EL1.GIC`: the system registers of a GICv3.
const PFR0_GIC: u64 = 1 << 24;
const PFR0_GIC_MASK: u64 = 0xf << 24;

/// A mask for the 4-bit fields at these bit positions.
const fn fields(positions: &[u32]) -> u64 {
    let mut mask = 0;
    let mut index = 0;
    while index < positions.len() {
        mask |= 0xf << positions[index];
        index += 1;
    }
    mask
}

/// Lower an unsigned field to `limit`.
const fn capped(value: u64, position: u32, limit: u64) -> u64 {
    if (value >> position) & 0xf > limit {
        value & !(0xf << position) | limit << position
    } else {
        value
    }
}

/// What a guest reads from the register with this encoding, given what the CPU
/// has there. `None` if it is not a feature register.
fn sanitize(register: u32, host: u64, gic: bool) -> Option<u64> {
    const FEATURES_START: u32 = id_reg(1, 0);
    const FEATURES_END: u32 = id_reg(7, 7);
    Some(match register {
        // AArch64 at EL1 and EL0; FP and AdvSIMD, whose value for "none" is 15;
        // DIT and CSV3 as they are. CSV2 above 1 adds registers.
        ID_AA64PFR0 => {
            let value = host & fields(&[16, 20, 48, 56, 60]);
            0x11 | capped(value, 56, 1) | if gic { PFR0_GIC } else { 0 }
        }
        // BT and SSBS.
        ID_AA64PFR1 => host & fields(&[0, 4]),
        // The debug architecture of ARMv8.0 with the fewest breakpoints and
        // watchpoints it allows, as there are none to use.
        ID_AA64DFR0 => 6 | 1 << 12 | 1 << 20,
        // Not TME.
        ID_AA64ISAR0 => host & !fields(&[0, 24]),
        // DPB, JSCVT, FCMA, LRCPC, FRINTTS, SB, SPECRES, BF16, DGH, I8MM.
        ID_AA64ISAR1 => host & fields(&[0, 12, 16, 20, 32, 36, 40, 44, 48, 52]),
        // RPRES, BC, CLRBHB, RPRFM, CSSC, LUT.
        ID_AA64ISAR2 => host & fields(&[4, 20, 28, 48, 52, 56]),
        // 40-bit physical addresses, as in stage 2. A page size is limited to
        // support without 52-bit addresses, where 15 stands for "none".
        ID_AA64MMFR0 => {
            let mut value = capped(host & fields(&[0, 4, 8, 16, 20, 24, 28]), 0, 2);
            if (value >> 28) & 0xf == 1 {
                value &= !(0xf << 28);
            }
            if (value >> 20) & 0xf == 2 {
                value = capped(value, 20, 1);
            }
            value
        }
        // HAFDBS, HPDS, PAN, ETS, AFP, nTLBPA.
        ID_AA64MMFR1 => capped(host & fields(&[0, 12, 20, 36, 44, 48]), 0, 2),
        // UAO, LSMAOC, VARange, CCIDX, ST, AT, TTL, BBM, E0PD.
        ID_AA64MMFR2 => capped(host & fields(&[4, 8, 16, 20, 28, 32, 48, 52, 60]), 16, 1),
        // AArch32, which guests cannot use, and extensions that are left out.
        FEATURES_START..=FEATURES_END => 0,
        _ => return None,
    })
}

macro_rules! read_id_register {
    ($name:literal) => {{
        let value: u64;
        // SAFETY: reading an ID register has no side effects; those that a CPU
        // does not define read as zero.
        unsafe { asm!(concat!("mrs {}, ", $name), out(reg) value, options(nomem, nostack)) };
        value
    }};
}

/// What a guest reads from the feature register with this encoding. `gic` tells
/// whether SHV emulates its GIC.
pub(super) fn read(register: u32, gic: bool) -> Option<u64> {
    let host = match register {
        ID_AA64PFR0 => read_id_register!("id_aa64pfr0_el1"),
        ID_AA64PFR1 => read_id_register!("id_aa64pfr1_el1"),
        ID_AA64ISAR0 => read_id_register!("id_aa64isar0_el1"),
        ID_AA64ISAR1 => read_id_register!("id_aa64isar1_el1"),
        ID_AA64ISAR2 => read_id_register!("S3_0_C0_C6_2"),
        ID_AA64MMFR0 => read_id_register!("id_aa64mmfr0_el1"),
        ID_AA64MMFR1 => read_id_register!("id_aa64mmfr1_el1"),
        ID_AA64MMFR2 => read_id_register!("S3_0_C0_C7_2"),
        _ => 0,
    };
    sanitize(register, host, gic)
}

/// Whether a VMM may write `value`: features are fixed. The GIC may have been
/// set up since the VMM has read the register.
pub(super) fn accepts(register: u32, value: u64) -> bool {
    let ignored = if register == ID_AA64PFR0 {
        PFR0_GIC_MASK
    } else {
        0
    };
    read(register, false).is_some_and(|current| (current ^ value) & !ignored == 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test_case]
    fn guests_do_not_see_what_they_cannot_use() {
        let all = 0x1111_1111_1111_1111;
        let pfr0 = sanitize(ID_AA64PFR0, all, true).unwrap();
        // Neither EL2, EL3, RAS, SVE nor AMU.
        assert_eq!(pfr0, 0x1101_0000_0111_0011 | PFR0_GIC);
        assert_eq!(
            sanitize(ID_AA64PFR0, all, false).unwrap(),
            pfr0 & !PFR0_GIC_MASK
        );
        // Pointer authentication.
        assert_eq!(sanitize(ID_AA64ISAR1, all, true).unwrap() & 0xff00_0ff0, 0);
        assert_eq!(sanitize(id_reg(4, 4), all, true), Some(0));
        assert_eq!(sanitize(id_reg(0, 5), all, true), None);
    }

    #[test_case]
    fn limits_keep_the_values_for_none() {
        // No FP, no 4 KiB pages and a 52-bit physical address.
        assert_eq!(sanitize(ID_AA64PFR0, 0xff_0000, false), Some(0xff_0011));
        assert_eq!(
            sanitize(ID_AA64MMFR0, 0xf000_0006, false),
            Some(0xf000_0002)
        );
        // 4 KiB and 16 KiB pages with 52-bit addresses.
        assert_eq!(sanitize(ID_AA64MMFR0, 0x1020_0002, false), Some(0x10_0002));
    }

    #[test_case]
    fn only_the_current_value_can_be_written() {
        let value = read(ID_AA64PFR0, false).unwrap();
        assert!(accepts(ID_AA64PFR0, value));
        assert!(accepts(ID_AA64PFR0, value | PFR0_GIC));
        assert!(!accepts(ID_AA64PFR0, value ^ 1));
        assert!(!accepts(ID_AA64ISAR0, !0));
    }
}
