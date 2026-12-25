//! Relocation of loadable kernel modules.

use alloc::string::ToString;

use crate::lsm::RelocateError;
use crate::lsm::elf::{
    ParsedSymbol, RelocObject, SHF_ALLOC, SHN_UNDEF, STB_GLOBAL, STB_LOCAL, STB_WEAK, STT_SECTION,
};

pub use crate::environment::KERNEL_MODULE_BASE as MODULE_VA_START;
pub const MODULE_ELF_MACHINE: u16 = crate::lsm::elf::EM_X86_64;

pub const R_X86_64_NONE: u32 = 0;
pub const R_X86_64_64: u32 = 1;
pub const R_X86_64_PC32: u32 = 2;
pub const R_X86_64_PLT32: u32 = 4;
pub const R_X86_64_GOTPCREL: u32 = 9;
pub const R_X86_64_32: u32 = 10;
pub const R_X86_64_32S: u32 = 11;
pub const R_X86_64_PC64: u32 = 24;
pub const R_X86_64_GOTPCRELX: u32 = 41;
pub const R_X86_64_REX_GOTPCRELX: u32 = 42;

pub fn apply_relocations(
    object: &RelocObject,
    section_bases: &[(usize, usize)],
    symbol_resolver: &dyn Fn(&str) -> Option<usize>,
) -> Result<(), RelocateError> {
    let rerr = RelocateError::Relocation;
    for reloc_section in &object.relocation_sections {
        let target_section_index = reloc_section.target_section_index as usize;
        let Some(target_section) = object.sections.get(target_section_index) else {
            continue;
        };
        if target_section.sh_flags & SHF_ALLOC == 0 {
            continue;
        }
        let target_base = section_base(section_bases, target_section_index)
            .ok_or_else(|| rerr("Missing base address for relocation target section"))?;
        let target_size =
            usize::try_from(target_section.sh_size).map_err(|_| rerr("Section size too large"))?;

        for relocation in &reloc_section.entries {
            let width = match relocation.r_type {
                R_X86_64_NONE => continue,
                R_X86_64_64 | R_X86_64_PC64 => 8,
                R_X86_64_PC32
                | R_X86_64_PLT32
                | R_X86_64_32
                | R_X86_64_32S
                | R_X86_64_GOTPCREL
                | R_X86_64_GOTPCRELX
                | R_X86_64_REX_GOTPCRELX => 4,
                _ => return Err(rerr("Unsupported x86-64 relocation type")),
            };
            let location =
                relocation_location(target_base, target_size, relocation.r_offset, width)
                    .map_err(rerr)?;
            let place = location as *mut u8;
            let symbol =
                resolve_symbol_value(object, relocation.r_sym, section_bases, symbol_resolver)?;
            let absolute = s_plus_a(symbol, relocation.r_addend).map_err(rerr)?;
            let relative = || s_plus_a_minus_p(symbol, relocation.r_addend, location).map_err(rerr);
            match relocation.r_type {
                R_X86_64_64 => write_u64_le(place, to_u64(absolute)),
                R_X86_64_PC64 => write_u64_le(place, to_u64(relative()?)),
                R_X86_64_32 => {
                    let value = u32::try_from(to_u64(absolute))
                        .map_err(|_| rerr("Absolute address does not fit in 32 bits"))?;
                    write_u32_le(place, value);
                }
                R_X86_64_32S => write_i32(place, absolute).map_err(rerr)?,
                // The kernel and its modules are within 2 GiB of each other, so
                // a procedure linkage table is not needed.
                R_X86_64_PC32 | R_X86_64_PLT32 => write_i32(place, relative()?).map_err(rerr)?,
                // Nor is a global offset table.
                _ => {
                    relocation_location(
                        target_base,
                        target_size,
                        relocation.r_offset.wrapping_sub(2),
                        2,
                    )
                    .map_err(rerr)?;
                    relax_got_access(place, relative()?).map_err(rerr)?;
                }
            }
        }
    }
    Ok(())
}

fn write_i32(place: *mut u8, value: i64) -> Result<(), &'static str> {
    if !fits_signed(value, 32) {
        return Err("Relocation value does not fit in 32 bits");
    }
    write_u32_le(place, value as u32);
    Ok(())
}

/// Turn an instruction that takes an address from the global offset table into
/// one that computes it.
///
/// `place` is the instruction's displacement, which its opcode and operand
/// byte precede.
fn relax_got_access(place: *mut u8, relative: i64) -> Result<(), &'static str> {
    // SAFETY: the caller checked that these bytes are in the section.
    let (opcode, operand) = unsafe { (place.sub(2), place.sub(1)) };
    // SAFETY: as above.
    match unsafe { (opcode.read(), operand.read()) } {
        // MOV r, [rip + x] becomes LEA r, [rip + x].
        (0x8b, _) => {
            write_i32(place, relative)?;
            // SAFETY: as above.
            unsafe { opcode.write(0x8d) };
        }
        // CALL [rip + x] becomes a direct CALL with a prefix that does nothing.
        (0xff, 0x15) => {
            write_i32(place, relative)?;
            // SAFETY: as above.
            unsafe {
                opcode.write(0x67);
                operand.write(0xe8);
            }
        }
        _ => return Err("Unsupported use of the global offset table"),
    }
    Ok(())
}

fn resolve_symbol_value(
    object: &RelocObject,
    symbol_index: u32,
    section_bases: &[(usize, usize)],
    symbol_resolver: &dyn Fn(&str) -> Option<usize>,
) -> Result<usize, RelocateError> {
    let symbol = object
        .symbols
        .get(symbol_index as usize)
        .ok_or_else(|| RelocateError::Relocation("Relocation symbol index out of bounds"))?;

    if symbol.typ == STT_SECTION {
        return resolve_section_symbol_base(symbol, section_bases)
            .map_err(|e| RelocateError::Relocation(e));
    }

    if symbol.shndx != SHN_UNDEF {
        return resolve_defined_symbol(symbol, section_bases)
            .map_err(|e| RelocateError::Relocation(e));
    }

    if symbol.bind == STB_GLOBAL || symbol.bind == STB_WEAK {
        return symbol_resolver(&symbol.name)
            .ok_or_else(|| RelocateError::UnresolvedSymbol(symbol.name.to_string()));
    }

    if symbol.bind == STB_LOCAL {
        return Err(RelocateError::Relocation(
            "Undefined local symbol in relocation",
        ));
    }

    Err(RelocateError::Relocation(
        "Unsupported symbol binding in relocation",
    ))
}

fn resolve_section_symbol_base(
    symbol: &ParsedSymbol,
    section_bases: &[(usize, usize)],
) -> Result<usize, &'static str> {
    section_base(section_bases, symbol.shndx as usize)
        .ok_or("Missing section base for STT_SECTION symbol")
}

fn resolve_defined_symbol(
    symbol: &ParsedSymbol,
    section_bases: &[(usize, usize)],
) -> Result<usize, &'static str> {
    let base = section_base(section_bases, symbol.shndx as usize)
        .ok_or("Missing section base for symbol")?;
    let value = usize::try_from(symbol.value).map_err(|_| "Symbol value too large")?;
    base.checked_add(value)
        .ok_or("Defined symbol address overflow")
}

fn section_base(section_bases: &[(usize, usize)], section_index: usize) -> Option<usize> {
    section_bases
        .iter()
        .find_map(|(idx, base)| (*idx == section_index).then_some(*base))
}

fn section_write_ok(
    section_base_addr: usize,
    section_size: usize,
    offset: u64,
    width: usize,
) -> Result<(), &'static str> {
    let off = usize::try_from(offset).map_err(|_| "Relocation offset too large")?;
    let end = off
        .checked_add(width)
        .ok_or("Relocation write range overflow")?;
    if end > section_size {
        return Err("Relocation write out of target section bounds");
    }
    let _ = section_base_addr;
    Ok(())
}

fn relocation_location(
    target_base: usize,
    target_size: usize,
    offset: u64,
    width: usize,
) -> Result<usize, &'static str> {
    section_write_ok(target_base, target_size, offset, width)?;
    let off = usize::try_from(offset).map_err(|_| "Relocation offset too large")?;
    target_base
        .checked_add(off)
        .ok_or("Relocation target address overflow")
}

fn s_plus_a(s: usize, addend: i64) -> Result<i64, &'static str> {
    let s_i64 = s as u64 as i64;
    s_i64
        .checked_add(addend)
        .ok_or("S + A overflow in relocation")
}

fn s_plus_a_minus_p(s: usize, addend: i64, p: usize) -> Result<i64, &'static str> {
    let sa = s_plus_a(s, addend)?;
    let p_i64 = p as u64 as i64;
    sa.checked_sub(p_i64)
        .ok_or("S + A - P overflow in relocation")
}

fn to_u64(value: i64) -> u64 {
    value as u64
}

fn fits_signed(value: i64, bits: u32) -> bool {
    let shift = 64 - bits;
    (value << shift >> shift) == value
}

fn write_u32_le(ptr: *mut u8, val: u32) {
    let bytes = val.to_le_bytes();
    unsafe {
        core::ptr::copy_nonoverlapping(bytes.as_ptr(), ptr, 4);
    }
}

fn write_u64_le(ptr: *mut u8, val: u64) {
    let bytes = val.to_le_bytes();
    unsafe {
        core::ptr::copy_nonoverlapping(bytes.as_ptr(), ptr, 8);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test_case]
    fn got_accesses_are_relaxed() {
        let mut load = [0x48, 0x8b, 0x05, 0, 0, 0, 0];
        relax_got_access(load[3..].as_mut_ptr(), -4).unwrap();
        assert_eq!(load, [0x48, 0x8d, 0x05, 0xfc, 0xff, 0xff, 0xff]);
        let mut call = [0xff, 0x15, 0, 0, 0, 0];
        relax_got_access(call[2..].as_mut_ptr(), 0x10).unwrap();
        assert_eq!(call, [0x67, 0xe8, 0x10, 0, 0, 0]);
    }

    #[test_case]
    fn values_out_of_range_are_rejected_without_writing() {
        let mut place = [0x11u8; 4];
        for value in [1 << 31, -(1 << 31) - 1] {
            assert!(write_i32(place.as_mut_ptr(), value).is_err());
            assert_eq!(place, [0x11; 4]);
        }
        write_i32(place.as_mut_ptr(), -(1 << 31)).unwrap();
        assert_eq!(place, [0, 0, 0, 0x80]);
    }
}
