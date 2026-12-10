//! scrun: an OCI container runtime command line, after runc.
//!
//! ```text
//! scrun spec   [--bundle DIR]
//! scrun run    [--bundle DIR] [--detach] ID
//! scrun create [--bundle DIR] ID
//! scrun start  ID
//! scrun state  ID
//! scrun kill   ID [SIGNAL]
//! scrun delete [--force] ID
//! scrun list
//! ```
//!
//! The bundle defaults to the current directory. `scrun` reads the bundle's
//! `config.json` and opens its root filesystem and bind-mount sources itself,
//! then hands them to scontainerd, which runs the container. The container's
//! process gets this command's standard streams; `run` waits for it and exits
//! with its status.

#[path = "oci.rs"]
#[allow(dead_code)]
mod oci;
#[path = "protocol.rs"]
#[allow(dead_code)]
mod protocol;

use protocol::{ContainerState, Creation, Reply, Request, SOCKET_PATH};
use scarlet_os::{Handle, environment::VfsView, socket::Socket};
use scarlet_sys::{Syscall, syscall1};
use std::process::ExitCode;

const USAGE: &str = "usage: scrun spec [--bundle DIR]
       scrun run [--bundle DIR] [--detach] ID
       scrun create [--bundle DIR] ID
       scrun start ID
       scrun state ID
       scrun kill ID [SIGNAL]
       scrun delete [--force] ID
       scrun list";

/// Exit status when the container could not be started (as `docker run`).
const START_FAILED: u8 = 125;

fn duplicate(raw: usize) -> Result<Handle, String> {
    // SAFETY: duplication only borrows the descriptor for this call.
    let duplicate = unsafe { syscall1(Syscall::HandleDuplicate, raw) };
    if duplicate == usize::MAX {
        return Err(String::from("cannot share the standard streams"));
    }
    // SAFETY: the syscall returned a new, exclusively owned handle.
    unsafe { Handle::from_raw(duplicate as i32) }
        .map_err(|_| String::from("cannot share the standard streams"))
}

fn absolute(path: &str, base: &str) -> String {
    if path.starts_with('/') {
        path.to_owned()
    } else if base.ends_with('/') {
        format!("{base}{path}")
    } else {
        format!("{base}/{path}")
    }
}

fn signal(name: &str) -> Option<i32> {
    if let Ok(number) = name.parse() {
        return Some(number);
    }
    let name = name.strip_prefix("SIG").unwrap_or(name);
    Some(match name {
        "HUP" => 1,
        "INT" => 2,
        "QUIT" => 3,
        "KILL" => 9,
        "USR1" => 10,
        "USR2" => 12,
        "TERM" => 15,
        "CONT" => 18,
        "STOP" => 19,
        _ => return None,
    })
}

/// A bundle opened for the daemon.
struct Bundle {
    creation: Creation,
    rootfs: Handle,
    binds: Vec<Handle>,
}

fn open_directory(view: &VfsView, path: &str) -> Result<Handle, String> {
    view.open(path, 0)
        .map_err(|_| format!("cannot open {path}"))
}

fn open_bundle(id: &str, directory: &str) -> Result<Bundle, String> {
    let cwd = std::env::current_dir()
        .map_err(|_| "no working directory")?
        .to_string_lossy()
        .into_owned();
    let bundle = absolute(directory, &cwd);
    let config_path = absolute("config.json", &bundle);
    let config =
        std::fs::read_to_string(&config_path).map_err(|_| format!("cannot read {config_path}"))?;
    let spec: oci::Spec =
        serde_json::from_str(&config).map_err(|error| format!("{config_path}: {error}"))?;
    let root = spec
        .root
        .as_ref()
        .ok_or_else(|| format!("{config_path} has no root"))?;
    let view = VfsView::current().map_err(|_| "no current View")?;
    let rootfs = open_directory(&view, &absolute(&root.path, &bundle))?;
    let binds = spec
        .mounts
        .iter()
        .filter(|mount| mount.is_bind())
        .map(|mount| {
            let source = mount
                .source
                .as_deref()
                .ok_or_else(|| format!("bind mount on {} has no source", mount.destination))?;
            open_directory(&view, &absolute(source, &bundle))
        })
        .collect::<Result<_, _>>()?;
    Ok(Bundle {
        creation: Creation {
            id: id.to_owned(),
            bundle,
            config,
        },
        rootfs,
        binds,
    })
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
            Err(_) => return Err(String::from("connection to scontainerd failed")),
        }
    }
    serde_json::from_slice(reply.trim_ascii_end())
        .map_err(|_| String::from("scontainerd sent no reply"))
}

/// Send a request that carries no handles.
fn request(request: &Request) -> Result<Reply, String> {
    let connection = connect()?;
    let body = serde_json::to_vec(request).map_err(|_| "cannot encode the request")?;
    let stdin = duplicate(0)?;
    connection
        .send_handle_and_data(&stdin, &body)
        .map_err(|_| "cannot send the request")?;
    read_reply(&connection)
}

/// Send a creation request with the standard streams and the bundle.
fn create(bundle: Bundle, run: bool) -> Result<Reply, String> {
    let streams = [duplicate(0)?, duplicate(1)?, duplicate(2)?];
    let connection = connect()?;
    let request = if run {
        Request::Run(bundle.creation)
    } else {
        Request::Create(bundle.creation)
    };
    let body = serde_json::to_vec(&request).map_err(|_| "cannot encode the request")?;
    connection
        .send_handle_and_data(&streams[0], &body)
        .map_err(|_| "cannot send the request")?;
    for handle in streams[1..]
        .iter()
        .chain([&bundle.rootfs])
        .chain(&bundle.binds)
    {
        connection
            .send_handle(handle)
            .map_err(|_| "cannot send the bundle")?;
    }
    read_reply(&connection)
}

fn print_state(state: &ContainerState) {
    match serde_json::to_string_pretty(state) {
        Ok(text) => println!("{text}"),
        Err(_) => eprintln!("scrun: cannot print the state"),
    }
}

/// Turn a reply that should be `Done` into a status.
fn done(reply: Result<Reply, String>) -> Result<ExitCode, String> {
    match reply? {
        Reply::Done => Ok(ExitCode::SUCCESS),
        Reply::Error(error) => Err(error),
        _ => Err(String::from("unexpected reply from scontainerd")),
    }
}

fn spec(bundle: &str) -> Result<ExitCode, String> {
    let path = absolute("config.json", bundle);
    if std::fs::metadata(&path).is_ok() {
        return Err(format!("{path} already exists"));
    }
    let text = serde_json::to_string_pretty(&oci::example())
        .map_err(|_| "cannot encode the configuration")?;
    std::fs::write(&path, text + "\n").map_err(|_| format!("cannot write {path}"))?;
    Ok(ExitCode::SUCCESS)
}

fn command(args: &[String]) -> Result<ExitCode, String> {
    let usage = || Err(USAGE.to_owned());
    let Some((command, rest)) = args.split_first() else {
        return usage();
    };
    let mut bundle = String::from(".");
    let mut detach = false;
    let mut force = false;
    let mut positional = Vec::new();
    let mut rest = rest.iter();
    while let Some(arg) = rest.next() {
        match arg.as_str() {
            "--bundle" | "-b" => match rest.next() {
                Some(directory) => bundle = directory.clone(),
                None => return usage(),
            },
            "--detach" | "-d" => detach = true,
            "--force" | "-f" => force = true,
            option if option.starts_with('-') => return usage(),
            value => positional.push(value),
        }
    }
    match (command.as_str(), positional.as_slice()) {
        ("spec", []) => spec(&bundle),
        ("run", [id]) => {
            let bundle = open_bundle(id, &bundle)?;
            if detach {
                done(create(bundle, false))?;
                return done(request(&Request::Start {
                    id: (*id).to_owned(),
                }));
            }
            match create(bundle, true)? {
                Reply::Exited(status) => Ok(ExitCode::from(u8::try_from(status).unwrap_or(255))),
                Reply::Error(error) => Err(error),
                _ => Err(String::from("unexpected reply from scontainerd")),
            }
        }
        ("create", [id]) => done(create(open_bundle(id, &bundle)?, false)),
        ("start", [id]) => done(request(&Request::Start {
            id: (*id).to_owned(),
        })),
        ("state", [id]) => match request(&Request::State {
            id: (*id).to_owned(),
        })? {
            Reply::State(state) => {
                print_state(&state);
                Ok(ExitCode::SUCCESS)
            }
            Reply::Error(error) => Err(error),
            _ => Err(String::from("unexpected reply from scontainerd")),
        },
        ("kill", [id, rest @ ..]) if rest.len() <= 1 => {
            let name = rest.first().copied().unwrap_or("TERM");
            let signal = signal(name).ok_or_else(|| format!("unknown signal {name}"))?;
            done(request(&Request::Kill {
                id: (*id).to_owned(),
                signal,
            }))
        }
        ("delete", [id]) => done(request(&Request::Delete {
            id: (*id).to_owned(),
            force,
        })),
        ("list", []) => match request(&Request::List)? {
            Reply::List(states) => {
                println!("{:<24} {:<8} {:>8}  BUNDLE", "ID", "STATUS", "PID");
                for state in states {
                    let pid = state.pid.map_or(String::from("-"), |pid| pid.to_string());
                    println!(
                        "{:<24} {:<8} {:>8}  {}",
                        state.id, state.status, pid, state.bundle
                    );
                }
                Ok(ExitCode::SUCCESS)
            }
            Reply::Error(error) => Err(error),
            _ => Err(String::from("unexpected reply from scontainerd")),
        },
        _ => usage(),
    }
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let starting = matches!(args.first().map(String::as_str), Some("run"));
    match command(&args) {
        Ok(code) => code,
        Err(error) if error == USAGE => {
            eprintln!("{USAGE}");
            ExitCode::from(2)
        }
        Err(error) => {
            eprintln!("scrun: {error}");
            ExitCode::from(if starting { START_FAILED } else { 1 })
        }
    }
}
