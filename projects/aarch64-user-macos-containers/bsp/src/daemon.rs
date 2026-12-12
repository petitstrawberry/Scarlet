//! scbox's daemon: a long-running instance that runs clients' commands.
//!
//! Clients connect to a Unix socket in the state directory and speak
//! `scbox_cli::link` frames, as scbox-agent does over the host link: a Start
//! with the client's own arguments, then input, window sizes and signals.
//! The daemon turns the arguments into the guest's command (sharing `-v`
//! directories for the session), gives the session a number of its own on
//! the link, and relays frames both ways until the command's status. The
//! Docker Engine API (`docker.rs`) runs its commands as sessions too.
//!
//! When a command ends, the root disk is synced before its status reaches the
//! client, so what it wrote survives the daemon. A Stop frame or SIGTERM,
//! SIGINT or SIGHUP to the daemon stops scbox-agent, which powers the
//! instance off.

use crate::{HostCli, HostCommand, PageSize, guest_command, signals};
use clap::Parser;
use scarlet_hosted_devices::{hostfs, link::Link};
use scbox_cli::link::{Frame, Stream, WindowSize};
use std::{
    collections::HashMap,
    fs::File,
    io,
    os::unix::{
        fs::PermissionsExt,
        net::{UnixListener, UnixStream},
    },
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU32, Ordering},
        mpsc,
    },
    thread,
};

/// Signals that stop the daemon.
pub const STOPPING: [libc::c_int; 3] = [libc::SIGTERM, libc::SIGINT, libc::SIGHUP];

pub struct Daemon {
    link: Mutex<Link>,
    /// Where each session's frames from the guest go.
    sessions: Mutex<HashMap<u32, mpsc::Sender<Frame>>>,
    next: AtomicU32,
    root: Option<File>,
    page_size: Option<PageSize>,
}

impl Daemon {
    fn send(&self, frame: Frame) -> io::Result<()> {
        self.link.lock().unwrap().write_all(&frame.encode())
    }

    /// A number for a new session.
    pub fn next_session(&self) -> u32 {
        self.next.fetch_add(1, Ordering::Relaxed)
    }

    /// The guest's command for a command of the guest's scbox, with the
    /// shares made for session `session`.
    pub fn prepare(
        &self,
        command: scbox_cli::Command,
        session: u32,
    ) -> Result<(Vec<String>, Vec<String>), String> {
        let prefix = format!("session{session}-");
        let mut shares = Vec::new();
        let argv = guest_command(command, &prefix, &mut shares)?;
        Ok((argv, shares))
    }

    /// Start `argv` in the guest as session `session`; the guest's frames
    /// for it arrive on the returned receiver until its Exit.
    pub fn open(
        &self,
        session: u32,
        argv: Vec<String>,
        window: Option<WindowSize>,
        term: String,
    ) -> io::Result<mpsc::Receiver<Frame>> {
        let (sender, frames) = mpsc::channel();
        self.sessions.lock().unwrap().insert(session, sender);
        let started = self.send(Frame::Start {
            session,
            window,
            term,
            argv,
        });
        if started.is_err() {
            self.sessions.lock().unwrap().remove(&session);
        }
        started.map(|()| frames)
    }

    /// Pass a client's frame to session `session`.
    pub fn to_session(&self, session: u32, frame: Frame) -> io::Result<()> {
        self.send(frame.for_session(session))
    }

    pub fn is_open(&self, session: u32) -> bool {
        self.sessions.lock().unwrap().contains_key(&session)
    }

    /// A session has ended: what it did is made durable and its shares go.
    pub fn finish(&self, session: u32, shares: &[String]) {
        if let Some(root) = &self.root {
            let _ = root.sync_all();
        }
        self.sessions.lock().unwrap().remove(&session);
        for share in shares {
            hostfs::remove_share(share);
        }
    }

    /// Run `argv` in the guest without input; its status, output and errors.
    pub fn collect(&self, argv: Vec<String>) -> Result<(i32, Vec<u8>, Vec<u8>), String> {
        let session = self.next_session();
        let frames = self
            .open(session, argv, None, String::new())
            .map_err(|_| String::from("the instance is stopping"))?;
        let _ = self.to_session(session, Frame::InputEnd { session });
        let (mut output, mut errors) = (Vec::new(), Vec::new());
        while let Ok(frame) = frames.recv() {
            match frame {
                Frame::Output {
                    stream: Stream::Output,
                    data,
                    ..
                } => output.extend(data),
                Frame::Output { data, .. } => errors.extend(data),
                Frame::Exit { status, .. } => {
                    self.finish(session, &[]);
                    return Ok((status, output, errors));
                }
                _ => {}
            }
        }
        Err(String::from("the instance stopped"))
    }

    pub fn stop(&self) {
        let _ = self.send(Frame::Stop);
    }
}

/// Serve clients at `socket` over the guest's `link`.
pub fn start(
    link: Link,
    socket: &Path,
    root: Option<File>,
    page_size: Option<PageSize>,
) -> io::Result<Arc<Daemon>> {
    let listener = listen(socket)?;
    let reader = link.handle();
    let daemon = Arc::new(Daemon {
        link: Mutex::new(link),
        sessions: Mutex::default(),
        next: AtomicU32::new(1),
        root,
        page_size,
    });

    // Frames from the guest, to their sessions.
    let routing = daemon.clone();
    thread::Builder::new()
        .name("scbox-daemon-link".into())
        .spawn(move || {
            let mut reader = LinkReader(reader);
            while let Ok(Some(frame)) = Frame::read_from(&mut reader) {
                let session = frame.session();
                let sender = routing.sessions.lock().unwrap().get(&session).cloned();
                if let Some(sender) = sender {
                    let _ = sender.send(frame);
                }
            }
        })?;

    let stopping = daemon.clone();
    thread::Builder::new()
        .name("scbox-daemon-signals".into())
        .spawn(move || {
            if signals::next().is_some() {
                stopping.stop();
            }
        })?;

    let serving = daemon.clone();
    thread::Builder::new()
        .name("scbox-daemon-accept".into())
        .spawn(move || {
            for client in listener.incoming().flatten() {
                let daemon = serving.clone();
                let _ = thread::Builder::new()
                    .name("scbox-daemon-client".into())
                    .spawn(move || serve(&daemon, client));
            }
        })?;
    Ok(daemon)
}

/// Listen at `socket`, for this user only. This daemon holds the state
/// directory's lock, so a socket left there is a stale one.
pub fn listen(socket: &Path) -> io::Result<UnixListener> {
    let _ = std::fs::remove_file(socket);
    let listener = UnixListener::bind(socket)?;
    std::fs::set_permissions(socket, std::fs::Permissions::from_mode(0o600))?;
    Ok(listener)
}

struct LinkReader(Link);

impl io::Read for LinkReader {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        self.0.read(buffer)
    }
}

/// Tell the client why its command did not run, with this status.
fn refuse(client: &mut UnixStream, message: &str, status: i32) {
    let _ = Frame::Output {
        session: 0,
        stream: Stream::Error,
        data: format!("scbox: {message}\n").into_bytes(),
    }
    .write_to(client);
    let _ = Frame::Exit { session: 0, status }.write_to(client);
}

/// The guest's command for a client's arguments, and the shares made for it.
fn prepare(
    daemon: &Daemon,
    args: &[String],
    session: u32,
) -> Result<(Vec<String>, Vec<String>), String> {
    let cli =
        HostCli::try_parse_from(std::iter::once(String::from("scbox")).chain(args.iter().cloned()))
            .map_err(|error| error.to_string().trim_end().to_owned())?;
    if let Some(requested) = cli.page_size
        && Some(requested) != daemon.page_size
    {
        return Err(String::from(
            "the scbox daemon runs with another page size; stop it (scbox system stop) to change it",
        ));
    }
    match cli.command {
        Some(HostCommand::Guest(command)) => daemon.prepare(command, session),
        Some(HostCommand::System { .. }) => Err(String::from("system commands are the client's")),
        None => Ok((cli.raw, Vec::new())),
    }
}

fn serve(daemon: &Arc<Daemon>, mut client: UnixStream) {
    let (window, term, args) = match Frame::read_from(&mut client) {
        Ok(Some(Frame::Start {
            window, term, argv, ..
        })) => (window, term, argv),
        Ok(Some(Frame::Stop)) => return daemon.stop(),
        _ => return,
    };
    let session = daemon.next_session();
    let (argv, shares) = match prepare(daemon, &args, session) {
        Ok(prepared) => prepared,
        Err(message) => return refuse(&mut client, &message, 125),
    };
    let Ok(frames) = daemon.open(session, argv, window, term) else {
        return refuse(&mut client, "the instance is stopping", 125);
    };

    // The guest's frames for this session, to the client.
    let Ok(mut to_client) = client.try_clone() else {
        return;
    };
    let owner = daemon.clone();
    let writer = thread::spawn(move || {
        while let Ok(frame) = frames.recv() {
            let done = matches!(frame, Frame::Exit { .. });
            if done {
                // What the command wrote is on the disk before it is done.
                owner.finish(session, &shares);
            }
            let _ = frame.for_session(0).write_to(&mut to_client);
            if done {
                // The client may still be sending; its reader ends here.
                let _ = to_client.shutdown(std::net::Shutdown::Both);
                return;
            }
        }
    });

    // The client's frames, to the guest as this session's.
    loop {
        match Frame::read_from(&mut client) {
            Ok(Some(Frame::Stop)) => daemon.stop(),
            Ok(Some(frame)) => {
                if daemon.to_session(session, frame).is_err() {
                    break;
                }
            }
            // The client went away: hang up on its command, as a closed
            // terminal does.
            _ => {
                if daemon.is_open(session) {
                    let _ = daemon.to_session(session, Frame::Signal { session, number: 1 });
                }
                break;
            }
        }
    }
    let _ = writer.join();
}
