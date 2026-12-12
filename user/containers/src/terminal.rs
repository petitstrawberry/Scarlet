//! A container's terminal, as the client of a foreground run provides it: a
//! pseudo-terminal whose slave the container gets as its streams and
//! controlling terminal, bridged to this process's own terminal.

use scarlet_os::{Handle, environment::VfsView};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

const SCTL_PTY_GET_NUMBER: u32 = 0x5350_0001;
const SCTL_PTY_SET_LOCKED: u32 = 0x5350_0002;
const SCTL_TTY_SET_ECHO: u32 = 0x5354_0001;
const SCTL_TTY_GET_ECHO: u32 = 0x5354_0002;
const SCTL_TTY_SET_CANONICAL: u32 = 0x5354_0003;
const SCTL_TTY_GET_CANONICAL: u32 = 0x5354_0004;
const SCTL_TTY_SET_WINSIZE: u32 = 0x5354_0005;
const SCTL_TTY_GET_WINSIZE: u32 = 0x5354_0006;
const SCTL_TTY_SET_SIGNAL_CHARS: u32 = 0x5354_0010;
const SCTL_TTY_GET_SIGNAL_CHARS: u32 = 0x5354_0011;
const SCTL_TTY_SET_CRNL_INPUT: u32 = 0x5354_0012;
const SCTL_TTY_GET_CRNL_INPUT: u32 = 0x5354_0013;
const O_RDWR: u32 = 2;

fn control(handle: &Handle, command: u32, argument: usize) -> Option<i32> {
    // SAFETY: terminal control commands take a scalar argument.
    unsafe { handle.control(command, argument) }.ok()
}

/// A pseudo-terminal pair.
pub struct Pty {
    pub master: Handle,
    pub slave: Handle,
}

impl Pty {
    pub fn open() -> Result<Self, String> {
        let view = VfsView::current().map_err(|_| "no current View")?;
        Self::open_in(&view)
    }

    /// A pair from `view`'s own `/dev/pts`, as a container's terminal comes
    /// from its devpts, so that it finds its terminal's name there.
    pub fn open_in(view: &VfsView) -> Result<Self, String> {
        let master = view
            .open("/dev/ptmx", O_RDWR)
            .or_else(|_| view.open("/dev/pts/ptmx", O_RDWR))
            .map_err(|_| "cannot open a pseudo-terminal")?;
        control(&master, SCTL_PTY_SET_LOCKED, 0).ok_or("cannot unlock the pseudo-terminal")?;
        let number =
            control(&master, SCTL_PTY_GET_NUMBER, 0).ok_or("cannot name the pseudo-terminal")?;
        let slave = view
            .open(&format!("/dev/pts/{number}"), O_RDWR)
            .map_err(|_| "cannot open the pseudo-terminal's slave")?;
        Ok(Self { master, slave })
    }

    /// The slave as one of a process's standard streams. It must survive
    /// the process's execs: a handle mapped into it keeps close-on-exec,
    /// which an opened handle has.
    pub fn stream(&self) -> Result<Handle, String> {
        let handle = self
            .slave
            .duplicate()
            .map_err(|_| String::from("cannot share the terminal"))?;
        // SAFETY: scalar handle and flag; no pointers.
        let cleared = unsafe {
            scarlet_sys::syscall2(
                scarlet_sys::Syscall::HandleSetDescriptorFlags,
                handle.as_raw() as usize,
                0,
            )
        };
        if cleared != 0 {
            return Err(String::from("cannot share the terminal"));
        }
        Ok(handle)
    }

    /// The slave as all three standard streams.
    pub fn streams(&self) -> Result<[Handle; 3], String> {
        Ok([self.stream()?, self.stream()?, self.stream()?])
    }
}

/// What scontainerd sends first for a request with a terminal, with the
/// terminal's master; anything else comes with a handle of no use.
pub const TERMINAL_RECORD: &[u8] = b"terminal";

/// Copy the window size of `from` (a terminal) to the terminal behind `to`.
pub fn copy_window_size(from: &Handle, to: &Handle) {
    if let Some(size) = control(from, SCTL_TTY_GET_WINSIZE, 0) {
        let _ = control(to, SCTL_TTY_SET_WINSIZE, size as u32 as usize);
    }
}

/// This process's terminal in raw mode while it lives: no echo, no line
/// editing, no signal characters (Ctrl-C reaches the container's terminal as
/// a byte) and no input translation. Restored on drop, however the run ends.
pub struct RawMode {
    terminal: Handle,
    saved: [(u32, i32); 4],
}

impl RawMode {
    pub fn enter(terminal: Handle) -> Result<Self, String> {
        let modes = [
            (SCTL_TTY_SET_ECHO, SCTL_TTY_GET_ECHO),
            (SCTL_TTY_SET_CANONICAL, SCTL_TTY_GET_CANONICAL),
            (SCTL_TTY_SET_SIGNAL_CHARS, SCTL_TTY_GET_SIGNAL_CHARS),
            (SCTL_TTY_SET_CRNL_INPUT, SCTL_TTY_GET_CRNL_INPUT),
        ];
        let mut saved = [(0, 0); 4];
        for (slot, (set, get)) in saved.iter_mut().zip(modes) {
            let value = control(&terminal, get, 0)
                .ok_or("the input is not a terminal; run without a terminal (no -t)")?;
            *slot = (set, value);
        }
        let raw = Self { terminal, saved };
        for (set, _) in raw.saved {
            let _ = control(&raw.terminal, set, 0);
        }
        Ok(raw)
    }
}

impl Drop for RawMode {
    fn drop(&mut self) {
        for (set, value) in self.saved {
            let _ = control(&self.terminal, set, value as usize);
        }
    }
}

/// Copies between this process's streams and a pseudo-terminal's master.
pub struct Bridge {
    done: Arc<AtomicBool>,
    output: Option<std::thread::JoinHandle<()>>,
}

fn write_all(handle: &Handle, mut bytes: &[u8]) -> bool {
    let Ok(stream) = handle.as_stream() else {
        return false;
    };
    while !bytes.is_empty() {
        match stream.write(bytes) {
            Ok(0) | Err(_) => return false,
            Ok(count) => bytes = &bytes[count..],
        }
    }
    true
}

impl Bridge {
    pub fn start(master: &Handle, input: Handle, output: Handle) -> Result<Self, String> {
        let to_master = master
            .duplicate()
            .map_err(|_| "cannot share the terminal")?;
        let from_master = master
            .duplicate()
            .map_err(|_| "cannot share the terminal")?;
        from_master
            .set_nonblocking(true)
            .map_err(|_| "cannot configure the terminal")?;
        // Input blocks on this process's terminal; it ends with the process.
        std::thread::spawn(move || {
            let Ok(stream) = input.as_stream() else {
                return;
            };
            let mut buffer = [0u8; 1024];
            loop {
                match stream.read(&mut buffer) {
                    Ok(0) => return,
                    Ok(count) => {
                        if !write_all(&to_master, &buffer[..count]) {
                            return;
                        }
                    }
                    Err(scarlet_os::handle::capability::StreamError::Interrupted) => {}
                    Err(_) => return,
                }
            }
        });
        let done = Arc::new(AtomicBool::new(false));
        let finished = Arc::clone(&done);
        let output = std::thread::spawn(move || {
            let Ok(stream) = from_master.as_stream() else {
                return;
            };
            let mut buffer = [0u8; 4096];
            loop {
                match stream.read(&mut buffer) {
                    Ok(0) => return,
                    Ok(count) => {
                        if !write_all(&output, &buffer[..count]) {
                            return;
                        }
                    }
                    Err(scarlet_os::handle::capability::StreamError::WouldBlock) => {
                        // Once the container is gone, what is left is drained.
                        if finished.load(Ordering::Acquire) {
                            return;
                        }
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(scarlet_os::handle::capability::StreamError::Interrupted) => {}
                    Err(_) => return,
                }
            }
        });
        Ok(Self {
            done,
            output: Some(output),
        })
    }
}

impl Drop for Bridge {
    fn drop(&mut self) {
        self.done.store(true, Ordering::Release);
        if let Some(output) = self.output.take() {
            let _ = output.join();
        }
    }
}
