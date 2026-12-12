//! scbox's daemon: a long-running instance that runs clients' commands.
//!
//! Clients connect to a Unix socket in the state directory and speak
//! `scbox_cli::link` frames, as scbox-agent does over the host link: a Start
//! with the client's own arguments, then input, window sizes and signals.
//! The daemon turns the arguments into the guest's command (sharing `-v`
//! directories for the session), gives the session a number of its own on
//! the link, and relays frames both ways until the command's status.
//!
//! When a command ends, the root disk is synced before its status reaches the
//! client, so what it wrote survives the daemon. A Stop frame or SIGTERM,
//! SIGINT or SIGHUP to the daemon stops scbox-agent, which powers the
//! instance off.

use crate::{HostCli, HostCommand, PageSize, guest_command, signals};
use clap::Parser;
use scarlet_hosted_devices::{hostfs, link::Link};
use scbox_cli::link::{Frame, Stream};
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

struct Daemon {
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
}

/// Serve clients at `socket` over the guest's `link`.
pub fn start(
    link: Link,
    socket: &Path,
    root: Option<File>,
    page_size: Option<PageSize>,
) -> io::Result<()> {
    // This daemon holds the state directory's lock, so a socket left here
    // is a stale one.
    let _ = std::fs::remove_file(socket);
    let listener = UnixListener::bind(socket)?;
    std::fs::set_permissions(socket, std::fs::Permissions::from_mode(0o600))?;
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
                let _ = stopping.send(Frame::Stop);
            }
        })?;

    thread::Builder::new()
        .name("scbox-daemon-accept".into())
        .spawn(move || {
            for client in listener.incoming().flatten() {
                let daemon = daemon.clone();
                let _ = thread::Builder::new()
                    .name("scbox-daemon-client".into())
                    .spawn(move || serve(&daemon, client));
            }
        })?;
    Ok(())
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
        Some(HostCommand::Guest(command)) => {
            let prefix = format!("session{session}-");
            let mut shares = Vec::new();
            let argv = guest_command(command, &prefix, &mut shares)?;
            Ok((argv, shares))
        }
        Some(HostCommand::System { .. }) => Err(String::from("system commands are the client's")),
        None => Ok((cli.raw, Vec::new())),
    }
}

fn serve(daemon: &Arc<Daemon>, mut client: UnixStream) {
    let (window, term, args) = match Frame::read_from(&mut client) {
        Ok(Some(Frame::Start {
            window, term, argv, ..
        })) => (window, term, argv),
        Ok(Some(Frame::Stop)) => {
            let _ = daemon.send(Frame::Stop);
            return;
        }
        _ => return,
    };
    let session = daemon.next.fetch_add(1, Ordering::Relaxed);
    let (argv, shares) = match prepare(daemon, &args, session) {
        Ok(prepared) => prepared,
        Err(message) => return refuse(&mut client, &message, 125),
    };
    let (sender, frames) = mpsc::channel();
    daemon.sessions.lock().unwrap().insert(session, sender);
    if daemon
        .send(Frame::Start {
            session,
            window,
            term,
            argv,
        })
        .is_err()
    {
        daemon.sessions.lock().unwrap().remove(&session);
        return refuse(&mut client, "the instance is stopping", 125);
    }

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
                if let Some(root) = &owner.root {
                    let _ = root.sync_all();
                }
                owner.sessions.lock().unwrap().remove(&session);
                for share in &shares {
                    hostfs::remove_share(share);
                }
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
            Ok(Some(Frame::Stop)) => {
                let _ = daemon.send(Frame::Stop);
            }
            Ok(Some(frame)) => {
                if daemon.send(frame.for_session(session)).is_err() {
                    break;
                }
            }
            // The client went away: hang up on its command, as a closed
            // terminal does.
            _ => {
                if daemon.sessions.lock().unwrap().contains_key(&session) {
                    let _ = daemon.send(Frame::Signal { session, number: 1 });
                }
                break;
            }
        }
    }
    let _ = writer.join();
}
