//! Loads what the guest boots: a Linux `Image`, an ELF file at its physical
//! addresses, or else a raw binary at [`arch::RAW_ADDRESS`].

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use scarlet_std::fs::File;
use scarlet_std::io::SeekFrom;

use crate::arch;
use crate::memory::GuestMemory;

/// A file to put into guest memory.
pub struct Source {
    path: String,
    file: File,
    size: u64,
}

pub struct Loaded {
    pub entry: u64,
    /// Where the memory that the image needs ends.
    pub end: u64,
}

impl Source {
    pub fn open(path: &str) -> Result<Self, String> {
        let error = |error| format!("cannot open {}: {:?}", path, error);
        let mut file = File::open(path).map_err(error)?;
        let size = file.seek(SeekFrom::End(0)).map_err(error)?;
        Ok(Self {
            path: path.into(),
            file,
            size,
        })
    }

    pub fn size(&self) -> u64 {
        self.size
    }

    fn read_exact(&mut self, offset: u64, data: &mut [u8]) -> Result<(), String> {
        let mut done = 0;
        if self.file.seek(SeekFrom::Start(offset)).is_ok() {
            while done < data.len() {
                match self.file.read(&mut data[done..]) {
                    Ok(count @ 1..) => done += count,
                    _ => break,
                }
            }
        }
        if done < data.len() {
            return Err(format!("cannot read {}", self.path));
        }
        Ok(())
    }

    /// Copy a part of the file to guest memory.
    fn copy(
        &mut self,
        offset: u64,
        length: u64,
        memory: &GuestMemory,
        address: u64,
    ) -> Result<(), String> {
        const CHUNK: u64 = 256 * 1024;
        if offset.checked_add(length).is_none_or(|end| end > self.size) {
            return Err(format!("{} is incomplete", self.path));
        }
        let mut buffer: Vec<u8> = alloc::vec![0; length.min(CHUNK) as usize];
        let mut done = 0;
        while done < length {
            let part = &mut buffer[..(length - done).min(CHUNK) as usize];
            self.read_exact(offset + done, part)?;
            memory
                .write(address.wrapping_add(done), part)
                .map_err(|_| format!("{} does not fit into the guest's memory", self.path))?;
            done += part.len() as u64;
        }
        Ok(())
    }

    pub fn copy_all(&mut self, memory: &GuestMemory, address: u64) -> Result<(), String> {
        self.copy(0, self.size, memory, address)
    }

    /// Load the image to boot.
    pub fn load(&mut self, memory: &GuestMemory) -> Result<Loaded, String> {
        let mut header = [0; 64];
        let length = self.size.min(64) as usize;
        self.read_exact(0, &mut header[..length])?;
        let field =
            |offset: usize| u64::from_le_bytes(header[offset..offset + 8].try_into().unwrap());

        let loaded = if header.starts_with(b"\x7fELF") {
            self.load_elf(&header, memory)?
        } else if header[56..60] == arch::LINUX_MAGIC {
            let address = memory.base().saturating_add(field(8));
            self.copy_all(memory, address)?;
            Loaded {
                entry: address,
                // The file does not have the zeroed data at its end.
                end: address.saturating_add(field(16).max(self.size)),
            }
        } else {
            self.copy_all(memory, arch::RAW_ADDRESS)?;
            Loaded {
                entry: arch::RAW_ADDRESS,
                end: arch::RAW_ADDRESS + self.size,
            }
        };
        if loaded.end > memory.end() {
            return Err(format!(
                "{} does not fit into the guest's memory",
                self.path
            ));
        }
        Ok(loaded)
    }

    fn load_elf(&mut self, header: &[u8; 64], memory: &GuestMemory) -> Result<Loaded, String> {
        const CLASS_64_LITTLE_ENDIAN: [u8; 2] = [2, 1];
        const PROGRAM_HEADER_SIZE: usize = 56;
        const LOAD: u32 = 1;
        let half = |offset: usize| u16::from_le_bytes([header[offset], header[offset + 1]]);
        let machine = half(18);
        if header[4..6] != CLASS_64_LITTLE_ENDIAN || machine != arch::ELF_MACHINE {
            return Err(format!("{} is for another architecture", self.path));
        }
        let word = |data: &[u8], offset: usize| {
            u64::from_le_bytes(data[offset..offset + 8].try_into().unwrap())
        };
        let table = word(header, 32);
        let mut entry = word(header, 24);
        let mut end = memory.base();
        for index in 0..u64::from(half(56)) {
            let mut segment = [0; PROGRAM_HEADER_SIZE];
            let position = index * u64::from(half(54));
            self.read_exact(table.saturating_add(position), &mut segment)?;
            if segment[..4] != LOAD.to_le_bytes() {
                continue;
            }
            let [offset, virtual_address, address, file_size, size] =
                [8, 16, 24, 32, 40].map(|field| word(&segment, field));
            self.copy(offset, file_size, memory, address)?;
            end = end.max(address.saturating_add(size));
            // Paging is off when the guest starts.
            let entered = word(header, 24).wrapping_sub(virtual_address);
            if entered < size {
                entry = address.wrapping_add(entered);
            }
        }
        Ok(Loaded { entry, end })
    }
}
