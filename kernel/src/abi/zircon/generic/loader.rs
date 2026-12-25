//! The loader service: finds shared libraries for the dynamic linker.
//!
//! The kernel answers it itself, from `/lib` of the process's view, so that a
//! program needs no server to start.

use super::{
    channel::Message,
    object::{Handle, Object, rights},
    status::{Result, Status},
    vmo::Vmo,
};
use crate::{
    fs::{FileObject, SeekFrom},
    task::{Task, mytask},
};
use alloc::{format, sync::Arc, vec, vec::Vec};

/// What a program may do with the file of a program or library.
pub(super) const RIGHTS: u32 =
    rights::BASIC | rights::READ | rights::EXECUTE | rights::MAP | rights::GET_PROPERTY;

/// `fuchsia.ldsvc/Loader.LoadObject`
const LOAD_OBJECT: u64 = 0x48c5_a151_d6df_2853;

/// The library `name` in `task`'s view.
pub(super) fn load(task: &Task, name: &str) -> Result<Arc<Vmo>> {
    let object = task
        .get_vfs()
        .ok_or(Status::NotFound)?
        .open_executable(&format!("/lib/{name}"))
        .map_err(|_| Status::NotFound)?;
    read(object.as_file().ok_or(Status::NotFound)?, name)
}

/// A VMO with the content of `file`.
pub(super) fn read(file: &dyn FileObject, name: &str) -> Result<Arc<Vmo>> {
    file.check_image_execution()
        .map_err(|_| Status::AccessDenied)?;
    let size = file.metadata().map_err(|_| Status::Io)?.size;
    let vmo = Vmo::new(size, false)?;
    vmo.base.set_name(name.as_bytes());
    file.seek(SeekFrom::Start(0)).map_err(|_| Status::Io)?;
    let mut buffer = vec![0; 64 * 1024];
    let mut done = 0;
    while done < size {
        let part = buffer.len().min(size - done);
        match file.read(&mut buffer[..part]) {
            Ok(0) | Err(_) => return Err(Status::Io),
            Ok(count) => {
                vmo.write(done, &buffer[..count])?;
                done += count;
            }
        }
    }
    Ok(vmo)
}

/// Answer a FIDL request to the loader service.
pub(super) fn answer(request: &Message) -> Option<Message> {
    let bytes = &request.bytes;
    let word = |at: usize| Some(u64::from_le_bytes(bytes.get(at..at + 8)?.try_into().ok()?));
    if word(8)? != LOAD_OBJECT {
        crate::println!(
            "zircon: unknown request {:#x} to the loader service",
            word(8)?
        );
        return None;
    }
    // One string: its length, a mark that it is there, its bytes.
    let length = usize::try_from(word(16)?).ok()?;
    let name = bytes.get(32..32usize.checked_add(length)?)?;
    let result = core::str::from_utf8(name)
        .map_err(|_| Status::InvalidArgs)
        .and_then(|name| load(&*mytask().ok_or(Status::BadState)?, name));

    // The request's header, marked as encoded in version 2 of the format, then
    // the status and the optional handle.
    let mut answer = Vec::from(&bytes[..4]);
    answer.extend([2, 0, 0, 1]);
    answer.extend(&bytes[8..16]);
    let (status, present, handles) = match result {
        Ok(vmo) => (0, u32::MAX, vec![Handle::new(Object::Vmo(vmo), RIGHTS)]),
        Err(status) => (status as i32, 0, Vec::new()),
    };
    answer.extend(status.to_le_bytes());
    answer.extend(present.to_le_bytes());
    Some(Message {
        bytes: answer,
        handles,
    })
}
