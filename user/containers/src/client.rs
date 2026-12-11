//! Talking to scontainerd, for scrun and scimage.

use crate::protocol::{Creation, Reply, Request, SOCKET_PATH};
use scarlet_os::{Handle, socket::Socket};
use scarlet_sys::{Syscall, syscall1};

/// A new handle to one of this process's descriptors.
pub fn duplicate(raw: usize) -> Result<Handle, String> {
    // SAFETY: duplication only borrows the descriptor for this call.
    let duplicate = unsafe { syscall1(Syscall::HandleDuplicate, raw) };
    if duplicate == usize::MAX {
        return Err(String::from("cannot share the standard streams"));
    }
    // SAFETY: the syscall returned a new, exclusively owned handle.
    unsafe { Handle::from_raw(duplicate as i32) }
        .map_err(|_| String::from("cannot share the standard streams"))
}

fn connect() -> Result<Socket, String> {
    let connection = Socket::new().map_err(|_| "cannot create a socket")?;
    connection
        .connect(SOCKET_PATH)
        .map_err(|_| "cannot reach scontainerd")?;
    Ok(connection)
}

fn read_reply(connection: &Socket) -> Result<Reply, String> {
    let stream = connection.as_stream().map_err(|_| "broken connection")?;
    let mut reply = Vec::new();
    let mut buffer = [0u8; 4096];
    loop {
        match stream.read(&mut buffer) {
            Ok(0) => break,
            Ok(count) => {
                reply.extend_from_slice(&buffer[..count]);
                if reply.ends_with(b"\n") {
                    break;
                }
            }
            Err(_) => return Err(String::from("connection to scontainerd failed")),
        }
    }
    serde_json::from_slice(reply.trim_ascii_end())
        .map_err(|_| String::from("scontainerd sent no reply"))
}

/// Send a request that carries no handles.
pub fn request(request: &Request) -> Result<Reply, String> {
    let connection = connect()?;
    let body = serde_json::to_vec(request).map_err(|_| "cannot encode the request")?;
    let stdin = duplicate(0)?;
    connection
        .send_handle_and_data(&stdin, &body)
        .map_err(|_| "cannot send the request")?;
    read_reply(&connection)
}

/// Create a container, or with `run` also start it and wait for it to exit,
/// with this process's standard streams. `root` is the root filesystem's
/// directory, or its `creation.layers` layers topmost first; `binds` are the
/// bind-mount sources in configuration order.
pub fn create(
    creation: Creation,
    root: &[Handle],
    binds: &[Handle],
    run: bool,
) -> Result<Reply, String> {
    if root.len() != creation.layers.max(1) {
        return Err(String::from("the root does not match the request"));
    }
    let streams = [duplicate(0)?, duplicate(1)?, duplicate(2)?];
    let connection = connect()?;
    let request = if run {
        Request::Run(creation)
    } else {
        Request::Create(creation)
    };
    let body = serde_json::to_vec(&request).map_err(|_| "cannot encode the request")?;
    connection
        .send_handle_and_data(&streams[0], &body)
        .map_err(|_| "cannot send the request")?;
    for handle in streams[1..].iter().chain(root).chain(binds) {
        connection
            .send_handle(handle)
            .map_err(|_| "cannot send the root filesystem")?;
    }
    read_reply(&connection)
}

/// Turn a reply that should be `Done` into a result.
pub fn done(reply: Result<Reply, String>) -> Result<(), String> {
    match reply? {
        Reply::Done => Ok(()),
        Reply::Error(error) => Err(error),
        _ => Err(String::from("unexpected reply from scontainerd")),
    }
}
