//! scrun: run a program in a Linux container through scontainerd.
//!
//! Usage: `scrun [--net] [--cwd DIR] [-e KEY=VALUE]... IMAGE PROGRAM [ARG]...`
//!
//! IMAGE names a root filesystem in the daemon's store. The program gets this
//! command's standard streams, and this command exits with its status.

#[path = "protocol.rs"]
#[allow(dead_code)]
mod protocol;

use protocol::{RunReply, RunRequest, SOCKET_PATH};
use scarlet_os::{Handle, socket::Socket};
use scarlet_sys::{Syscall, syscall1};
use std::process::ExitCode;

/// Exit status when the container could not be started (as `docker run`).
const START_FAILED: u8 = 125;

fn usage() -> ExitCode {
    eprintln!("usage: scrun [--net] [--cwd DIR] [-e KEY=VALUE]... IMAGE PROGRAM [ARG]...");
    ExitCode::from(2)
}

fn duplicate(raw: usize) -> Option<Handle> {
    // SAFETY: duplication only borrows the descriptor for this call.
    let duplicate = unsafe { syscall1(Syscall::HandleDuplicate, raw) };
    if duplicate == usize::MAX {
        return None;
    }
    // SAFETY: the syscall returned a new, exclusively owned handle.
    unsafe { Handle::from_raw(duplicate as i32) }.ok()
}

fn parse(args: &[String]) -> Option<RunRequest> {
    let mut network = false;
    let mut cwd = String::from("/");
    let mut env = vec![String::from(
        "PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin",
    )];
    let mut rest = args.iter();
    let image = loop {
        match rest.next()?.as_str() {
            "--net" => network = true,
            "--cwd" => cwd = rest.next()?.clone(),
            "-e" => {
                let assignment = rest.next()?;
                let key = assignment.split_once('=')?.0;
                env.retain(|existing| existing.split_once('=').map(|(k, _)| k) != Some(key));
                env.push(assignment.clone());
            }
            option if option.starts_with('-') => return None,
            image => break image.to_owned(),
        }
    };
    let argv: Vec<String> = rest.cloned().collect();
    if argv.is_empty() {
        return None;
    }
    Some(RunRequest {
        image,
        argv,
        env,
        cwd,
        network,
    })
}

fn run(request: &RunRequest) -> Result<RunReply, &'static str> {
    let streams = [duplicate(0), duplicate(1), duplicate(2)];
    let [Some(stdin), Some(stdout), Some(stderr)] = streams else {
        return Err("cannot share the standard streams");
    };
    let connection = Socket::new().map_err(|_| "cannot create a socket")?;
    connection
        .connect(SOCKET_PATH)
        .map_err(|_| "cannot reach scontainerd")?;
    let body = serde_json::to_vec(request).map_err(|_| "cannot encode the request")?;
    connection
        .send_handle_and_data(&stdin, &body)
        .map_err(|_| "cannot send the request")?;
    connection
        .send_handle(&stdout)
        .map_err(|_| "cannot send stdout")?;
    connection
        .send_handle(&stderr)
        .map_err(|_| "cannot send stderr")?;

    let stream = connection.as_stream().map_err(|_| "broken connection")?;
    let mut reply = Vec::new();
    let mut buffer = [0u8; 512];
    loop {
        match stream.read(&mut buffer) {
            Ok(0) => break,
            Ok(count) => {
                reply.extend_from_slice(&buffer[..count]);
                if reply.ends_with(b"\n") {
                    break;
                }
            }
            Err(_) => return Err("connection to scontainerd failed"),
        }
    }
    serde_json::from_slice(reply.trim_ascii_end()).map_err(|_| "scontainerd sent no reply")
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let Some(request) = parse(&args) else {
        return usage();
    };
    match run(&request) {
        Ok(RunReply::Exited(status)) => ExitCode::from(u8::try_from(status).unwrap_or(255)),
        Ok(RunReply::Error(error)) => {
            eprintln!("scrun: {error}");
            ExitCode::from(START_FAILED)
        }
        Err(error) => {
            eprintln!("scrun: {error}");
            ExitCode::from(START_FAILED)
        }
    }
}
