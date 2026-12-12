//! Run one command on the console as its session, for stemd's job mode.
//!
//! `console-job COMMAND [ARG...]` makes a new session with the console as its
//! controlling terminal, as login does for a shell, and runs the command in
//! a process group of its own in the foreground, so Ctrl-C at the console
//! reaches the command. It exits with the command's
//! status, 128 plus the signal for a command a signal ended.

#![no_std]
#![no_main]

extern crate scarlet_std as std;

use std::{format, handle::Handle, println, string::String, tty::Terminal, vec::Vec};

const SEARCH: [&str; 2] = ["/bin", "/usr/bin"];

fn run(argv: &[String]) -> Result<i32, &'static str> {
    // SAFETY: borrow stdin for terminal operations without taking ownership.
    let stdin = unsafe { Handle::from_raw(0) }.map_err(|_| "no console")?;
    let stdin = core::mem::ManuallyDrop::new(stdin);
    let tty = Terminal::from_handle(&stdin);
    let pid = std::task::getpid();
    let session = match std::task::session_id(None) {
        Ok(sid) if sid == pid => sid,
        _ => std::task::create_session().map_err(|_| "cannot create a session")?,
    };
    tty.acquire_as_controlling(false)
        .map_err(|_| "cannot acquire the console")?;
    let child = std::task::fork();
    if child < 0 {
        return Err("cannot fork");
    }
    if child == 0 {
        // A process group of its own, which a shell would give a job, so
        // Ctrl-C at the console reaches the command and not console-job.
        let _ = std::task::set_process_group(None, None);
        let arguments: Vec<&str> = argv.iter().map(String::as_str).collect();
        let environment = [
            "PATH=/bin:/usr/bin",
            "HOME=/root",
            "USER=root",
            "LOGNAME=root",
            "SHELL=/bin/sh",
        ];
        let program = &argv[0];
        if program.contains('/') {
            std::task::execve(program, &arguments, &environment);
        } else {
            for directory in SEARCH {
                std::task::execve(&format!("{directory}/{program}"), &arguments, &environment);
            }
        }
        println!("console-job: cannot run {program}");
        std::task::exit(127);
    }
    // Both sides set the group, whichever runs first.
    let _ = std::task::set_process_group(Some(child as u32), Some(child as u32));
    tty.set_foreground_group(child as usize)
        .map_err(|_| "cannot give the command the foreground")?;
    let (finished, status) = std::task::waitpid(child, 0);
    let _ = tty.set_foreground_group(session as usize);
    let _ = tty.detach_controlling();
    if finished != child {
        return Err("cannot wait for the command");
    }
    Ok(status)
}

#[unsafe(no_mangle)]
fn main() -> i32 {
    let argv: Vec<String> = std::env::args_vec().into_iter().skip(1).collect();
    if argv.is_empty() {
        println!("usage: console-job COMMAND [ARG...]");
        return 2;
    }
    match run(&argv) {
        Ok(status) => status.clamp(0, 255),
        Err(error) => {
            println!("console-job: {error}");
            1
        }
    }
}
