//! scbox as a client: one command, run by the daemon in its instance.
//!
//! With a terminal on standard input, the command gets a pseudo-terminal of
//! the same size, this terminal is raw while it runs, and window changes
//! follow it. Otherwise the command runs on pipes: standard output and error
//! stay apart, and input from a pipe reaches it with its end. Interrupt,
//! hang-up and terminate signals sent to this process go to the command.

use crate::signals;
use scbox_cli::link::{Frame, Stream, WindowSize};
use std::{
    io::{self, Read, Write},
    mem::MaybeUninit,
    os::unix::net::UnixStream,
    sync::Mutex,
    thread,
};

/// Signals the client forwards to the command, and SIGWINCH.
pub const FORWARDED: [libc::c_int; 4] = [libc::SIGINT, libc::SIGHUP, libc::SIGTERM, libc::SIGWINCH];

/// The terminal's settings to restore when the command ends.
static SAVED: Mutex<Option<libc::termios>> = Mutex::new(None);

/// Put back the terminal as the command found it.
fn restore_terminal() {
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

/// Have the daemon run this program's arguments; returns the command's
/// status.
pub fn run(daemon: UnixStream, args: Vec<String>) -> io::Result<i32> {
    let terminal = enter_raw_mode();
    let window = terminal.then(|| {
        window_size().unwrap_or(WindowSize {
            rows: 24,
            columns: 80,
        })
    });
    let result = (|| {
        let writer = Mutex::new(daemon.try_clone()?);
        let send =
            move |frame: Frame| -> io::Result<()> { frame.write_to(&mut *writer.lock().unwrap()) };
        let send = std::sync::Arc::new(send);
        send(Frame::Start {
            session: 0,
            window,
            term: std::env::var("TERM").unwrap_or_default(),
            argv: args,
        })?;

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
                                session: 0,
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
                let _ = input(Frame::InputEnd { session: 0 });
            })?;

        // Signals: forwarded to the command; a window change resizes its
        // terminal.
        let signals_send = send.clone();
        thread::Builder::new()
            .name("scbox-signals".into())
            .spawn(move || {
                while let Some(signal) = signals::next() {
                    let frame = if signal == libc::SIGWINCH {
                        match window_size() {
                            Some(window) if terminal => Frame::Resize { session: 0, window },
                            _ => continue,
                        }
                    } else {
                        Frame::Signal {
                            session: 0,
                            number: signal as u8,
                        }
                    };
                    if signals_send(frame).is_err() {
                        return;
                    }
                }
            })?;

        // Output until the command's status.
        let mut reader = daemon;
        let mut stdout = io::stdout();
        let mut stderr = io::stderr();
        loop {
            match Frame::read_from(&mut reader)? {
                Some(Frame::Output { stream, data, .. }) => {
                    let _ = match stream {
                        Stream::Output => stdout.write_all(&data).and_then(|()| stdout.flush()),
                        Stream::Error => stderr.write_all(&data),
                    };
                }
                Some(Frame::Exit { status, .. }) => return Ok(status),
                Some(_) => {}
                None => {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "the scbox daemon stopped before the command ended",
                    ));
                }
            }
        }
    })();
    restore_terminal();
    result
}
