//! scbox-agent: runs the host's commands in a hosted instance.
//!
//! The host's scbox reaches the guest through a host link (`/dev/hostlink`)
//! and speaks `scbox_cli::link`: each session starts one command, on a
//! pseudo-terminal when the host has a terminal and on pipes otherwise,
//! carries its input and output, and ends with its status. Output and
//! errors stay separate on pipes, and input from a pipe reaches the command
//! with its end.
//!
//! `scbox-agent --once` exits with the first session's status, so an
//! instance that runs one command powers off with it.

use scarlet_containers::terminal::Pty;
use scarlet_os::{
    Handle,
    environment::{Environment, HandleMapping, SpawnOptions, SpawnPlacement, VfsView},
    handle::capability::StreamError,
    ipc::{ProcessControl, pipe, send_process_control_to_group},
};
use scbox_cli::link::{Frame, Stream, WindowSize};
use std::{
    collections::HashMap,
    io::{self, Read, Write},
    process::ExitCode,
    sync::{Arc, Mutex, mpsc},
    thread,
};

const LINK: &str = "/dev/hostlink";
const SEARCH: [&str; 2] = ["/bin", "/usr/bin"];
const O_RDWR: u32 = 2;
const SCTL_TTY_SET_WINSIZE: u32 = 0x5354_0005;

/// A handle as a byte stream for std's `Read` and `Write`.
struct Io(Handle);

fn io_error(error: StreamError) -> io::Error {
    match error {
        StreamError::Interrupted => io::ErrorKind::Interrupted.into(),
        StreamError::WouldBlock => io::ErrorKind::WouldBlock.into(),
        StreamError::EndOfStream => io::ErrorKind::UnexpectedEof.into(),
        other => io::Error::other(format!("{other:?}")),
    }
}

impl Read for Io {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let stream = self
            .0
            .as_stream()
            .map_err(|_| io::Error::other("not a stream"))?;
        loop {
            match stream.read(buffer) {
                Ok(count) => return Ok(count),
                Err(StreamError::Interrupted) => continue,
                Err(StreamError::EndOfStream) => return Ok(0),
                Err(error) => return Err(io_error(error)),
            }
        }
    }
}

impl Write for Io {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        let stream = self
            .0
            .as_stream()
            .map_err(|_| io::Error::other("not a stream"))?;
        loop {
            match stream.write(buffer) {
                Ok(count) => return Ok(count),
                Err(StreamError::Interrupted) => continue,
                Err(error) => return Err(io_error(error)),
            }
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// What the link's reader keeps of a running session.
struct Session {
    pid: u32,
    /// Where its input goes; dropped to end it.
    input: Option<mpsc::Sender<Vec<u8>>>,
    /// The pseudo-terminal's master, for window sizes.
    terminal: Option<Arc<Handle>>,
}

type Sessions = Arc<Mutex<HashMap<u32, Session>>>;

fn window(handle: &Handle, size: WindowSize) {
    let packed = (usize::from(size.columns) << 16) | usize::from(size.rows);
    // SAFETY: the window size command takes a scalar.
    let _ = unsafe { handle.control(SCTL_TTY_SET_WINSIZE, packed) };
}

fn duplicate(handle: &Handle) -> Result<Handle, String> {
    handle
        .duplicate()
        .map_err(|_| String::from("cannot share a handle"))
}

/// Copy everything from `source` to the link as this session's `stream`.
fn pump(source: Handle, session: u32, stream: Stream, frames: mpsc::Sender<Frame>) {
    let mut source = Io(source);
    let mut buffer = vec![0u8; 16 * 1024];
    loop {
        match source.read(&mut buffer) {
            Ok(0) | Err(_) => return,
            Ok(count) => {
                let frame = Frame::Output {
                    session,
                    stream,
                    data: buffer[..count].to_vec(),
                };
                if frames.send(frame).is_err() {
                    return;
                }
            }
        }
    }
}

/// The executable for `program`, searched for in the usual directories
/// when it names no directory.
fn executable(view: &VfsView, program: &str) -> Option<Handle> {
    if program.contains('/') {
        return view.open(program, 0).ok();
    }
    SEARCH
        .iter()
        .find_map(|directory| view.open(&format!("{directory}/{program}"), 0).ok())
}

/// Run `argv` with `streams` as its standard input, output and error.
fn spawn(
    environment: &Environment,
    image: &Handle,
    argv: &[String],
    env: &[String],
    streams: [&Handle; 3],
    placement: SpawnPlacement,
) -> Result<u32, String> {
    let handles: Vec<_> = streams
        .into_iter()
        .zip(0..)
        .map(|(source, target)| HandleMapping { source, target })
        .collect();
    let env: Vec<&str> = env.iter().map(String::as_str).collect();
    let args: Vec<&str> = argv.iter().map(String::as_str).collect();
    environment
        .spawn_with_options(
            image,
            &args,
            &env,
            "/",
            &handles,
            SpawnOptions {
                abi: None,
                placement,
            },
        )
        .map_err(|_| format!("cannot run {}", argv[0]))
}

/// Start a session's command; its output and status reach `frames`.
fn start(
    session: u32,
    window_size: Option<WindowSize>,
    term: &str,
    argv: &[String],
    frames: &mpsc::Sender<Frame>,
    sessions: &Sessions,
) -> Result<(), String> {
    let program = argv.first().ok_or("an empty command")?;
    let view = VfsView::current().map_err(|_| "no current View")?;
    let image = executable(&view, program).ok_or_else(|| format!("{program}: not found"))?;
    let environment = Environment::current().map_err(|_| "no current Environment")?;
    let mut env = vec![
        String::from("PATH=/bin:/usr/bin"),
        String::from("HOME=/root"),
        String::from("USER=root"),
        String::from("LOGNAME=root"),
    ];
    let mut pumps = Vec::new();
    let (input, terminal, pid) = match window_size {
        Some(size) => {
            let pty = Pty::open()?;
            window(&pty.master, size);
            if !term.is_empty() {
                env.push(format!("TERM={term}"));
            }
            let pid = spawn(
                &environment,
                &image,
                argv,
                &env,
                [&pty.slave, &pty.slave, &pty.slave],
                SpawnPlacement::NewSessionWithTerminal(0),
            )?;
            drop(pty.slave);
            let output = duplicate(&pty.master)?;
            let frames = frames.clone();
            pumps.push(thread::spawn(move || {
                pump(output, session, Stream::Output, frames)
            }));
            let input = duplicate(&pty.master)?;
            (input, Some(Arc::new(pty.master)), pid)
        }
        None => {
            let pipes = || pipe().map_err(|_| String::from("cannot make a pipe"));
            let (input_read, input_write) = pipes()?;
            let (output_read, output_write) = pipes()?;
            let (error_read, error_write) = pipes()?;
            // A session of its own, so a signal for the session reaches the
            // command's whole process group.
            let pid = spawn(
                &environment,
                &image,
                argv,
                &env,
                [&input_read, &output_write, &error_write],
                SpawnPlacement::NewSession,
            )?;
            // The command's ends: its output ends when it and its children
            // have closed theirs.
            drop((input_read, output_write, error_write));
            for (source, stream) in [(output_read, Stream::Output), (error_read, Stream::Error)] {
                let frames = frames.clone();
                pumps.push(thread::spawn(move || pump(source, session, stream, frames)));
            }
            (input_write, None, pid)
        }
    };

    // Input is written on a thread of its own, so a command that does not
    // read cannot hold up the link for the other sessions.
    let (input_sender, input_queue) = mpsc::channel::<Vec<u8>>();
    thread::spawn(move || {
        let mut input = Io(input);
        while let Ok(bytes) = input_queue.recv() {
            if input.write_all(&bytes).is_err() {
                return;
            }
        }
        // Dropping the handle ends the command's input.
    });
    sessions.lock().unwrap().insert(
        session,
        Session {
            pid,
            input: Some(input_sender),
            terminal: terminal.clone(),
        },
    );

    let frames = frames.clone();
    let sessions = sessions.clone();
    thread::spawn(move || {
        // 128 plus the signal for a command a signal ended.
        let (_, status) = scarlet_os::process::waitpid(pid as i32, 0);
        let status = status.clamp(0, 255);
        match terminal {
            // Background processes may keep a terminal open; the command's
            // exit ends the session, with what it wrote already pumped.
            Some(master) => {
                let _ = master.set_nonblocking(true);
                drop(master);
            }
            None => {
                for pump in pumps {
                    let _ = pump.join();
                }
            }
        }
        sessions.lock().unwrap().remove(&session);
        let _ = frames.send(Frame::Exit { session, status });
    });
    Ok(())
}

/// Connect to TCP `port` at `address` as session `session`: the session's
/// input goes to the connection and what comes back is its output, until
/// either side ends.
fn connect(
    session: u32,
    address: &str,
    port: u16,
    frames: &mpsc::Sender<Frame>,
    sessions: &Sessions,
) -> Result<(), String> {
    let stream = std::net::TcpStream::connect((address, port))
        .map_err(|error| format!("cannot connect to {address}:{port}: {error}"))?;
    let mut to_peer = stream
        .try_clone()
        .map_err(|error| format!("cannot share a connection: {error}"))?;
    let (input_sender, input_queue) = mpsc::channel::<Vec<u8>>();
    thread::spawn(move || {
        while let Ok(bytes) = input_queue.recv() {
            if to_peer.write_all(&bytes).is_err() {
                return;
            }
        }
        // The host's side ended: so does this side's writing.
        let _ = to_peer.shutdown(std::net::Shutdown::Write);
    });
    sessions.lock().unwrap().insert(
        session,
        Session {
            pid: 0,
            input: Some(input_sender),
            terminal: None,
        },
    );
    let frames = frames.clone();
    let sessions = sessions.clone();
    thread::spawn(move || {
        let mut from_peer = stream;
        let mut buffer = vec![0u8; 16 * 1024];
        loop {
            match from_peer.read(&mut buffer) {
                Ok(0) | Err(_) => break,
                Ok(count) => {
                    let frame = Frame::Output {
                        session,
                        stream: Stream::Output,
                        data: buffer[..count].to_vec(),
                    };
                    if frames.send(frame).is_err() {
                        break;
                    }
                }
            }
        }
        sessions.lock().unwrap().remove(&session);
        let _ = frames.send(Frame::Exit { session, status: 0 });
    });
    Ok(())
}

fn control(number: u8) -> Option<ProcessControl> {
    Some(match number {
        1 => ProcessControl::Hangup,
        2 => ProcessControl::Interrupt,
        3 => ProcessControl::Quit,
        9 => ProcessControl::Kill,
        15 => ProcessControl::Terminate,
        18 => ProcessControl::Continue,
        19 => ProcessControl::Stop,
        _ => return None,
    })
}

fn serve(once: bool) -> Result<i32, String> {
    let view = VfsView::current().map_err(|_| "no current View")?;
    let link = view
        .open(LINK, O_RDWR)
        .map_err(|_| format!("cannot open {LINK}"))?;
    let mut reader = Io(duplicate(&link)?);
    let mut writer = Io(link);

    // One writer keeps frames whole.
    let (frames, outgoing) = mpsc::channel::<Frame>();
    let (finished, first_exit) = mpsc::channel::<i32>();
    thread::spawn(move || {
        while let Ok(frame) = outgoing.recv() {
            if frame.write_to(&mut writer).is_err() {
                return;
            }
            if let Frame::Exit { status, .. } = frame {
                let _ = finished.send(status);
            }
        }
    });

    let sessions: Sessions = Arc::default();
    let (exit_status, exited) = mpsc::channel::<i32>();
    if once {
        thread::spawn(move || {
            if let Ok(status) = first_exit.recv() {
                let _ = exit_status.send(status);
            }
        });
    }
    let reading = thread::spawn(move || -> Result<(), String> {
        loop {
            let frame = match Frame::read_from(&mut reader) {
                Ok(Some(frame)) => frame,
                Ok(None) => return Ok(()),
                Err(error) => return Err(format!("the link broke: {error}")),
            };
            match frame {
                Frame::Start {
                    session,
                    window,
                    term,
                    argv,
                } => {
                    if let Err(error) = start(session, window, &term, &argv, &frames, &sessions) {
                        let _ = frames.send(Frame::Output {
                            session,
                            stream: Stream::Error,
                            data: format!("scbox-agent: {error}\n").into_bytes(),
                        });
                        let _ = frames.send(Frame::Exit {
                            session,
                            status: 127,
                        });
                    }
                }
                Frame::Input { session, data } => {
                    if let Some(input) = sessions
                        .lock()
                        .unwrap()
                        .get(&session)
                        .and_then(|session| session.input.clone())
                    {
                        let _ = input.send(data);
                    }
                }
                Frame::InputEnd { session } => {
                    if let Some(session) = sessions.lock().unwrap().get_mut(&session) {
                        session.input = None;
                    }
                }
                Frame::Resize {
                    session,
                    window: size,
                } => {
                    if let Some(terminal) = sessions
                        .lock()
                        .unwrap()
                        .get(&session)
                        .and_then(|session| session.terminal.clone())
                    {
                        window(&terminal, size);
                    }
                }
                Frame::Signal { session, number } => {
                    let pid = sessions
                        .lock()
                        .unwrap()
                        .get(&session)
                        .map(|session| session.pid);
                    // A connection has no process to signal.
                    if let (Some(pid @ 1..), Some(control)) = (pid, control(number)) {
                        let _ = send_process_control_to_group(Some(pid), control);
                    }
                }
                Frame::Connect {
                    session,
                    address,
                    port,
                } => {
                    if let Err(error) = connect(session, &address, port, &frames, &sessions) {
                        let _ = frames.send(Frame::Output {
                            session,
                            stream: Stream::Error,
                            data: format!("scbox-agent: {error}\n").into_bytes(),
                        });
                        let _ = frames.send(Frame::Exit { session, status: 1 });
                    }
                }
                // The instance stops; running commands end with it.
                Frame::Stop => return Ok(()),
                // Frames only the guest sends.
                Frame::Output { .. } | Frame::Exit { .. } => {}
            }
        }
    });
    if once {
        // The writer has sent the first session's status by now.
        return exited
            .recv()
            .map_err(|_| String::from("the link closed before a command ended"));
    }
    reading
        .join()
        .map_err(|_| String::from("the link's reader failed"))??;
    Ok(0)
}

fn main() -> ExitCode {
    let once = std::env::args().nth(1).as_deref() == Some("--once");
    match serve(once) {
        Ok(status) => ExitCode::from(status.clamp(0, 255) as u8),
        Err(error) => {
            eprintln!("scbox-agent: {error}");
            ExitCode::FAILURE
        }
    }
}
