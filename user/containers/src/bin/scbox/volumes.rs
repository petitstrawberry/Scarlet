//! Named volumes: directories of the store a container mounts by name
//! (`-v NAME:/path`), kept until they are removed. They live on the data
//! disk, where Linux ownership holds and a new build of scbox keeps them.
//!
//! A volume made for a container starts with what the image has at the
//! path it is mounted on, as docker's do.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use scarlet_os::environment::VfsView;

use crate::store::{self, Store};

/// A volume's name as docker takes it: a letter or digit, then letters,
/// digits, `_`, `.` or `-`.
pub fn check_name(name: &str) -> Result<(), String> {
    let mut characters = name.chars();
    let valid = characters
        .next()
        .is_some_and(|first| first.is_ascii_alphanumeric())
        && characters.all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'));
    if valid {
        Ok(())
    } else {
        Err(format!(
            "{name} is not a volume name: a letter or digit, then letters, digits, '_', '.' or '-'"
        ))
    }
}

/// Whether a `-v` source names a volume rather than a directory.
pub fn is_named(source: &str) -> bool {
    !source.starts_with('/')
}

/// The volume `name`'s directory, made if there is none. A new volume
/// gets what `layers` (the image's, topmost first) have at `destination`.
pub fn prepare(
    store: &Store,
    name: &str,
    layers: &[PathBuf],
    destination: &str,
) -> Result<PathBuf, String> {
    check_name(name)?;
    let data = store.volume_path(name);
    if data.is_dir() {
        return Ok(data);
    }
    store.create_volume(name, |data| {
        let relative = destination.trim_start_matches('/');
        let view = VfsView::current().map_err(|_| "no current View")?;
        copy_merged(&view, layers, Path::new(relative), data)
            .map_err(|error| format!("cannot fill volume {name} from {destination}: {error}"))
    })
}

/// Copy the directory `relative` as the overlay of `layers` (topmost first)
/// shows it into `target`, which exists. Owners are root's, as the layers'
/// are; modes are 0755 for directories and executables, otherwise 0644, as
/// the store can tell only whether a file may be executed.
fn copy_merged(
    view: &VfsView,
    layers: &[PathBuf],
    relative: &Path,
    target: &Path,
) -> io::Result<()> {
    let mut seen = std::collections::BTreeSet::new();
    let mut entries = Vec::new();
    for (index, layer) in layers.iter().enumerate() {
        let directory = layer.join(relative);
        match fs::symlink_metadata(&directory) {
            Ok(metadata) if metadata.is_dir() && !metadata.file_type().is_symlink() => {}
            // Something else here hides the lower layers' directory.
            Ok(_) => break,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        }
        let mut opaque = false;
        for entry in fs::read_dir(&directory)? {
            let name = entry?.file_name();
            let Some(text) = name.to_str() else {
                continue;
            };
            if text == ".wh..wh..opq" {
                opaque = true;
            } else if let Some(hidden) = text.strip_prefix(".wh.") {
                seen.insert(hidden.to_owned());
            } else if seen.insert(text.to_owned()) {
                entries.push((index, text.to_owned()));
            }
        }
        if opaque {
            break;
        }
    }
    for (index, name) in entries {
        let source = layers[index].join(relative).join(&name);
        let destination = target.join(&name);
        let metadata = fs::symlink_metadata(&source)?;
        if metadata.file_type().is_symlink() {
            #[allow(deprecated)]
            fs::soft_link(fs::read_link(&source)?, &destination)?;
        } else if metadata.is_dir() {
            fs::create_dir(&destination)?;
            // Lower layers add to a directory an upper one has.
            copy_merged(view, &layers[index..], &relative.join(&name), &destination)?;
            store::set_mode(view, &destination, 0o755)?;
        } else if metadata.is_file() {
            fs::copy(&source, &destination)?;
            let mode = if executable(view, &source) {
                0o755
            } else {
                0o644
            };
            store::set_mode(view, &destination, mode)?;
        }
    }
    Ok(())
}

fn executable(view: &VfsView, path: &Path) -> bool {
    const EXECUTE: u32 = 1 << 2;
    path.to_str()
        .and_then(|path| view.open(path, 0).ok())
        .and_then(|handle| handle.as_file().ok()?.metadata().ok())
        .is_some_and(|metadata| metadata.permissions & EXECUTE != 0)
}
