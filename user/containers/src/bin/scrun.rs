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

use clap::{Parser, Subcommand};
use scarlet_containers::client::{self, request};
use scarlet_containers::oci;
use scarlet_containers::protocol::{ContainerState, Creation, Reply, Request};
use scarlet_os::{Handle, environment::VfsView};
use std::process::ExitCode;

/// Exit status when the container could not be started (as `docker run`).
const START_FAILED: u8 = 125;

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
            layers: 0,
            publish: Vec::new(),
        },
        rootfs,
        binds,
    })
}

fn print_state(state: &ContainerState) {
    match serde_json::to_string_pretty(state) {
        Ok(text) => println!("{text}"),
        Err(_) => eprintln!("scrun: cannot print the state"),
    }
}

/// Turn a reply that should be `Done` into a status.
fn done(reply: Result<Reply, String>) -> Result<ExitCode, String> {
    client::done(reply).map(|()| ExitCode::SUCCESS)
}

/// Create the bundle's container, or with `run` also run it.
fn create(bundle: Bundle, run: bool) -> Result<Reply, String> {
    client::create(bundle.creation, &[bundle.rootfs], &bundle.binds, run)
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

#[derive(Parser)]
#[command(
    name = "scrun",
    about = "An OCI container runtime command line, after runc"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Write a config.json this runtime accepts.
    Spec {
        #[arg(short, long, default_value = ".")]
        bundle: String,
    },
    /// Create and start a container, and wait for it unless detached.
    Run {
        #[arg(short, long, default_value = ".")]
        bundle: String,
        #[arg(short, long)]
        detach: bool,
        id: String,
    },
    /// Create a container without starting it.
    Create {
        #[arg(short, long, default_value = ".")]
        bundle: String,
        id: String,
    },
    /// Start a created container.
    Start { id: String },
    /// Print a container's OCI state.
    State { id: String },
    /// Send a container a signal.
    Kill {
        id: String,
        #[arg(default_value = "TERM")]
        signal: String,
    },
    /// Delete a container.
    Delete {
        #[arg(short, long)]
        force: bool,
        id: String,
    },
    /// List the containers.
    List,
}

fn command(command: Command) -> Result<ExitCode, String> {
    match command {
        Command::Spec { bundle } => spec(&bundle),
        Command::Run { bundle, detach, id } => {
            let bundle = open_bundle(&id, &bundle)?;
            if detach {
                done(create(bundle, false))?;
                return done(request(&Request::Start { id }));
            }
            match create(bundle, true)? {
                Reply::Exited(status) => Ok(ExitCode::from(u8::try_from(status).unwrap_or(255))),
                Reply::Error(error) => Err(error),
                _ => Err(String::from("unexpected reply from scontainerd")),
            }
        }
        Command::Create { bundle, id } => done(create(open_bundle(&id, &bundle)?, false)),
        Command::Start { id } => done(request(&Request::Start { id })),
        Command::State { id } => match request(&Request::State { id })? {
            Reply::State(state) => {
                print_state(&state);
                Ok(ExitCode::SUCCESS)
            }
            Reply::Error(error) => Err(error),
            _ => Err(String::from("unexpected reply from scontainerd")),
        },
        Command::Kill { id, signal: name } => {
            let signal = signal(&name).ok_or_else(|| format!("unknown signal {name}"))?;
            done(request(&Request::Kill {
                id,
                signal,
                group: false,
                exec: None,
            }))
        }
        Command::Delete { force, id } => done(request(&Request::Delete { id, force })),
        Command::List => match request(&Request::List)? {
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
    }
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let starting = matches!(cli.command, Command::Run { .. });
    match command(cli.command) {
        Ok(code) => code,
        Err(error) => {
            eprintln!("scrun: {error}");
            ExitCode::from(if starting { START_FAILED } else { 1 })
        }
    }
}
