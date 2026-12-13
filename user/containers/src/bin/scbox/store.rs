//! The image store: blobs as pulled, layers unpacked once each, and the
//! images the store holds by reference.
//!
//! ```text
//! /var/lib/scbox/blobs/sha256/<hex>   manifests, configurations, layer archives
//! /var/lib/scbox/layers/v1/<hex>      unpacked layers, by uncompressed digest
//! /var/lib/scbox/containers/<id>/     each container's own files, its top layer
//! /var/lib/scbox/volumes/<name>/_data named volumes
//! /var/lib/scbox/tmp/                 work in progress
//! /var/lib/scbox/images.json          reference -> manifest and configuration
//! ```
//!
//! A blob or layer exists under its digest only once complete and checked:
//! each is made under `tmp/` and renamed into place.

use flate2::read::GzDecoder;
use scarlet_containers::image::{Compression, Digest};
use scarlet_containers::tar::{self, Kind};
use scarlet_os::environment::VfsView;
use scarlet_sys::{Syscall, syscall2};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use std::collections::BTreeMap;
use std::fs;
use std::io::{self, BufReader, Read};
use std::path::{Path, PathBuf};

pub const ROOT: &str = "/var/lib/scbox";
/// Bumped when unpacking changes, so layers are unpacked again.
const LAYER_FORMAT: &str = "v1";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Image {
    pub manifest: Digest,
    pub config: Digest,
}

/// Set a file's permission bits. Owners cannot be set here and set-id bits
/// cannot be kept: only the permission bits are.
pub fn set_mode(view: &VfsView, path: &Path, mode: u32) -> io::Result<()> {
    let text = path.to_str().ok_or(io::ErrorKind::InvalidInput)?;
    let handle = view
        .open(text, 0)
        .map_err(|_| io::Error::other("cannot open to set its mode"))?;
    // SAFETY: the handle is live for the call, and the mode is a scalar.
    let status = unsafe {
        syscall2(
            Syscall::FileSetMode,
            handle.as_raw() as usize,
            (mode & 0o777) as usize,
        )
    };
    if status != 0 {
        return Err(io::Error::other("cannot set the mode"));
    }
    Ok(())
}

pub struct Store {
    root: PathBuf,
}

fn error(what: impl std::fmt::Display, error: io::Error) -> String {
    format!("{what}: {error}")
}

impl Store {
    pub fn open() -> Result<Self, String> {
        let store = Self {
            root: PathBuf::from(ROOT),
        };
        for directory in [
            store.root.join("blobs/sha256"),
            store.root.join("layers").join(LAYER_FORMAT),
            store.root.join("containers"),
            store.root.join("tmp"),
        ] {
            fs::create_dir_all(&directory).map_err(|e| error(directory.display(), e))?;
        }
        Ok(store)
    }

    pub fn blob_path(&self, digest: &Digest) -> PathBuf {
        self.root.join("blobs/sha256").join(digest.hex())
    }

    pub fn layer_path(&self, diff_id: &Digest) -> PathBuf {
        self.root
            .join("layers")
            .join(LAYER_FORMAT)
            .join(diff_id.hex())
    }

    /// The layer of a container's own files, over its image's: the host's
    /// resolver configuration and a hosts file, as Docker gives a container.
    pub fn container_layer(&self, id: &str) -> Result<PathBuf, String> {
        let layer = self.root.join("containers").join(id);
        let etc = layer.join("etc");
        fs::create_dir_all(&etc).map_err(|e| error(etc.display(), e))?;
        let hosts = "127.0.0.1\tlocalhost\n::1\tlocalhost ip6-localhost ip6-loopback\n";
        fs::write(etc.join("hosts"), hosts).map_err(|e| error(etc.display(), e))?;
        if let Ok(resolver) = fs::read("/etc/resolv.conf") {
            fs::write(etc.join("resolv.conf"), resolver).map_err(|e| error(etc.display(), e))?;
        }
        Ok(layer)
    }

    /// Remove the layers of containers that no longer exist.
    /// A layer changed in the last few minutes may belong to a run that has
    /// made it and not yet created its container, so it is left for later.
    pub fn sweep_containers(&self, live: &[String]) {
        const SETTLED: std::time::Duration = std::time::Duration::from_secs(300);
        let Ok(entries) = fs::read_dir(self.root.join("containers")) else {
            return;
        };
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            let settled = entry
                .metadata()
                .and_then(|metadata| metadata.modified())
                .ok()
                .and_then(|modified| modified.elapsed().ok())
                .is_some_and(|age| age >= SETTLED);
            if !live.contains(&name) && settled {
                let _ = fs::remove_dir_all(entry.path());
            }
        }
    }

    pub fn volume_path(&self, name: &str) -> PathBuf {
        self.root.join("volumes").join(name).join("_data")
    }

    /// Make the volume `name` with what `fill` puts in its directory. It
    /// appears only once filled; if another command made it meanwhile,
    /// that one is kept.
    pub fn create_volume(
        &self,
        name: &str,
        fill: impl FnOnce(&Path) -> Result<(), String>,
    ) -> Result<PathBuf, String> {
        let volumes = self.root.join("volumes");
        fs::create_dir_all(&volumes).map_err(|e| error(volumes.display(), e))?;
        let scratch = self.scratch("volume");
        let result = (|| {
            let data = scratch.join("_data");
            fs::create_dir_all(&data).map_err(|e| error(data.display(), e))?;
            fill(&data)?;
            set_mode(
                &VfsView::current().map_err(|_| "no current View")?,
                &data,
                0o755,
            )
            .map_err(|e| error(data.display(), e))?;
            let target = volumes.join(name);
            if fs::rename(&scratch, &target).is_err() && !self.volume_path(name).is_dir() {
                return Err(format!("cannot create volume {name}"));
            }
            Ok(self.volume_path(name))
        })();
        let _ = fs::remove_dir_all(&scratch);
        result
    }

    /// The volumes' names, sorted.
    pub fn volumes(&self) -> Result<Vec<String>, String> {
        let volumes = self.root.join("volumes");
        let entries = match fs::read_dir(&volumes) {
            Ok(entries) => entries,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(error(volumes.display(), e)),
        };
        let mut names = entries
            .filter_map(|entry| entry.ok()?.file_name().into_string().ok())
            .collect::<Vec<_>>();
        names.sort();
        Ok(names)
    }

    /// Remove the volume `name` and what is in it.
    pub fn remove_volume(&self, name: &str) -> Result<(), String> {
        let volume = self.root.join("volumes").join(name);
        if !volume.is_dir() {
            return Err(format!("no such volume: {name}"));
        }
        fs::remove_dir_all(&volume).map_err(|e| error(volume.display(), e))
    }

    /// A fresh path under `tmp/`.
    pub fn scratch(&self, name: &str) -> PathBuf {
        let mut random = [0u8; 8];
        let _ = getrandom::getrandom(&mut random);
        self.root.join("tmp").join(format!(
            "{name}-{}",
            scarlet_containers::image::hex(&random)
        ))
    }

    pub fn read_blob(&self, digest: &Digest) -> Result<Vec<u8>, String> {
        fs::read(self.blob_path(digest)).map_err(|e| error(digest, e))
    }

    pub fn write_blob(&self, digest: &Digest, bytes: &[u8]) -> Result<(), String> {
        let path = self.blob_path(digest);
        if path.exists() {
            return Ok(());
        }
        let scratch = self.scratch("blob");
        fs::write(&scratch, bytes).map_err(|e| error(scratch.display(), e))?;
        fs::rename(&scratch, &path).map_err(|e| error(path.display(), e))
    }

    fn images_path(&self) -> PathBuf {
        self.root.join("images.json")
    }

    pub fn images(&self) -> Result<BTreeMap<String, Image>, String> {
        match fs::read(self.images_path()) {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .map_err(|e| format!("{}: {e}", self.images_path().display())),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(BTreeMap::new()),
            Err(e) => Err(error(self.images_path().display(), e)),
        }
    }

    pub fn set_images(&self, images: &BTreeMap<String, Image>) -> Result<(), String> {
        let text = serde_json::to_vec_pretty(images).map_err(|e| e.to_string())?;
        let scratch = self.scratch("images");
        fs::write(&scratch, text).map_err(|e| error(scratch.display(), e))?;
        let _ = fs::remove_file(self.images_path());
        fs::rename(&scratch, self.images_path()).map_err(|e| error(self.images_path().display(), e))
    }

    /// Unpack the layer archive `blob` as the layer `diff_id`, checking the
    /// uncompressed archive against it.
    pub fn unpack(
        &self,
        blob: &Path,
        compression: Compression,
        diff_id: &Digest,
    ) -> Result<Unpacked, String> {
        let target = self.scratch("layer");
        fs::create_dir(&target).map_err(|e| error(target.display(), e))?;
        let result = (|| {
            let file = fs::File::open(blob).map_err(|e| error(blob.display(), e))?;
            let archive: Box<dyn Read> = match compression {
                Compression::None => Box::new(BufReader::new(file)),
                Compression::Gzip => Box::new(GzDecoder::new(BufReader::new(file))),
            };
            let mut hashing = Hashing {
                inner: archive,
                hasher: Sha256::new(),
            };
            let mut unpacker = Unpacker::new(&target)?;
            tar::for_each_entry(&mut hashing, |entry, contents| {
                unpacker.entry(entry, contents)
            })
            .map_err(|e| format!("unpacking {diff_id}: {e}"))?;
            // The digest covers the archive to its end.
            io::copy(&mut hashing, &mut io::sink())
                .map_err(|e| format!("unpacking {diff_id}: {e}"))?;
            if Digest::from_hasher(hashing.hasher) != *diff_id {
                return Err(format!(
                    "{diff_id}: the unpacked layer does not match its digest"
                ));
            }
            unpacker.finish()
        })();
        match result {
            Ok(unpacked) => {
                let path = self.layer_path(diff_id);
                fs::rename(&target, &path).map_err(|e| error(path.display(), e))?;
                Ok(unpacked)
            }
            Err(failure) => {
                let _ = fs::remove_dir_all(&target);
                Err(failure)
            }
        }
    }

    /// Remove the blobs and layers no image refers to.
    pub fn prune(&self, keep_blobs: &[Digest], keep_layers: &[Digest]) -> Result<usize, String> {
        let mut removed = 0;
        for (directory, keep) in [
            (self.root.join("blobs/sha256"), keep_blobs),
            (self.root.join("layers").join(LAYER_FORMAT), keep_layers),
        ] {
            for entry in fs::read_dir(&directory).map_err(|e| error(directory.display(), e))? {
                let entry = entry.map_err(|e| error(directory.display(), e))?;
                let name = entry.file_name().to_string_lossy().into_owned();
                if keep.iter().any(|digest| digest.hex() == name) {
                    continue;
                }
                let path = entry.path();
                let result = if path.is_dir() {
                    fs::remove_dir_all(&path)
                } else {
                    fs::remove_file(&path)
                };
                result.map_err(|e| error(path.display(), e))?;
                removed += 1;
            }
        }
        // Leftovers of interrupted pulls.
        let tmp = self.root.join("tmp");
        if let Ok(entries) = fs::read_dir(&tmp) {
            for entry in entries.flatten() {
                let path = entry.path();
                let _ = if path.is_dir() {
                    fs::remove_dir_all(&path)
                } else {
                    fs::remove_file(&path)
                };
            }
        }
        Ok(removed)
    }
}

struct Hashing<R> {
    inner: R,
    hasher: Sha256,
}

impl<R: Read> Read for Hashing<R> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let count = self.inner.read(buffer)?;
        self.hasher.update(&buffer[..count]);
        Ok(count)
    }
}

/// What unpacking a layer left out.
#[derive(Default)]
pub struct Unpacked {
    /// Devices, FIFOs and the like, which a layer directory cannot hold.
    pub skipped: usize,
}

/// Makes a layer's entries in a directory.
struct Unpacker {
    root: PathBuf,
    view: VfsView,
    /// Directory modes, applied last so a read-only directory can be filled.
    directories: Vec<(PathBuf, u32)>,
    unpacked: Unpacked,
}

impl Unpacker {
    fn new(root: &Path) -> Result<Self, String> {
        Ok(Self {
            root: root.to_owned(),
            view: VfsView::current().map_err(|_| "no current View")?,
            directories: Vec::new(),
            unpacked: Unpacked::default(),
        })
    }

    fn set_mode(&self, path: &Path, mode: u32) -> io::Result<()> {
        set_mode(&self.view, path, mode)
    }

    /// The path of an entry, making missing parent directories and refusing
    /// to go through a symbolic link an earlier entry made.
    fn prepare(&self, relative: &str) -> io::Result<PathBuf> {
        let mut path = self.root.clone();
        let parts: Vec<&str> = relative.split('/').collect();
        for part in &parts[..parts.len() - 1] {
            path.push(part);
            match fs::symlink_metadata(&path) {
                Ok(metadata) if metadata.file_type().is_symlink() => {
                    return Err(io::Error::other(format!(
                        "{relative}: goes through a symbolic link"
                    )));
                }
                Ok(metadata) if metadata.is_dir() => {}
                Ok(_) => {
                    return Err(io::Error::other(format!(
                        "{relative}: parent is not a directory"
                    )));
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => fs::create_dir(&path)?,
                Err(error) => return Err(error),
            }
        }
        path.push(parts[parts.len() - 1]);
        Ok(path)
    }

    /// Remove what an earlier entry made at `path`, keeping a directory if
    /// the new entry is one too.
    fn replace(path: &Path, directory: bool) -> io::Result<()> {
        match fs::symlink_metadata(path) {
            Ok(metadata) if metadata.is_dir() && !metadata.file_type().is_symlink() => {
                if directory {
                    Ok(())
                } else {
                    fs::remove_dir_all(path)
                }
            }
            Ok(_) => fs::remove_file(path),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error),
        }
    }

    fn entry(&mut self, entry: &tar::Entry, contents: &mut dyn Read) -> io::Result<()> {
        if entry.path.is_empty() {
            return Ok(());
        }
        let path = self.prepare(&entry.path)?;
        match &entry.kind {
            Kind::Directory => {
                Self::replace(&path, true)?;
                if !path.exists() {
                    fs::create_dir(&path)?;
                }
                self.directories.push((path, entry.mode));
            }
            Kind::File => {
                Self::replace(&path, false)?;
                let mut file = fs::File::create(&path)?;
                io::copy(contents, &mut file)?;
                let modified = std::time::UNIX_EPOCH + std::time::Duration::from_secs(entry.mtime);
                let _ = file.set_modified(modified);
                drop(file);
                self.set_mode(&path, entry.mode)?;
            }
            Kind::Symlink(target) => {
                Self::replace(&path, false)?;
                #[allow(deprecated)]
                fs::soft_link(target, &path)?;
            }
            Kind::HardLink(source) => {
                let source = self.prepare(source)?;
                Self::replace(&path, false)?;
                fs::hard_link(&source, &path)?;
            }
            Kind::Other(_) => self.unpacked.skipped += 1,
        }
        Ok(())
    }

    fn finish(self) -> Result<Unpacked, String> {
        // Deepest first, so a parent closed to writing comes last.
        for (path, mode) in self.directories.iter().rev() {
            self.set_mode(path, *mode)
                .map_err(|e| error(path.display(), e))?;
        }
        Ok(self.unpacked)
    }
}
