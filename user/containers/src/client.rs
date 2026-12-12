//! Talking to scontainerd, for scrun and scbox.

use crate::protocol::{Creation, Execution, Reply, Request, SOCKET_PATH};
use scarlet_os::handle::capability::StreamError;
use scarlet_os::ipc::{
    EventInfo, event_types, process_control, register_event_handler, unregister_event_handler,
};
use scarlet_os::{Handle, socket::Socket};
use scarlet_sys::{Syscall, syscall1};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::time::Duration;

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
            // A signal being forwarded to the container interrupts the wait.
            Err(StreamError::Interrupted) => continue,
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

/// Signals received while a container runs in the foreground, one bit per
/// signal number, waiting to be passed on.
static PENDING: AtomicU32 = AtomicU32::new(0);
/// The terminal's window changed while a container ran with a terminal.
static RESIZED: AtomicBool = AtomicBool::new(false);

extern "C" fn record_signal(event: &EventInfo) {
    if event.content_type != event_types::PROCESS_CONTROL {
        return;
    }
    let signal = match event.content_data[0] as u32 {
        process_control::WINDOW_CHANGE => {
            RESIZED.store(true, Ordering::Relaxed);
            return;
        }
        process_control::HANGUP => 1,
        process_control::INTERRUPT => 2,
        process_control::QUIT => 3,
        process_control::TERMINATE => 15,
        _ => return,
    };
    PENDING.fetch_or(1 << signal, Ordering::Relaxed);
}

/// Passes the signals this process receives on to a container, as runc does
/// for a container in the foreground: Ctrl-C at the terminal reaches this
/// process's group, not the container's session.
struct Forwarding {
    done: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Forwarding {
    /// With `window` (this process's terminal and the container's), window
    /// changes follow; interrupt and quit then arrive as bytes through the
    /// container's terminal instead.
    fn start(id: String, exec: Option<String>, window: Option<(Handle, Handle)>) -> Option<Self> {
        PENDING.store(0, Ordering::Relaxed);
        RESIZED.store(false, Ordering::Relaxed);
        // SAFETY: the handler reads only the borrowed event and sets an atomic;
        // it does not retain the event, allocate, lock or unwind.
        unsafe { register_event_handler(event_types::PROCESS_CONTROL, record_signal, false) }
            .ok()?;
        let done = Arc::new(AtomicBool::new(false));
        let finished = Arc::clone(&done);
        let thread = std::thread::spawn(move || {
            while !finished.load(Ordering::Acquire) {
                if RESIZED.swap(false, Ordering::Relaxed)
                    && let Some((own, container)) = &window
                {
                    crate::terminal::copy_window_size(own, container);
                }
                let pending = PENDING.swap(0, Ordering::Relaxed);
                for signal in [1, 2, 3, 15] {
                    if pending & (1 << signal) != 0 {
                        let _ = request(&Request::Kill {
                            id: id.clone(),
                            signal,
                            group: true,
                            exec: exec.clone(),
                        });
                    }
                }
                std::thread::sleep(Duration::from_millis(20));
            }
        });
        Some(Self {
            done,
            thread: Some(thread),
        })
    }
}

impl Drop for Forwarding {
    fn drop(&mut self) {
        self.done.store(true, Ordering::Release);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        let _ = unregister_event_handler(event_types::PROCESS_CONTROL);
    }
}

/// A process's standard streams, and the terminal behind them if any.
struct Streams {
    handles: [Handle; 3],
    pty: Option<crate::terminal::Pty>,
    raw: Option<crate::terminal::RawMode>,
}

impl Streams {
    /// With `terminal`, a pseudo-terminal of the process's own, bridged to
    /// this process's terminal, as runc gives one; with `foreground`, this
    /// process's streams; otherwise /dev/null.
    fn new(terminal: bool, foreground: bool) -> Result<Self, String> {
        let (pty, raw) = if terminal {
            let raw = crate::terminal::RawMode::enter(duplicate(0)?)?;
            let pty = crate::terminal::Pty::open()?;
            crate::terminal::copy_window_size(&duplicate(0)?, &pty.master);
            (Some(pty), Some(raw))
        } else {
            (None, None)
        };
        let handles = match &pty {
            Some(pty) => {
                // As standard streams the slave must survive the process's
                // execs: a handle mapped into it keeps close-on-exec, which
                // an opened handle has.
                let slave = || {
                    let handle = pty
                        .slave
                        .duplicate()
                        .map_err(|_| String::from("cannot share the terminal"))?;
                    // SAFETY: scalar handle and flag; no pointers.
                    let cleared = unsafe {
                        scarlet_sys::syscall2(
                            Syscall::HandleSetDescriptorFlags,
                            handle.as_raw() as usize,
                            0,
                        )
                    };
                    if cleared != 0 {
                        return Err(String::from("cannot share the terminal"));
                    }
                    Ok(handle)
                };
                [slave()?, slave()?, slave()?]
            }
            None if foreground => [duplicate(0)?, duplicate(1)?, duplicate(2)?],
            // A detached container does not hold this process's streams,
            // which whoever runs scbox waits on to end.
            None => {
                let view = scarlet_os::environment::VfsView::current()
                    .map_err(|_| String::from("no current View"))?;
                let null = || {
                    view.open("/dev/null", 2)
                        .map_err(|_| String::from("cannot open /dev/null"))
                };
                [null()?, null()?, null()?]
            }
        };
        Ok(Self { handles, pty, raw })
    }

    /// Pass signals, and with a terminal window changes, on to container
    /// `id`, or to its process `exec`.
    fn forward(&self, id: String, exec: Option<String>) -> Result<Option<Forwarding>, String> {
        let window = match &self.pty {
            Some(pty) => Some((
                duplicate(0)?,
                pty.master
                    .duplicate()
                    .map_err(|_| "cannot share the terminal")?,
            )),
            None => None,
        };
        Ok(Forwarding::start(id, exec, window))
    }

    /// Send `request` with the streams, then `more` handles, and wait for
    /// the reply while bridging the terminal.
    fn exchange(
        self,
        request: &Request,
        more: &[&Handle],
        forwarding: Option<Forwarding>,
    ) -> Result<Reply, String> {
        let connection = connect()?;
        let body = serde_json::to_vec(request).map_err(|_| "cannot encode the request")?;
        connection
            .send_handle_and_data(&self.handles[0], &body)
            .map_err(|_| "cannot send the request")?;
        for handle in self.handles[1..].iter().chain(more.iter().copied()) {
            connection
                .send_handle(handle)
                .map_err(|_| "cannot send the root filesystem")?;
        }
        // The process holds the slave now.
        drop(self.handles);
        let bridge = match self.pty {
            Some(pty) => {
                drop(pty.slave);
                Some(crate::terminal::Bridge::start(
                    &pty.master,
                    duplicate(0)?,
                    duplicate(1)?,
                )?)
            }
            None => None,
        };
        let reply = read_reply(&connection);
        drop(bridge);
        drop(forwarding);
        drop(self.raw);
        reply
    }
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
    // With `process.terminal`, the container gets a pseudo-terminal of its
    // own, bridged to this process's terminal, as runc gives one.
    let terminal = serde_json::from_str::<crate::oci::Spec>(&creation.config)
        .ok()
        .and_then(|spec| spec.process)
        .is_some_and(|process| process.terminal);
    if terminal && !run {
        return Err(String::from(
            "a container with a terminal runs in the foreground only",
        ));
    }
    let streams = Streams::new(terminal, run)?;
    let forwarding = if run {
        streams.forward(creation.id.clone(), None)?
    } else {
        None
    };
    let request = if run {
        Request::Run(creation)
    } else {
        Request::Create(creation)
    };
    let more: Vec<&Handle> = root.iter().chain(binds).collect();
    streams.exchange(&request, &more, forwarding)
}

/// Run a process in a running container with this process's standard
/// streams, or a terminal of its own, and wait for it to exit.
pub fn exec(execution: Execution) -> Result<Reply, String> {
    let streams = Streams::new(execution.terminal, true)?;
    let forwarding = streams.forward(execution.id.clone(), Some(execution.exec.clone()))?;
    streams.exchange(&Request::Exec(execution), &[], forwarding)
}

/// Turn a reply that should be `Done` into a result.
pub fn done(reply: Result<Reply, String>) -> Result<(), String> {
    match reply? {
        Reply::Done => Ok(()),
        Reply::Error(error) => Err(error),
        _ => Err(String::from("unexpected reply from scontainerd")),
    }
}
