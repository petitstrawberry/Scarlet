//! ELF shared objects the kernel builds and maps into processes: vDSOs.
//!
//! The image is position independent and needs no relocation, so one copy of
//! its pages serves every process.

use crate::environment::PAGE_SIZE;
use alloc::vec::Vec;

const EHDR: usize = 64;
const PHDR: usize = 56;
const DYN: usize = 16;
const SYM: usize = 24;

/// A shared object that defines global functions and nothing else.
pub(crate) struct SharedObject<'a> {
    pub soname: &'a str,
    /// The version every function has, if the object is versioned.
    pub version: Option<&'a str>,
    /// Names and offsets into `text`.
    pub functions: &'a [(&'a str, usize)],
    pub text: &'a [u8],
    /// Give the code whole pages of its own, in a second segment, and leave
    /// the ELF metadata in a segment that is not executable.
    pub separate_text: bool,
}

/// A built image, linked at 0.
pub(crate) struct Image {
    pub bytes: Vec<u8>,
    /// Where `text` starts.
    #[cfg_attr(not(feature = "abi-zircon"), allow(dead_code))]
    pub text: usize,
}

/// The System V hash of `name`.
fn elf_hash(name: &[u8]) -> u32 {
    let mut hash: u32 = 0;
    for &byte in name {
        hash = (hash << 4).wrapping_add(u32::from(byte));
        let high = hash & 0xf000_0000;
        if high != 0 {
            hash ^= high >> 24;
        }
        hash &= !high;
    }
    hash
}

struct Strings(Vec<u8>);

impl Strings {
    fn add(&mut self, name: &str) -> u32 {
        let at = self.0.len() as u32;
        self.0.extend_from_slice(name.as_bytes());
        self.0.push(0);
        at
    }
}

impl SharedObject<'_> {
    /// Build the object for a little-endian 64-bit `machine` (`e_machine`).
    pub(crate) fn build(&self, machine: u16) -> Image {
        let mut strings = Strings(Vec::from([0u8]));
        let soname = strings.add(self.soname);
        let version = self.version.map(|name| (name, strings.add(name)));
        let names: Vec<u32> = self
            .functions
            .iter()
            .map(|(name, _)| strings.add(name))
            .collect();
        let strings = strings.0;
        let symbols = self.functions.len() + 1;
        let segments = if self.separate_text { 3 } else { 2 };

        let align = |offset: usize, to: usize| offset.next_multiple_of(to);
        let hash = align(EHDR + segments * PHDR, 8);
        let dynsym = align(hash + (2 + 1 + symbols) * 4, 8);
        let dynstr = dynsym + symbols * SYM;
        let versym = align(dynstr + strings.len(), 2);
        let verdef = align(versym + symbols * 2, 4);
        let dynamic = match version {
            Some(_) => align(verdef + 2 * 28, 8),
            None => align(dynstr + strings.len(), 8),
        };
        let mut entries: Vec<(u64, u64)> = Vec::from([
            (4, hash as u64),           // DT_HASH
            (5, dynstr as u64),         // DT_STRTAB
            (6, dynsym as u64),         // DT_SYMTAB
            (10, strings.len() as u64), // DT_STRSZ
            (11, SYM as u64),           // DT_SYMENT
            (14, u64::from(soname)),    // DT_SONAME
        ]);
        if version.is_some() {
            entries.extend([
                (0x6fff_fff0, versym as u64), // DT_VERSYM
                (0x6fff_fffc, verdef as u64), // DT_VERDEF
                (0x6fff_fffd, 2),             // DT_VERDEFNUM
            ]);
        }
        entries.push((0, 0)); // DT_NULL
        let metadata = dynamic + entries.len() * DYN;
        let (code, size) = if self.separate_text {
            let code = align(metadata, PAGE_SIZE);
            (code, align(code + self.text.len(), PAGE_SIZE))
        } else {
            let code = align(metadata, 16);
            (code, code + self.text.len())
        };

        let mut image = Vec::new();
        image.resize(size, 0u8);
        let put = |image: &mut Vec<u8>, at: usize, bytes: &[u8]| {
            image[at..at + bytes.len()].copy_from_slice(bytes)
        };
        let put16 =
            |image: &mut Vec<u8>, at: usize, value: u16| put(image, at, &value.to_le_bytes());
        let put32 =
            |image: &mut Vec<u8>, at: usize, value: u32| put(image, at, &value.to_le_bytes());
        let put64 =
            |image: &mut Vec<u8>, at: usize, value: u64| put(image, at, &value.to_le_bytes());

        // ELF header: 64-bit, little-endian, ET_DYN.
        put(&mut image, 0, &[0x7f, b'E', b'L', b'F', 2, 1, 1]);
        put16(&mut image, 16, 3);
        put16(&mut image, 18, machine);
        put32(&mut image, 20, 1);
        put64(&mut image, 32, EHDR as u64); // e_phoff
        put16(&mut image, 52, EHDR as u16); // e_ehsize
        put16(&mut image, 54, PHDR as u16); // e_phentsize
        put16(&mut image, 56, segments as u16); // e_phnum
        put16(&mut image, 58, 64); // e_shentsize

        // PT_LOAD of the image, whole or in two parts, then PT_DYNAMIC.
        const LOAD: u32 = 1;
        const DYNAMIC: u32 = 2;
        const R: u32 = 4;
        const RX: u32 = 5;
        let load = |flags, offset, length| (LOAD, flags, offset, length, PAGE_SIZE);
        let mut headers = Vec::new();
        if self.separate_text {
            headers.push(load(R, 0, metadata));
            headers.push(load(RX, code, size - code));
        } else {
            headers.push(load(RX, 0, size));
        }
        headers.push((DYNAMIC, R, dynamic, entries.len() * DYN, 8));
        for (index, (kind, flags, offset, length, alignment)) in headers.into_iter().enumerate() {
            let at = EHDR + index * PHDR;
            put32(&mut image, at, kind);
            put32(&mut image, at + 4, flags);
            put64(&mut image, at + 8, offset as u64);
            put64(&mut image, at + 16, offset as u64); // p_vaddr
            put64(&mut image, at + 24, offset as u64); // p_paddr
            put64(&mut image, at + 32, length as u64);
            put64(&mut image, at + 40, length as u64);
            put64(&mut image, at + 48, alignment as u64);
        }

        // One bucket chaining every symbol.
        put32(&mut image, hash, 1);
        put32(&mut image, hash + 4, symbols as u32);
        put32(&mut image, hash + 8, symbols as u32 - 1);
        for index in 1..symbols {
            put32(&mut image, hash + 12 + index * 4, index as u32 - 1);
        }

        // Global functions, defined (any section index but SHN_UNDEF).
        for (index, ((_, offset), name)) in self.functions.iter().zip(&names).enumerate() {
            let at = dynsym + (index + 1) * SYM;
            put32(&mut image, at, *name);
            image[at + 4] = 0x12; // STB_GLOBAL, STT_FUNC
            put16(&mut image, at + 6, 1);
            put64(&mut image, at + 8, (code + offset) as u64);
        }
        put(&mut image, dynstr, &strings);

        // Every symbol is of version 2, the given one; version 1 names the
        // object.
        if let Some((version, version_name)) = version {
            for index in 1..symbols {
                put16(&mut image, versym + index * 2, 2);
            }
            for (index, (flags, name, text_name)) in
                [(1u16, soname, self.soname), (0, version_name, version)]
                    .into_iter()
                    .enumerate()
            {
                let at = verdef + index * 28;
                put16(&mut image, at, 1); // vd_version
                put16(&mut image, at + 2, flags);
                put16(&mut image, at + 4, index as u16 + 1); // vd_ndx
                put16(&mut image, at + 6, 1); // vd_cnt
                put32(&mut image, at + 8, elf_hash(text_name.as_bytes()));
                put32(&mut image, at + 12, 20); // vd_aux
                put32(&mut image, at + 16, if index == 0 { 28 } else { 0 }); // vd_next
                put32(&mut image, at + 20, name); // vda_name
            }
        }

        for (index, (tag, value)) in entries.iter().enumerate() {
            put64(&mut image, dynamic + index * DYN, *tag);
            put64(&mut image, dynamic + index * DYN + 8, *value);
        }
        put(&mut image, code, self.text);
        Image {
            bytes: image,
            text: code,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn u32_at(image: &[u8], at: usize) -> usize {
        u32::from_le_bytes(image[at..at + 4].try_into().unwrap()) as usize
    }
    fn u64_at(image: &[u8], at: usize) -> usize {
        u64::from_le_bytes(image[at..at + 8].try_into().unwrap()) as usize
    }

    /// Find `name` as a dynamic linker does: PT_DYNAMIC, then the tables.
    fn lookup(image: &[u8], name: &str) -> Option<usize> {
        let headers = usize::from(u16::from_le_bytes(image[56..58].try_into().unwrap()));
        let dynamic = (0..headers)
            .map(|index| EHDR + index * PHDR)
            .find(|&at| u32_at(image, at) == 2)
            .map(|at| u64_at(image, at + 16))?;
        let entry = |wanted: usize| {
            (0..)
                .map(|index| dynamic + index * DYN)
                .take_while(|&at| u64_at(image, at) != 0)
                .find(|&at| u64_at(image, at) == wanted)
                .map(|at| u64_at(image, at + 8))
        };
        let (hash, strings, symbols) = (entry(4)?, entry(5)?, entry(6)?);
        assert_eq!(u32_at(image, hash), 1);
        let mut index = u32_at(image, hash + 8);
        while index != 0 {
            let symbol = symbols + index * SYM;
            let text = &image[strings + u32_at(image, symbol)..];
            if text.starts_with(name.as_bytes()) && text[name.len()] == 0 {
                return Some(u64_at(image, symbol + 8));
            }
            index = u32_at(image, hash + 12 + index * 4);
        }
        None
    }

    #[test_case]
    fn symbols_resolve_through_the_dynamic_segment() {
        assert_eq!(elf_hash(b"LINUX_2.6.39"), 0x075f_cb89);
        for (version, separate_text) in [(None, true), (Some("LINUX_2.6.39"), false)] {
            let image = SharedObject {
                soname: "test.so",
                version,
                functions: &[("first", 0), ("_first", 0), ("second", 16)],
                text: &[7; 20],
                separate_text,
            }
            .build(183);
            assert_eq!(lookup(&image.bytes, "first"), Some(image.text));
            assert_eq!(lookup(&image.bytes, "_first"), Some(image.text));
            assert_eq!(lookup(&image.bytes, "second"), Some(image.text + 16));
            assert_eq!(lookup(&image.bytes, "third"), None);
            assert_eq!(image.bytes[image.text..][..20], [7; 20]);
            if separate_text {
                assert_eq!(image.text % PAGE_SIZE, 0);
                assert_eq!(image.bytes.len() % PAGE_SIZE, 0);
                // The first segment has the metadata and is not executable.
                assert_eq!(u32_at(&image.bytes, EHDR + 4), 4);
                assert_eq!(u32_at(&image.bytes, EHDR + PHDR + 4), 5);
            }
        }
    }
}
