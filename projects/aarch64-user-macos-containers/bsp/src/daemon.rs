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

/// A guest command ready to run, with what the daemon does around it.
#[derive(Default)]
pub struct Prepared {
    pub argv: Vec<String>,
    /// hostfs shares made for it, removed when it ends.
    pub shares: Vec<String>,
    /// The guest container's name and the ports it publishes.
    pub publish: Option<(String, Vec<scbox_cli::Publish>)>,
    /// The command starts a container and returns (`run -d`), so its ports
    /// are relayed after it ends, while the container runs.
    pub detached: bool,
}

pub struct Daemon {
    link: Mutex<Link>,
    /// Where each session's frames from the guest go.
    sessions: Mutex<HashMap<u32, mpsc::Sender<Frame>>>,
    next: AtomicU32,
    /// The disk images, synchronized as each session ends.
    disks: Vec<File>,
    page_size: Option<PageSize>,
    /// Relays of detached containers' ports, by container, kept while the
    /// container runs.
    kept: Mutex<HashMap<String, crate::ports::Relay>>,
    reaping: std::sync::Once,
}

impl Daemon {
    /// Keep relaying a detached container's ports until it is gone.
    pub fn keep_relay(self: &Arc<Self>, name: String, relay: crate::ports::Relay) {
        self.kept.lock().unwrap().insert(name, relay);
        let daemon = self.clone();
        self.reaping.call_once(|| {
            let _ = thread::Builder::new()
                .name("scbox-daemon-reaper".into())
                .spawn(move || daemon.reap());
        });
    }

    /// Drop the relays of containers that stopped or went away.
    fn reap(&self) {
        loop {
            thread::sleep(std::time::Duration::from_secs(2));
            if self.kept.lock().unwrap().is_empty() {
                continue;
            }
            let argv = ["scbox", "ps", "--format", "json"]
                .map(String::from)
                .to_vec();
            let Ok((0, output, _)) = self.collect_quietly(argv) else {
                continue;
            };
            let running: Vec<String> = String::from_utf8_lossy(&output)
                .lines()
                .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
                .filter(|state| state["status"] == "running")
                .filter_map(|state| state["id"].as_str().map(str::to_owned))
                .collect();
            self.kept
                .lock()
                .unwrap()
                .retain(|name, _| running.contains(name));
        }
    }

    fn send(&self, frame: Frame) -> io::Result<()> {
        self.link.lock().unwrap().write_all(&frame.encode())
    }

    /// A number for a new session.
    pub fn next_session(&self) -> u32 {
        self.next.fetch_add(1, Ordering::Relaxed)
    }

    /// The guest's command for a command of the guest's scbox, for session
    /// `session`: its Mac directories are shared, and the ports it publishes
    /// are left for the daemon to relay.
    pub fn prepare(&self, command: scbox_cli::Command, session: u32) -> Result<Prepared, String> {
        let prefix = format!("session{session}-");
        let mut prepared = Prepared {
            detached: matches!(&command, scbox_cli::Command::Run { detach: true, .. }),
            ..Prepared::default()
        };
        prepared.argv = guest_command(
            command,
            &prefix,
            &mut prepared.shares,
            &mut prepared.publish,
        )?;
        Ok(prepared)
    }

    /// Connect to TCP `port` at `address` in the guest as session `session`.
    pub fn connect(
        &self,
        session: u32,
        address: String,
        port: u16,
    ) -> io::Result<mpsc::Receiver<Frame>> {
        let (sender, frames) = mpsc::channel();
        self.sessions.lock().unwrap().insert(session, sender);
        let connected = self.send(Frame::Connect {
            session,
            address,
            port,
        });
        if connected.is_err() {
            self.sessions.lock().unwrap().remove(&session);
        }
        connected.map(|()| frames)
    }

    /// Forget a session that changed nothing on the disk.
    pub fn close(&self, session: u32) {
        self.sessions.lock().unwrap().remove(&session);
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
        for disk in &self.disks {
            let _ = disk.sync_all();
        }
        self.sessions.lock().unwrap().remove(&session);
        for share in shares {
            hostfs::remove_share(share);
        }
    }

    /// Run `argv` in the guest without input; its status, output and errors.
    pub fn collect(&self, argv: Vec<String>) -> Result<(i32, Vec<u8>, Vec<u8>), String> {
        self.collect_with(argv, true)
    }

    /// [`Daemon::collect`] for a command that changes nothing on the disk.
    pub fn collect_quietly(&self, argv: Vec<String>) -> Result<(i32, Vec<u8>, Vec<u8>), String> {
        self.collect_with(argv, false)
    }

    fn collect_with(
        &self,
        argv: Vec<String>,
        sync: bool,
    ) -> Result<(i32, Vec<u8>, Vec<u8>), String> {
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
                    if sync {
                        self.finish(session, &[]);
                    } else {
                        self.close(session);
                    }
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
    disks: Vec<File>,
    page_size: Option<PageSize>,
) -> io::Result<Arc<Daemon>> {
    let listener = listen(socket)?;
    let reader = link.handle();
    let daemon = Arc::new(Daemon {
        link: Mutex::new(link),
        sessions: Mutex::default(),
        next: AtomicU32::new(1),
        disks,
        page_size,
        kept: Mutex::default(),
        reaping: std::sync::Once::new(),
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
fn prepare(daemon: &Daemon, args: &[String], session: u32) -> Result<Prepared, String> {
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
        None => Ok(Prepared {
            argv: cli.raw,
            ..Prepared::default()
        }),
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
    let Prepared {
        argv,
        shares,
        publish,
        detached,
    } = match prepare(daemon, &args, session) {
        Ok(prepared) => prepared,
        Err(message) => return refuse(&mut client, &message, 125),
    };
    // The ports are bound before the command starts, so one in use fails it.
    let relay = match &publish {
        Some((name, ports)) => match crate::ports::publish(daemon, ports, name) {
            Ok(relay) => Some(relay),
            Err(message) => return refuse(&mut client, &message, 125),
        },
        None => None,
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
        // The ports stay relayed while this thread waits for the command,
        // and for a container it started in the background, while that runs.
        let mut relay = relay;
        while let Ok(frame) = frames.recv() {
            let done = matches!(frame, Frame::Exit { .. });
            if let Frame::Exit { status: 0, .. } = frame
                && detached
                && let (Some(kept), Some((name, _))) = (relay.take(), &publish)
            {
                owner.keep_relay(name.clone(), kept);
            }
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
