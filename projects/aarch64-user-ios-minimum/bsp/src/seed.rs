//! Bring a persisted root disk up to date with the app's bundled image.
//!
//! The writable disk is copied from the bundled image once and then kept
//! across app updates. Scarlet runs a guest executable only when its digest is
//! in the app's signed catalog, so an update that rebuilds a program leaves
//! the old copy on the disk unable to run. After each app update this pass
//! replaces such copies with the bundled ones and adds bundled paths the disk
//! lacks. It never changes non-ELF files, symbolic links or directories that
//! already exist, nor executables that still run.
use scarlet::{
    arch::Trapframe,
    device::{
        Device, DeviceType,
        block::{
            BlockDevice,
            request::{BlockIORequest, BlockIORequestType, BlockIOResult},
        },
    },
    fs::{
        FileObject, FileSystemError, FileSystemErrorKind, FileSystemOperations, FileType,
        core::VfsNode, drivers::ext2::Ext2FileSystem,
    },
    object::capability::{
        ControlOps, MemoryMappingInfo, MemoryMappingOps, ReadyInterest, SelectWaitOutcome,
        Selectable,
    },
};
use scarlet_hosted_devices::root_image::{RootImage, SECTOR_SIZE};
use sha2::{Digest, Sha256};
use std::{
    any::Any,
    collections::BTreeSet,
    sync::{Arc, Mutex},
};

/// Records which bundled image the disk was last updated from.
const MARKER: &str = ".scarlet-seed";
/// Prefix of the files this pass stages before publishing them by rename.
const STAGE_PREFIX: &str = ".scarlet-seed-";
const CHUNK: usize = 64 * 1024;
const O_RDONLY: u32 = 0;
const O_RDWR: u32 = 2;

pub(crate) struct Seed {
    pub image: RootImage,
    /// Identity of the bundled image, written by the app packager.
    pub id: String,
    /// ELF digests of the app's signed catalog.
    pub catalog: BTreeSet<String>,
}

#[derive(Default)]
pub(crate) struct Report {
    pub skipped: bool,
    pub replaced: usize,
    pub added: usize,
}

struct Update<'a> {
    seed: Arc<Ext2FileSystem>,
    disk: Arc<Ext2FileSystem>,
    catalog: &'a BTreeSet<String>,
    report: Report,
}

/// Run before the guest starts, on its own handle to the persisted disk.
pub(crate) fn update(image: RootImage, seed: Seed) -> Result<Report, FileSystemError> {
    let device = Arc::new(HostDisk::new(image));
    let disk = Ext2FileSystem::new(device.clone())?;
    let disk_root = disk.root_node();
    if read_marker(&disk, &disk_root)?.as_deref() == Some(seed.id.as_str()) {
        return Ok(Report {
            skipped: true,
            ..Report::default()
        });
    }
    let seed_fs = Ext2FileSystem::new(Arc::new(HostDisk::new(seed.image)))?;
    let seed_root = seed_fs.root_node();
    let mut update = Update {
        seed: seed_fs,
        disk: disk.clone(),
        catalog: &seed.catalog,
        report: Report::default(),
    };
    update.directory(&seed_root, &disk_root)?;
    // Publish the marker last: an interrupted pass runs again on the next boot.
    device.sync()?;
    update.write_file(&disk_root, MARKER, 0o644, |file| {
        write_all(file, 0, seed.id.as_bytes())
    })?;
    device.sync()?;
    Ok(update.report)
}

impl Update<'_> {
    fn directory(
        &mut self,
        seed_dir: &Arc<dyn VfsNode>,
        disk_dir: &Arc<dyn VfsNode>,
    ) -> Result<(), FileSystemError> {
        for entry in self.seed.readdir(seed_dir)? {
            let name = entry.name;
            if name == "." || name == ".." || name == "lost+found" || name.starts_with(MARKER) {
                continue;
            }
            let seed_node = self.seed.lookup(seed_dir, &name)?;
            let seed_type = seed_node.file_type()?;
            let disk_node = match self.disk.lookup(disk_dir, &name) {
                Ok(node) => node,
                Err(error) if error.kind == FileSystemErrorKind::NotFound => {
                    self.add(&seed_node, seed_type, disk_dir, &name)?;
                    continue;
                }
                Err(error) => return Err(error),
            };
            match (seed_type, disk_node.file_type()?) {
                (FileType::Directory, FileType::Directory) => {
                    self.directory(&seed_node, &disk_node)?;
                }
                (FileType::RegularFile, FileType::RegularFile) => {
                    // Close the disk file first: ext2 frees a replaced inode
                    // only once nothing holds it open.
                    let stale = {
                        let seed_file = self.seed.open(&seed_node, O_RDONLY)?;
                        let disk_file = self.disk.open(&disk_node, O_RDONLY)?;
                        is_elf(&seed_file)? && is_elf(&disk_file)? && !self.runs(&disk_file)?
                    };
                    drop(disk_node);
                    if stale {
                        self.copy(&seed_node, disk_dir, &name)?;
                        self.report.replaced += 1;
                    }
                }
                // The guest owns everything else it already has.
                _ => {}
            }
        }
        Ok(())
    }

    fn add(
        &mut self,
        seed_node: &Arc<dyn VfsNode>,
        seed_type: FileType,
        disk_dir: &Arc<dyn VfsNode>,
        name: &String,
    ) -> Result<(), FileSystemError> {
        match seed_type {
            FileType::Directory => {
                let created = self.disk.create(
                    disk_dir,
                    name,
                    FileType::Directory,
                    mode(seed_node, 0o755)?,
                )?;
                self.directory(seed_node, &created)?;
            }
            FileType::SymbolicLink(_) => {
                let target = seed_node.read_link()?;
                self.disk
                    .create(disk_dir, name, FileType::SymbolicLink(target), 0o777)?;
            }
            FileType::RegularFile => self.copy(seed_node, disk_dir, name)?,
            // Device nodes and other special files come from the guest at run time.
            _ => return Ok(()),
        }
        self.report.added += 1;
        Ok(())
    }

    fn runs(&self, file: &Arc<dyn FileObject>) -> Result<bool, FileSystemError> {
        let mut digest = Sha256::new();
        let mut buffer = vec![0; CHUNK];
        let mut offset = 0;
        loop {
            let count = read(file, offset, &mut buffer)?;
            if count == 0 {
                break;
            }
            digest.update(&buffer[..count]);
            offset += count as u64;
        }
        Ok(self.catalog.contains(&format!("{:x}", digest.finalize())))
    }

    fn copy(
        &self,
        seed_node: &Arc<dyn VfsNode>,
        disk_dir: &Arc<dyn VfsNode>,
        name: &String,
    ) -> Result<(), FileSystemError> {
        let source = self.seed.open(seed_node, O_RDONLY)?;
        self.write_file(disk_dir, name, mode(seed_node, 0o644)?, |file| {
            let mut buffer = vec![0; CHUNK];
            let mut offset = 0;
            loop {
                let count = read(&source, offset, &mut buffer)?;
                if count == 0 {
                    return Ok(());
                }
                write_all(file, offset, &buffer[..count])?;
                offset += count as u64;
            }
        })
    }

    /// Remove `name`, then stage its replacement and rename it into place once
    /// it is complete. A pass interrupted before the rename finds the path
    /// missing next time and adds it again. Creating the stage frees the
    /// removed inode: ext2 reclaims unlinked inodes at the next allocation.
    fn write_file(
        &self,
        dir: &Arc<dyn VfsNode>,
        name: &str,
        mode: u32,
        fill: impl FnOnce(&Arc<dyn FileObject>) -> Result<(), FileSystemError>,
    ) -> Result<(), FileSystemError> {
        let stage = format!("{STAGE_PREFIX}{name}");
        for path in [stage.as_str(), name] {
            match self.disk.remove(dir, &path.into()) {
                Err(error) if error.kind != FileSystemErrorKind::NotFound => return Err(error),
                _ => {}
            }
        }
        let node = self.disk.create(dir, &stage, FileType::RegularFile, mode)?;
        let file = self.disk.open(&node, O_RDWR)?;
        fill(&file)?;
        file.sync()
            .map_err(|_| error(FileSystemErrorKind::IoError, "Cannot sync an updated file"))?;
        drop(file);
        self.disk.rename(dir, &stage, dir, &name.into())
    }
}

/// Synchronous access to a root image while the guest is not running.
///
/// Freeing a replaced file writes its bitmaps and counts block by block. The
/// guest's root device syncs every request, which makes that take minutes, so
/// this device leaves syncing to `sync`.
struct HostDisk {
    image: RootImage,
    pending: Mutex<Vec<Box<BlockIORequest>>>,
}

impl HostDisk {
    fn new(image: RootImage) -> Self {
        Self {
            image,
            pending: Mutex::new(Vec::new()),
        }
    }

    fn sync(&self) -> Result<(), FileSystemError> {
        self.image
            .sync()
            .map_err(|_| error(FileSystemErrorKind::IoError, "Cannot sync the root disk"))
    }
}

impl Device for HostDisk {
    fn name(&self) -> &'static str {
        "hostroot-update"
    }

    fn device_type(&self) -> DeviceType {
        DeviceType::Block
    }

    fn as_any(&self) -> &dyn Any {
        self
    }

    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }

    fn as_block_device(&self) -> Option<&dyn BlockDevice> {
        Some(self)
    }

    fn into_block_device(self: Arc<Self>) -> Option<Arc<dyn BlockDevice>> {
        Some(self)
    }
}

impl ControlOps for HostDisk {}

impl MemoryMappingOps for HostDisk {
    fn get_mapping_info(&self, _: usize, _: usize) -> Result<MemoryMappingInfo, &'static str> {
        Err("Root block requests use positional I/O")
    }

    fn supports_mmap(&self) -> bool {
        false
    }
}

impl Selectable for HostDisk {
    fn wait_until_ready(
        &self,
        _: ReadyInterest,
        _: &mut Trapframe,
        _: Option<u64>,
        _: u64,
    ) -> SelectWaitOutcome {
        SelectWaitOutcome::Ready
    }
}

impl BlockDevice for HostDisk {
    fn get_disk_name(&self) -> &'static str {
        self.name()
    }

    fn get_disk_size(&self) -> usize {
        self.image.size()
    }

    fn get_sector_size(&self) -> usize {
        SECTOR_SIZE
    }

    fn enqueue_request(&self, request: Box<BlockIORequest>) {
        self.pending.lock().unwrap().push(request);
    }

    fn process_requests(&self) -> Vec<BlockIOResult> {
        let pending = std::mem::take(&mut *self.pending.lock().unwrap());
        self.submit_requests(pending)
    }

    fn submit_requests(&self, requests: Vec<Box<BlockIORequest>>) -> Vec<BlockIOResult> {
        requests
            .into_iter()
            .map(|mut request| {
                let result = if request.sector_count.checked_mul(SECTOR_SIZE)
                    != Some(request.buffer.len())
                {
                    Err("Invalid root-image request length")
                } else {
                    match request.request_type {
                        BlockIORequestType::Read => {
                            self.image.read_sectors(request.sector, &mut request.buffer)
                        }
                        BlockIORequestType::Write => self
                            .image
                            .write_sectors_unsynced(request.sector, &request.buffer),
                    }
                    .map_err(|_| "Root image I/O failed")
                };
                BlockIOResult { request, result }
            })
            .collect()
    }
}

fn read_marker(
    disk: &Arc<Ext2FileSystem>,
    root: &Arc<dyn VfsNode>,
) -> Result<Option<String>, FileSystemError> {
    let node = match disk.lookup(root, &MARKER.into()) {
        Ok(node) => node,
        Err(error) if error.kind == FileSystemErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let file = disk.open(&node, O_RDONLY)?;
    let mut buffer = vec![0; 256];
    let count = read(&file, 0, &mut buffer)?;
    Ok(String::from_utf8(buffer[..count].to_vec()).ok())
}

fn is_elf(file: &Arc<dyn FileObject>) -> Result<bool, FileSystemError> {
    let mut magic = [0; 4];
    Ok(read(file, 0, &mut magic)? == magic.len() && magic == *b"\x7fELF")
}

fn mode(node: &Arc<dyn VfsNode>, fallback: u32) -> Result<u32, FileSystemError> {
    Ok(node
        .metadata()?
        .permissions
        .inode()
        .map_or(fallback, |access| access.mode & 0o7777))
}

fn read(
    file: &Arc<dyn FileObject>,
    offset: u64,
    buffer: &mut [u8],
) -> Result<usize, FileSystemError> {
    file.read_at(offset, buffer).map_err(|_| {
        error(
            FileSystemErrorKind::IoError,
            "Cannot read a root image file",
        )
    })
}

fn write_all(
    file: &Arc<dyn FileObject>,
    mut offset: u64,
    mut bytes: &[u8],
) -> Result<(), FileSystemError> {
    while !bytes.is_empty() {
        let count = file
            .write_at(offset, bytes)
            .ok()
            .filter(|&count| count != 0 && count <= bytes.len())
            .ok_or_else(|| error(FileSystemErrorKind::IoError, "Cannot write an updated file"))?;
        bytes = &bytes[count..];
        offset += count as u64;
    }
    Ok(())
}

fn error(kind: FileSystemErrorKind, message: &'static str) -> FileSystemError {
    FileSystemError::new(kind, message)
}
