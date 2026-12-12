//! One command of the guest, carried over the host link: this process's
//! terminal or streams on one side, scbox-agent's session on the other.
//!
//! With a terminal on standard input, the command gets a pseudo-terminal of
//! the same size, this terminal is raw while it runs, and window changes
//! follow it. Otherwise the command runs on pipes: standard output and error
//! stay apart, and input from a pipe reaches it with its end. Interrupt,
//! hang-up and terminate signals sent to this process go to the command.

use scarlet_hosted_devices::link::Link;
use scbox_cli::link::{Frame, Stream, WindowSize};
use std::{
    io::{self, Read, Write},
    mem::MaybeUninit,
    sync::{
        Arc, Mutex,
        atomic::{AtomicI32, Ordering},
    },
    thread,
};

const SESSION: u32 = 1;

/// The terminal's settings to restore when the command ends.
static SAVED: Mutex<Option<libc::termios>> = Mutex::new(None);

/// Put back the terminal as the command found it.
pub fn restore_terminal() {
    if let Some(settings) = SAVED.lock().unwrap().take() {
        unsafe { libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &settings) };
    }
}

fn window_size() -> Option<WindowSize> {
    let mut size = MaybeUninit::<libc::winsize>::zeroed();
    if unsafe { libc::ioctl(libc::STDOUT_FILENO, libc::TIOCGWINSZ, size.as_mut_ptr()) } != 0
        && unsafe { libc::ioctl(libc::STDIN_FILENO, libc::TIOCGWINSZ, size.as_mut_ptr()) } != 0
    {
        return None;
    }
    let size = unsafe { size.assume_init() };
    Some(WindowSize {
        rows: size.ws_row,
        columns: size.ws_col,
    })
}

/// Make standard input's terminal raw; false when it is not a terminal.
fn enter_raw_mode() -> bool {
    let mut saved = MaybeUninit::<libc::termios>::uninit();
    if unsafe { libc::tcgetattr(libc::STDIN_FILENO, saved.as_mut_ptr()) } != 0 {
        return false;
    }
    let saved = unsafe { saved.assume_init() };
    let mut raw = saved;
    unsafe { libc::cfmakeraw(&mut raw) };
    if unsafe { libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &raw) } != 0 {
        return false;
    }
    *SAVED.lock().unwrap() = Some(saved);
    true
}

/// Signals this process forwards to the command, and SIGWINCH.
const FORWARDED: [libc::c_int; 4] = [libc::SIGINT, libc::SIGHUP, libc::SIGTERM, libc::SIGWINCH];

/// The ends of the pipe the signal handler writes signal numbers to.
static SIGNAL_PIPE: [AtomicI32; 2] = [AtomicI32::new(-1), AtomicI32::new(-1)];

extern "C" fn on_signal(signal: libc::c_int) {
    let fd = SIGNAL_PIPE[1].load(Ordering::Relaxed);
    let byte = signal as u8;
    // A full pipe drops the signal; it is one of many pending.
    unsafe { libc::write(fd, (&byte as *const u8).cast(), 1) };
}

/// Catch the forwarded signals, whatever any thread's mask, and even when
/// started ignoring them (as a shell starts a background job): they reach
/// the guest command. Call first thing in `main`.
pub fn catch_forwarded_signals() {
    let mut fds = [0; 2];
    if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
        return;
    }
    for fd in fds {
        unsafe {
            libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
        }
    }
    unsafe { libc::fcntl(fds[1], libc::F_SETFL, libc::O_NONBLOCK) };
    SIGNAL_PIPE[0].store(fds[0], Ordering::Relaxed);
    SIGNAL_PIPE[1].store(fds[1], Ordering::Relaxed);
    for signal in FORWARDED {
        unsafe {
            let mut action = std::mem::zeroed::<libc::sigaction>();
            action.sa_sigaction = on_signal as *const () as usize;
            action.sa_flags = libc::SA_RESTART;
            libc::sigemptyset(&mut action.sa_mask);
            libc::sigaction(signal, &action, std::ptr::null_mut());
        }
    }
}

/// The next caught signal; None once there is no pipe.
fn next_signal() -> Option<libc::c_int> {
    let fd = SIGNAL_PIPE[0].load(Ordering::Relaxed);
    if fd < 0 {
        return None;
    }
    let mut byte = 0u8;
    loop {
        match unsafe { libc::read(fd, (&mut byte as *mut u8).cast(), 1) } {
            1 => return Some(libc::c_int::from(byte)),
            _ if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted => {}
            _ => return None,
        }
    }
}

/// Run `argv` in the guest as the link's one session.
pub fn start(link: Link, argv: Vec<String>) -> io::Result<()> {
    let terminal = enter_raw_mode();
    let window = terminal
        .then(window_size)
        .flatten()
        .or(terminal.then_some(WindowSize {
            rows: 24,
            columns: 80,
        }));
    let term = std::env::var("TERM").unwrap_or_default();
    let link = Arc::new(Mutex::new(link));
    let send = {
        let link = link.clone();
        move |frame: Frame| -> io::Result<()> { link.lock().unwrap().write_all(&frame.encode()) }
    };
    send(Frame::Start {
        session: SESSION,
        window,
        term,
        argv,
    })?;
    let reader = link.lock().unwrap().handle();

    // Input: whatever standard input gives, then its end.
    let input = send.clone();
    thread::Builder::new()
        .name("scbox-input".into())
        .spawn(move || {
            let mut buffer = vec![0u8; 16 * 1024];
            let mut stdin = io::stdin().lock();
            loop {
                match stdin.read(&mut buffer) {
                    Ok(0) => break,
                    Ok(count) => {
                        let frame = Frame::Input {
                            session: SESSION,
                            data: buffer[..count].to_vec(),
                        };
                        if input(frame).is_err() {
                            return;
                        }
                    }
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                    Err(_) => break,
                }
            }
            let _ = input(Frame::InputEnd { session: SESSION });
        })?;

    // Signals: forwarded to the command; a window change resizes its terminal.
    let signals = send.clone();
    thread::Builder::new()
        .name("scbox-signals".into())
        .spawn(move || {
            while let Some(signal) = next_signal() {
                let frame = if signal == libc::SIGWINCH {
                    match window_size() {
                        Some(window) if terminal => Frame::Resize {
                            session: SESSION,
                            window,
                        },
                        _ => continue,
                    }
                } else {
                    Frame::Signal {
                        session: SESSION,
                        number: signal as u8,
                    }
                };
                if signals(frame).is_err() {
                    return;
                }
            }
        })?;

    // Output: written as it comes. The command's status ends this process
    // through the guest's power-off, once scbox-agent exits with it.
    thread::Builder::new()
        .name("scbox-output".into())
        .spawn(move || {
            let mut stdout = io::stdout();
            let mut stderr = HostStderr;
            loop {
                let frame = match Frame::read_from(&mut LinkReader(&reader)) {
                    Ok(Some(frame)) => frame,
                    _ => return,
                };
                match frame {
                    Frame::Output { stream, data, .. } => {
                        let _ = match stream {
                            Stream::Output => stdout.write_all(&data).and_then(|()| stdout.flush()),
                            Stream::Error => stderr.write_all(&data),
                        };
                    }
                    Frame::Exit { .. } => {
                        let _ = stdout.flush();
                        restore_terminal();
                        return;
                    }
                    _ => {}
                }
            }
        })?;
    Ok(())
}

struct LinkReader<'a>(&'a Link);

impl Read for LinkReader<'_> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        self.0.read(buffer)
    }
}

/// The command's standard error. This process's own descriptor 2 goes to
/// the log, so the original is kept apart for the command.
struct HostStderr;

static ERROR_FD: AtomicI32 = AtomicI32::new(-1);

/// Remember where the command's standard error goes, before this process's
/// own is sent to the log.
pub fn set_error_output(fd: libc::c_int) {
    ERROR_FD.store(fd, Ordering::Relaxed);
}

impl Write for HostStderr {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        let fd = ERROR_FD.load(Ordering::Relaxed);
        if fd < 0 {
            return Ok(buffer.len());
        }
        let written = unsafe { libc::write(fd, buffer.as_ptr().cast(), buffer.len()) };
        if written < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(written as usize)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
