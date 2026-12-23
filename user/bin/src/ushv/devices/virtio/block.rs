//! A disk whose content is in a file.

use alloc::string::String;
use alloc::vec::Vec;
use scarlet_std::fs::{File, OpenOptions};
use scarlet_std::io::SeekFrom;
use scarlet_std::sync::Mutex;

use super::{Broken, Chain, VirtioDevice};

const SECTOR: u64 = 512;
const ID_LENGTH: usize = 20;
/// How much goes to or from the file at once.
const CHUNK: usize = 128 * 1024;

const FEATURE_READ_ONLY: u64 = 1 << 5;

const REQUEST_IN: u32 = 0;
const REQUEST_OUT: u32 = 1;
const REQUEST_GET_ID: u32 = 8;

const STATUS_OK: u8 = 0;
const STATUS_IO_ERROR: u8 = 1;
const STATUS_UNSUPPORTED: u8 = 2;

pub struct Block {
    file: Mutex<File>,
    sectors: u64,
    read_only: bool,
    id: [u8; ID_LENGTH],
}

impl Block {
    /// Use the file at `path`, whose incomplete last sector the guest does not
    /// see.
    pub fn open(path: &str, read_only: bool) -> Result<Self, String> {
        let error = |error| alloc::format!("cannot open the disk {}: {:?}", path, error);
        let mut file = OpenOptions::new()
            .read(true)
            .write(!read_only)
            .open(path)
            .map_err(error)?;
        let sectors = file.seek(SeekFrom::End(0)).map_err(error)? / SECTOR;
        let name = path.rsplit('/').next().unwrap_or(path).as_bytes();
        let mut id = [0; ID_LENGTH];
        let length = name.len().min(ID_LENGTH);
        id[..length].copy_from_slice(&name[..length]);
        Ok(Self {
            file: Mutex::new(file),
            sectors,
            read_only,
            id,
        })
    }

    /// Where a transfer starts in the file, if all of it is on the disk.
    fn position(&self, sector: u64, length: usize) -> Option<u64> {
        let count = length as u64 / SECTOR;
        let fits = length as u64 % SECTOR == 0 && sector.checked_add(count)? <= self.sectors;
        fits.then_some(sector * SECTOR)
    }

    fn read(&self, sector: u64, request: &mut Chain<'_>, length: usize) -> Result<u8, Broken> {
        let Some(position) = self.position(sector, length) else {
            return Ok(STATUS_IO_ERROR);
        };
        let mut file = self.file.lock();
        if file.seek(SeekFrom::Start(position)).is_err() {
            return Ok(STATUS_IO_ERROR);
        }
        let mut buffer = alloc::vec![0; length.min(CHUNK)];
        let mut left = length;
        while left != 0 {
            let part = left.min(CHUNK);
            match file.read(&mut buffer[..part]) {
                Ok(count) if count != 0 => {
                    request.write(&buffer[..count])?;
                    left -= count;
                }
                _ => return Ok(STATUS_IO_ERROR),
            }
        }
        Ok(STATUS_OK)
    }

    fn write(&self, sector: u64, request: &mut Chain<'_>) -> Result<u8, Broken> {
        let mut left = request.readable();
        let Some(position) = self.position(sector, left).filter(|_| !self.read_only) else {
            return Ok(STATUS_IO_ERROR);
        };
        let mut file = self.file.lock();
        if file.seek(SeekFrom::Start(position)).is_err() {
            return Ok(STATUS_IO_ERROR);
        }
        let mut buffer = alloc::vec![0; left.min(CHUNK)];
        while left != 0 {
            let count = request.read(&mut buffer)?;
            if file.write_all(&buffer[..count]).is_err() {
                return Ok(STATUS_IO_ERROR);
            }
            left -= count;
        }
        Ok(STATUS_OK)
    }
}

impl VirtioDevice for Block {
    const ID: u32 = 2;
    const QUEUES: usize = 1;

    fn features(&self) -> u64 {
        // Without a flush command, drivers take writes as final once completed.
        if self.read_only { FEATURE_READ_ONLY } else { 0 }
    }

    fn config(&self) -> Vec<u8> {
        self.sectors.to_le_bytes().into()
    }

    fn handle(&self, _queue: usize, request: &mut Chain<'_>) -> Result<(), Broken> {
        let mut header = [0; 16];
        // The last byte is the status.
        let length = request.writable().checked_sub(1).ok_or(Broken)?;
        if request.read(&mut header)? != header.len() {
            return Err(Broken);
        }
        let kind = u32::from_le_bytes(header[..4].try_into().unwrap());
        let sector = u64::from_le_bytes(header[8..].try_into().unwrap());
        let status = match kind {
            REQUEST_IN => self.read(sector, request, length)?,
            REQUEST_OUT => self.write(sector, request)?,
            REQUEST_GET_ID => {
                request.write(&self.id[..length.min(ID_LENGTH)])?;
                STATUS_OK
            }
            _ => STATUS_UNSUPPORTED,
        };
        // Skip what a failed request has not filled.
        while request.writable() > 1 {
            let rest = (request.writable() - 1).min(CHUNK);
            request.write(&alloc::vec![0; rest])?;
        }
        request.write(&[status])?;
        Ok(())
    }
}
