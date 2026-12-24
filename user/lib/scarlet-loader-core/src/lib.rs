//! Checked, eager ELF64 loading for Scarlet's native ABI.
//!
//! This crate never dereferences process addresses. The platform implements file
//! search, zero-filled mappings, memory access and page protection. All object
//! metadata and relocations are validated before memory is written. Only native
//! little-endian AArch64, RV64 and x86-64 RELA objects are supported; TLS, symbol versions,
//! IFUNC, RELR, executable stacks and text relocations fail explicitly.
#![no_std]

extern crate alloc;

use alloc::{
    string::{String, ToString},
    sync::Arc,
    vec,
    vec::Vec,
};
use core::fmt;

pub mod aot;
mod elf;
use elf::{Parsed, Symbol};

pub const PAGE_SIZE: usize = 4096;
/// Maximum page-rounded virtual span accepted for a single ELF image.
pub const MAX_IMAGE_SIZE: usize = 1024 * 1024 * 1024;
const MAX_OBJECTS: usize = 256;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Machine {
    Aarch64,
    Riscv64,
    X86_64,
}

impl Machine {
    /// Whether a relocation adds the load bias to its addend, without a symbol.
    const fn is_relative(self, kind: u32) -> bool {
        match self {
            Self::Aarch64 => kind == 1027,
            Self::Riscv64 => kind == 3,
            Self::X86_64 => kind == 8,
        }
    }

    /// Whether a relocation stores the symbol address alone, as the psABI
    /// defines RISC-V's JUMP_SLOT and x86-64's GLOB_DAT and JUMP_SLOT.
    const fn ignores_addend(self, kind: u32) -> bool {
        match self {
            Self::Aarch64 => false,
            Self::Riscv64 => kind == 5,
            Self::X86_64 => matches!(kind, 6 | 7),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Error {
    Format(&'static str),
    Unsupported(&'static str),
    MissingSymbol(String),
    Platform(String),
    Overflow,
}
impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Format(s) => write!(f, "invalid ELF: {s}"),
            Self::Unsupported(s) => write!(f, "unsupported ELF feature: {s}"),
            Self::MissingSymbol(s) => write!(f, "undefined symbol: {s}"),
            Self::Platform(s) => write!(f, "platform error: {s}"),
            Self::Overflow => f.write_str("ELF address or size overflow"),
        }
    }
}
impl core::error::Error for Error {}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Permissions {
    pub read: bool,
    pub write: bool,
    pub execute: bool,
}

pub struct File {
    pub identity: String,
    pub bytes: Vec<u8>,
}

/// Platform memory operations must check their own address space permissions.
/// `map` returns zero-filled, readable/writable, non-executable storage aligned to
/// `align` (a power of two, at least PAGE_SIZE). Its whole `size` is reserved.
/// `read_file` returns a stable canonical identity used to deduplicate objects.
/// `requester` is that identity for dependency search, or None for an initial load.
/// Protection calls are page aligned, may include inaccessible pages, and must
/// synchronize instruction caches before making new code executable.
pub trait Platform {
    fn page_size(&self) -> usize {
        PAGE_SIZE
    }

    /// Protection granule for an adopted main or a newly allocated object.
    /// Platforms with logical subpages may keep DSOs independent of the main.
    fn object_page_size(&self, _adopted: bool) -> usize {
        self.page_size()
    }

    /// Larger granule available for compatible Scarlet DSOs. The ordinary
    /// object granule remains the fallback for all other layouts and ABIs.
    fn preferred_dso_page_size(&self) -> usize {
        self.object_page_size(false)
    }

    fn read_file(&mut self, requester: Option<&str>, name: &str) -> Result<File, Error>;
    fn map(&mut self, size: usize, align: usize) -> Result<usize, Error>;
    fn write(&mut self, address: usize, bytes: &[u8]) -> Result<(), Error>;
    fn read(&mut self, address: usize, bytes: &mut [u8]) -> Result<(), Error>;
    fn protect(
        &mut self,
        address: usize,
        size: usize,
        permissions: Permissions,
    ) -> Result<(), Error>;
    fn unmap(&mut self, address: usize, size: usize);
    /// Refresh the current thread's main-executable TLS after relocation and
    /// before constructors. Other threads receive the same relocated template
    /// from the native thread-creation ABI.
    fn initialize_static_tls(&mut self) -> Result<(), Error> {
        Err(Error::Unsupported("platform static TLS initialization"))
    }
    /// Address a main-executable TLS symbol in the calling thread.
    fn static_tls_address(&self, _offset: usize) -> Result<usize, Error> {
        Err(Error::Unsupported("platform static TLS symbol lookup"))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ObjectId(usize);

#[derive(Clone)]
struct Object {
    page_size: usize,
    identity: String,
    parsed: Arc<Parsed>,
    bias: usize,
    owned_mapping: Option<(usize, usize)>,
    dependencies: Vec<ObjectId>,
    initialized: bool,
}

/// One process-wide global scope. Keep this value alive while any loaded code is
/// executing. Loading is eager and adds RTLD_GLOBAL-like scope; unloading and
/// RTLD_LOCAL semantics are intentionally not provided.
pub struct LoaderContext<P: Platform> {
    platform: P,
    machine: Machine,
    objects: Vec<Object>,
    exports: Vec<(Vec<u8>, usize)>,
}

impl<P: Platform> LoaderContext<P> {
    pub fn new(platform: P, machine: Machine) -> Self {
        Self {
            platform,
            machine,
            objects: Vec::new(),
            exports: Vec::new(),
        }
    }
    /// Copy the loader namespace for identical virtual addresses in a new
    /// platform. The caller supplies the backing and its ownership separately.
    ///
    /// # Safety
    /// All existing images and platform exports must resolve to the same
    /// addresses on `platform`. It must implement the correct backing and
    /// protection for each of those mappings.
    pub unsafe fn copy_namespace(&self, platform: P) -> Self {
        Self {
            platform,
            machine: self.machine,
            objects: self.objects.clone(),
            exports: self.exports.clone(),
        }
    }
    pub fn platform(&self) -> &P {
        &self.platform
    }
    pub fn platform_mut(&mut self) -> &mut P {
        &mut self.platform
    }
    pub fn object_count(&self) -> usize {
        self.objects.len()
    }
    pub fn identity(&self, id: ObjectId) -> Result<&str, Error> {
        Ok(&self.object(id)?.identity)
    }
    /// Register a platform ABI export used after the ELF global scope. Intended
    /// for dlopen/dlsym/dlerror and runtime entry points supplied by scarlet-ld.
    pub fn add_symbol(&mut self, name: &str, address: usize) {
        if let Some((_, old)) = self.exports.iter_mut().find(|(n, _)| n == name.as_bytes()) {
            *old = address;
        } else {
            self.exports.push((name.as_bytes().to_vec(), address));
        }
    }
    pub fn load(&mut self, path: &str) -> Result<ObjectId, Error> {
        self.load_inner(path, None)
    }
    /// Adopt the kernel's already mapped main program into this loader's scope.
    ///
    /// # Safety
    /// The caller must ensure the file matches the currently mapped image,
    /// `bias + p_vaddr` addresses each complete PT_LOAD segment, and writable
    /// segments can be modified. The mappings must outlive this context. Invoke
    /// before executing program code and before loading other objects. The main
    /// program startup owns its own constructors; pending initializers include
    /// only dependencies, while `constructors(main)` remains available. Adopted
    /// mappings are never unmapped, including on failure; failed relocations may
    /// have changed them, so execution must terminate on an error.
    pub unsafe fn load_existing(&mut self, path: &str, bias: usize) -> Result<ObjectId, Error> {
        if !self.objects.is_empty() {
            return Err(Error::Format("main image must be registered first"));
        }
        self.load_inner(path, Some(bias))
    }
    fn load_inner(&mut self, path: &str, adopt_bias: Option<usize>) -> Result<ObjectId, Error> {
        let start = self.objects.len();
        let result = self.load_transaction(path, adopt_bias, start);
        if result.is_err() {
            for object in self.objects.drain(start..) {
                if let Some((address, size)) = object.owned_mapping {
                    self.platform.unmap(address, size);
                }
            }
        }
        result
    }
    fn load_transaction(
        &mut self,
        path: &str,
        adopt_bias: Option<usize>,
        start: usize,
    ) -> Result<ObjectId, Error> {
        let file = self.platform.read_file(None, path)?;
        if let Some(id) = self.find_identity(&file.identity) {
            return Ok(id);
        }
        let root = self.insert(file, adopt_bias)?;
        // Insertion order is breadth-first and is also symbol interposition order.
        let mut cursor = start;
        while cursor < self.objects.len() {
            let needs = self.objects[cursor].parsed.needed.clone();
            for name in needs {
                let file = self
                    .platform
                    .read_file(Some(&self.objects[cursor].identity), &name)?;
                let dependency = match self.find_identity(&file.identity) {
                    Some(id) => id,
                    None => self.insert(file, None)?,
                };
                if !self.objects[cursor].dependencies.contains(&dependency) {
                    self.objects[cursor].dependencies.push(dependency);
                }
            }
            cursor += 1;
        }
        // Precompute every patch before applying any. Undefined symbols or a bad
        // later relocation therefore cannot partially alter an adopted main.
        let mut patches = Vec::new();
        for i in start..self.objects.len() {
            self.relocation_patches(ObjectId(i), &mut patches)?;
        }
        for (address, value) in patches {
            self.platform.write(address, &value.to_le_bytes())?;
        }
        if self.objects[start..]
            .iter()
            .any(|object| object.parsed.tls.is_some())
        {
            self.platform.initialize_static_tls()?;
        }
        for i in start..self.objects.len() {
            if !self.objects[i].initialized {
                self.constructors(ObjectId(i))?;
            }
        }
        for i in start..self.objects.len() {
            self.protect(ObjectId(i))?;
        }
        Ok(root)
    }
    fn find_identity(&self, identity: &str) -> Option<ObjectId> {
        self.objects
            .iter()
            .position(|o| o.identity == identity)
            .map(ObjectId)
    }
    fn insert(&mut self, file: File, adopt: Option<usize>) -> Result<ObjectId, Error> {
        if self.objects.len() >= MAX_OBJECTS {
            return Err(Error::Unsupported("too many shared objects"));
        }
        let mut page_size = self.platform.object_page_size(adopt.is_some());
        if !page_size.is_power_of_two() || !(PAGE_SIZE..=MAX_IMAGE_SIZE).contains(&page_size) {
            return Err(Error::Unsupported("unsupported platform page size"));
        }
        let mut parsed = Parsed::parse_with_page_size(&file.bytes, self.machine, page_size)?;
        const NATIVE_PAGE: usize = 16 * 1024;
        if adopt.is_none()
            && !parsed.executable
            && self.machine == Machine::Aarch64
            && file.bytes[7] == b'S' // EI_OSABI Scarlet
            && page_size == PAGE_SIZE
            && self.platform.preferred_dso_page_size() == NATIVE_PAGE
            && parsed.try_native_pages(NATIVE_PAGE)
        {
            page_size = NATIVE_PAGE;
        }
        if parsed.tls.is_some() && adopt.is_none() {
            return Err(Error::Unsupported("dynamic shared-object TLS"));
        }
        if let Some(tls) = &parsed.tls {
            if self.machine != Machine::Aarch64 {
                return Err(Error::Unsupported("main static TLS requires AArch64"));
            }
            if scarlet_abi::tls::aarch64_elf_tls_offset(parsed.tls_alignment, tls.memory_size)
                .is_none()
            {
                return Err(Error::Unsupported("main static TLS exceeds native reserve"));
            }
        }
        if parsed.executable && adopt.is_none() {
            return Err(Error::Unsupported("ET_EXEC requires load_existing"));
        }
        let (bias, owned_mapping) = if let Some(bias) = adopt {
            if parsed.executable && bias != 0 {
                return Err(Error::Format("ET_EXEC has nonzero load bias"));
            }
            if bias % parsed.align != 0 {
                return Err(Error::Format("load bias violates segment alignment"));
            }
            bias.checked_add(parsed.max_vaddr).ok_or(Error::Overflow)?;
            (bias, None)
        } else {
            // Prefix slack preserves each segment's p_align even if the minimum
            // virtual address is not itself aligned to the largest p_align.
            let prefix = parsed.min_vaddr % parsed.align;
            let size = parsed
                .max_vaddr
                .checked_sub(parsed.min_vaddr)
                .and_then(|s| s.checked_add(prefix))
                .ok_or(Error::Overflow)?;
            let base = self.platform.map(size, parsed.align)?;
            let image_base = match base.checked_add(prefix) {
                Some(v) => v,
                None => {
                    self.platform.unmap(base, size);
                    return Err(Error::Overflow);
                }
            };
            if base % parsed.align != 0
                || image_base < parsed.min_vaddr
                || base.checked_add(size).is_none()
            {
                self.platform.unmap(base, size);
                return Err(Error::Platform(
                    "map returned invalid or insufficiently aligned address".to_string(),
                ));
            }
            let bias = image_base - parsed.min_vaddr;
            for segment in &parsed.segments {
                if segment.file_size != 0 {
                    let address = bias.checked_add(segment.vaddr).ok_or(Error::Overflow)?;
                    if let Err(error) = self.platform.write(
                        address,
                        &file.bytes[segment.offset..segment.offset + segment.file_size],
                    ) {
                        self.platform.unmap(base, size);
                        return Err(error);
                    }
                }
            }
            (bias, Some((base, size)))
        };
        let id = ObjectId(self.objects.len());
        self.objects.push(Object {
            page_size,
            identity: file.identity,
            parsed: Arc::new(parsed),
            bias,
            owned_mapping,
            dependencies: Vec::new(),
            initialized: adopt.is_some(),
        });
        Ok(id)
    }
    fn object(&self, id: ObjectId) -> Result<&Object, Error> {
        self.objects
            .get(id.0)
            .ok_or(Error::Format("invalid object handle"))
    }
    pub fn entry(&self, id: ObjectId) -> Result<usize, Error> {
        let object = self.object(id)?;
        let entry = object.parsed.entry;
        if !object
            .parsed
            .segments
            .iter()
            .any(|s| s.permissions.execute && s.contains(entry, 1))
        {
            return Err(Error::Format("entry is not in an executable segment"));
        }
        object.bias.checked_add(entry).ok_or(Error::Overflow)
    }
    /// Search the handle's breadth-first dependency scope. Undefined weak symbols
    /// are not returned, but defined symbols whose address is zero are supported.
    pub fn lookup(&self, id: ObjectId, name: &str) -> Result<Option<usize>, Error> {
        self.object(id)?;
        let mut scope = vec![id];
        let mut cursor = 0;
        while cursor < scope.len() {
            let object = self.object(scope[cursor])?;
            if let Some(symbol) = object.parsed.export(name.as_bytes()) {
                return Ok(Some(self.symbol_address(object, symbol, true)?));
            }
            for dependency in &object.dependencies {
                if !scope.contains(dependency) {
                    scope.push(*dependency);
                }
            }
            cursor += 1;
        }
        Ok(self
            .exports
            .iter()
            .find(|(n, _)| n == name.as_bytes())
            .map(|(_, a)| *a))
    }
    /// Search the complete process-wide interposition scope.
    pub fn lookup_global(&self, name: &str) -> Result<Option<usize>, Error> {
        self.resolve_global(name.as_bytes(), true)
    }
    fn resolve_global(&self, name: &[u8], allow_tls: bool) -> Result<Option<usize>, Error> {
        for object in &self.objects {
            if let Some(symbol) = object.parsed.export(name) {
                return Ok(Some(self.symbol_address(object, symbol, allow_tls)?));
            }
        }
        Ok(self
            .exports
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, a)| *a))
    }
    fn symbol_address(
        &self,
        object: &Object,
        symbol: &Symbol,
        allow_tls: bool,
    ) -> Result<usize, Error> {
        if !symbol.tls {
            return symbol_address(object, symbol);
        }
        if !allow_tls {
            return Err(Error::Unsupported("TLS symbol in a non-TLS relocation"));
        }
        let start = scarlet_abi::tls::aarch64_elf_tls_offset(
            object.parsed.tls_alignment,
            object
                .parsed
                .tls
                .as_ref()
                .ok_or(Error::Format("TLS symbol has no template"))?
                .memory_size,
        )
        .ok_or(Error::Unsupported("main static TLS exceeds native reserve"))?;
        self.platform
            .static_tls_address(start.checked_add(symbol.value).ok_or(Error::Overflow)?)
    }
    fn resolve_symbol(&self, object: &Object, index: usize) -> Result<usize, Error> {
        if index == 0 {
            return Ok(0);
        }
        let symbol = object
            .parsed
            .symbols
            .get(index)
            .ok_or(Error::Format("relocation symbol index is out of bounds"))?;
        if symbol.defined && (symbol.binding == 0 || symbol.visibility != 0) {
            return self.symbol_address(object, symbol, false);
        }
        if let Some(address) = self.resolve_global(&symbol.name, false)? {
            return Ok(address);
        }
        if symbol.defined {
            return self.symbol_address(object, symbol, false);
        }
        if symbol.binding == 2 {
            return Ok(0);
        }
        Err(Error::MissingSymbol(
            String::from_utf8_lossy(&symbol.name).into_owned(),
        ))
    }
    fn relocation_patches(
        &self,
        id: ObjectId,
        patches: &mut Vec<(usize, u64)>,
    ) -> Result<(), Error> {
        let object = self.object(id)?;
        for relocation in &object.parsed.relocations {
            if relocation.kind == 0 {
                continue;
            }
            let base = if self.machine.is_relative(relocation.kind) {
                object.bias
            } else {
                self.resolve_symbol(object, relocation.symbol)?
            };
            // ELF64 relocation arithmetic is modulo 2^64, including negative
            // addends. Range validation applies to writes, not encoded values.
            let value = if self.machine.ignores_addend(relocation.kind) {
                base as u64
            } else {
                (base as u64).wrapping_add(relocation.addend as u64)
            };
            let address = object
                .bias
                .checked_add(relocation.offset)
                .ok_or(Error::Overflow)?;
            patches.push((address, value));
        }
        Ok(())
    }
    fn protect(&mut self, id: ObjectId) -> Result<(), Error> {
        let object = self.object(id)?;
        let page_size = object.page_size;
        let mut ranges: Vec<(usize, usize, Permissions)> = Vec::new();
        let mut page = object.parsed.min_vaddr;
        while page < object.parsed.max_vaddr {
            let mut permissions = Permissions::default();
            let mut loaded = false;
            let mut relro = false;
            for segment in &object.parsed.segments {
                let start = page.max(segment.vaddr);
                let end = (page + page_size).min(segment.vaddr + segment.memory_size);
                if start >= end {
                    continue;
                }
                loaded = true;
                permissions.read |= segment.permissions.read;
                permissions.execute |= segment.permissions.execute;
                if segment.permissions.write {
                    if let Some((begin, limit)) = object.parsed.relro {
                        relro |= start < limit && end > begin;
                        permissions.write |= start < begin || end > limit;
                    } else {
                        permissions.write = true;
                    }
                }
            }
            if relro && permissions.write {
                return Err(Error::Unsupported(
                    "RELRO shares a protection page with writable data",
                ));
            }
            if permissions.write && permissions.execute {
                return Err(Error::Unsupported("writable executable shared page"));
            }
            if object.owned_mapping.is_some() || loaded {
                let address = object.bias.checked_add(page).ok_or(Error::Overflow)?;
                if let Some((start, size, previous)) = ranges.last_mut() {
                    if *previous == permissions && *start + *size == address {
                        *size += page_size;
                    } else {
                        ranges.push((address, page_size, permissions));
                    }
                } else {
                    ranges.push((address, page_size, permissions));
                }
            }
            page += page_size;
        }
        if let Some((base, _)) = object.owned_mapping {
            let image_base = object.bias + object.parsed.min_vaddr;
            if image_base > base {
                ranges.insert(0, (base, image_base - base, Permissions::default()));
            }
        }
        for (address, size, permissions) in ranges {
            self.platform.protect(address, size, permissions)?;
        }
        Ok(())
    }
    /// Return this object's DT_INIT then DT_INIT_ARRAY addresses. Does not execute
    /// untrusted code. Zero and all-ones sentinel entries are omitted.
    pub fn constructors(&mut self, id: ObjectId) -> Result<Vec<usize>, Error> {
        let object = self.object(id)?;
        let bias = object.bias;
        let init = object.parsed.init;
        let array = object.parsed.init_array;
        let mut result = Vec::new();
        if let Some(init) = init
            && init != 0
        {
            result.push(bias.checked_add(init).ok_or(Error::Overflow)?);
        }
        if let Some((array, count)) = array {
            for i in 0..count {
                let address = bias
                    .checked_add(array)
                    .and_then(|a| a.checked_add(i * 8))
                    .ok_or(Error::Overflow)?;
                let mut bytes = [0u8; 8];
                self.platform.read(address, &mut bytes)?;
                let target =
                    usize::try_from(u64::from_le_bytes(bytes)).map_err(|_| Error::Overflow)?;
                if target != 0 && target != usize::MAX {
                    result.push(target);
                }
            }
        }
        for target in &result {
            if !self.objects.iter().any(|o| {
                o.parsed.segments.iter().any(|s| {
                    s.permissions.execute
                        && target.checked_sub(o.bias).is_some_and(|v| s.contains(v, 1))
                })
            }) {
                return Err(Error::Format(
                    "constructor is outside executable loaded segments",
                ));
            }
        }
        Ok(result)
    }
    /// Mark and return dependency-first initializers once. Cycles are visited
    /// once; a failure leaves every pending object's initialized state unchanged.
    /// The caller must execute the returned functions before exposing loaded code.
    pub fn take_pending_initializers(&mut self) -> Result<Vec<usize>, Error> {
        let mut state = vec![0u8; self.objects.len()];
        let mut order = Vec::new();
        for i in 0..self.objects.len() {
            self.visit_initializers(ObjectId(i), &mut state, &mut order);
        }
        let mut result = Vec::new();
        for id in &order {
            result.extend(self.constructors(*id)?);
        }
        for id in order {
            self.objects[id.0].initialized = true;
        }
        Ok(result)
    }
    fn visit_initializers(&self, id: ObjectId, state: &mut [u8], order: &mut Vec<ObjectId>) {
        if state[id.0] != 0 || self.objects[id.0].initialized {
            return;
        }
        state[id.0] = 1;
        for dependency in &self.objects[id.0].dependencies {
            self.visit_initializers(*dependency, state, order);
        }
        state[id.0] = 2;
        order.push(id);
    }
}
impl<P: Platform> Drop for LoaderContext<P> {
    fn drop(&mut self) {
        for object in self.objects.drain(..) {
            if let Some((address, size)) = object.owned_mapping {
                self.platform.unmap(address, size);
            }
        }
    }
}
fn symbol_address(object: &Object, symbol: &Symbol) -> Result<usize, Error> {
    if symbol.absolute {
        Ok(symbol.value)
    } else {
        object.bias.checked_add(symbol.value).ok_or(Error::Overflow)
    }
}

#[cfg(test)]
extern crate std;
#[cfg(test)]
mod tests;
