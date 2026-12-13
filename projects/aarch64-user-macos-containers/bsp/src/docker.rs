//! The Docker Engine API on `docker.sock` in the state directory, so that
//! `docker` (with a context naming that socket) drives scbox's daemon.
//!
//! The daemon keeps a table of the containers made through the API. `create`
//! records one; `start` runs it as a session of the guest's `scbox run` in
//! the foreground, whatever `docker run -d` asked, so the daemon has its
//! streams and status: an attached client gets them, and everything it
//! wrote is kept for `logs`. `wait`, `stop`, `kill`, `rm`, `ps` and `inspect`
//! answer from the table. Images are the guest's: `pull`, `images` and `rmi`
//! run the guest's scbox.
//!
//! Each request is one connection, closed after the response, except attach,
//! which keeps it as the container's streams.

use crate::daemon::Daemon;
use scbox_cli::link::{Frame, Stream, WindowSize};
use scbox_engine::{
    api::{self, CreateConfig, ExecConfig, ExecStart},
    http::{self, Request},
};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    io::{self, BufReader, Read, Write},
    os::unix::net::UnixStream,
    path::Path,
    sync::{Arc, Condvar, Mutex},
    thread,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

/// A container's output kept for `logs`, at most.
const LOG_LIMIT: usize = 4 * 1024 * 1024;

fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |time| time.as_secs() as i64)
}

fn new_id() -> String {
    let mut bytes = [0u8; 32];
    if let Ok(mut random) = std::fs::File::open("/dev/urandom") {
        let _ = random.read_exact(&mut bytes);
    }
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Status {
    Created,
    Running,
    Exited,
}

struct State {
    status: Status,
    exit_code: i32,
    started: i64,
    finished: i64,
    session: Option<u32>,
    /// The attached client's connection.
    attached: Option<UnixStream>,
    /// Output for `logs`: the stream (1 or 2) and its bytes.
    logs: Vec<(u8, Vec<u8>)>,
    log_bytes: usize,
    removed: bool,
}

struct Container {
    id: String,
    name: String,
    created: i64,
    config: CreateConfig,
    state: Mutex<State>,
    changed: Condvar,
}

impl Container {
    fn inspect(&self) -> Value {
        let state = self.state.lock().unwrap();
        let status = match state.status {
            Status::Created => "created",
            Status::Running => "running",
            Status::Exited => "exited",
        };
        let time = |seconds: i64| {
            if seconds == 0 {
                String::from("0001-01-01T00:00:00Z")
            } else {
                rfc3339(seconds)
            }
        };
        json!({
            "Id": self.id,
            "Name": format!("/{}", self.name),
            "Created": rfc3339(self.created),
            "Path": self.config.command_line(),
            "Args": [],
            "Image": self.config.image,
            "State": {
                "Status": status,
                "Running": state.status == Status::Running,
                "Paused": false,
                "Restarting": false,
                "OOMKilled": false,
                "Dead": false,
                "Pid": 0,
                "ExitCode": state.exit_code,
                "Error": "",
                "StartedAt": time(state.started),
                "FinishedAt": time(state.finished),
            },
            "Config": {
                "Image": self.config.image,
                "Cmd": self.config.cmd,
                "Entrypoint": self.config.entrypoint,
                "Env": self.config.env,
                "WorkingDir": self.config.working_dir,
                "Tty": self.config.tty,
                "OpenStdin": self.config.open_stdin,
                "AttachStdin": self.config.attach_stdin,
                "AttachStdout": self.config.attach_stdout,
                "AttachStderr": self.config.attach_stderr,
                "Labels": {},
            },
            "HostConfig": {
                "AutoRemove": self.config.host_config.auto_remove,
                "Binds": self.config.host_config.binds,
                "NetworkMode": "default",
            },
            "Mounts": [],
            "NetworkSettings": { "Networks": {} },
        })
    }

    fn summary(&self) -> Value {
        let state = self.state.lock().unwrap();
        let (status_name, status_text) = match state.status {
            Status::Created => ("created", String::from("Created")),
            Status::Running => ("running", format!("Up {}", ago(state.started))),
            Status::Exited => (
                "exited",
                format!("Exited ({}) {} ago", state.exit_code, ago(state.finished)),
            ),
        };
        json!({
            "Id": self.id,
            "Names": [format!("/{}", self.name)],
            "Image": self.config.image,
            "ImageID": "",
            "Command": self.config.command_line(),
            "Created": self.created,
            "State": status_name,
            "Status": status_text,
            "Ports": self
                .config
                .publishes()
                .unwrap_or_default()
                .iter()
                .map(|port| json!({
                    "IP": port.host_address,
                    "PrivatePort": port.container_port,
                    "PublicPort": port.host_port,
                    "Type": "tcp",
                }))
                .collect::<Vec<_>>(),
            "Labels": {},
            "Mounts": [],
            "HostConfig": { "NetworkMode": "default" },
            "NetworkSettings": { "Networks": {} },
        })
    }
}

fn ago(seconds: i64) -> String {
    let elapsed = (now() - seconds).max(0);
    match elapsed {
        0..=59 => format!("{elapsed} seconds"),
        60..=3599 => format!("{} minutes", elapsed / 60),
        _ => format!("{} hours", elapsed / 3600),
    }
}

fn rfc3339(seconds: i64) -> String {
    let days = seconds.div_euclid(86_400);
    let rest = seconds.rem_euclid(86_400);
    // Civil date from days (Howard Hinnant's algorithm).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let day_of_era = z - era * 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_index = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_index + 2) / 5 + 1;
    let month = if month_index < 10 {
        month_index + 3
    } else {
        month_index - 9
    };
    let year = year_of_era + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        rest / 3600,
        rest % 3600 / 60,
        rest % 60
    )
}

pub struct Engine {
    daemon: Arc<Daemon>,
    containers: Mutex<HashMap<String, Arc<Container>>>,
    execs: Mutex<HashMap<String, Arc<Exec>>>,
}

/// A process `docker exec` runs in a container: made by `exec`, run by
/// `start` as a session of the guest's `scbox exec`.
struct Exec {
    id: String,
    container: Arc<Container>,
    config: ExecConfig,
    state: Mutex<ExecState>,
}

#[derive(Default)]
struct ExecState {
    running: bool,
    exit_code: Option<i32>,
    session: Option<u32>,
}

impl Exec {
    fn inspect(&self) -> Value {
        let state = self.state.lock().unwrap();
        json!({
            "ID": self.id,
            "ContainerID": self.container.id,
            "Running": state.running,
            "ExitCode": state.exit_code,
            "OpenStdin": self.config.attach_stdin,
            "OpenStdout": self.config.attach_stdout,
            "OpenStderr": self.config.attach_stderr,
            "CanRemove": false,
            "DetachKeys": "",
            "Pid": 0,
            "ProcessConfig": {
                "tty": self.config.tty,
                "entrypoint": self.config.cmd[0],
                "arguments": self.config.cmd[1..],
                "privileged": false,
                "user": self.config.user,
            },
        })
    }
}

/// Serve the Docker Engine API at `socket`.
pub fn start(daemon: Arc<Daemon>, socket: &Path) -> io::Result<()> {
    let listener = crate::daemon::listen(socket)?;
    let engine = Arc::new(Engine {
        daemon,
        containers: Mutex::default(),
        execs: Mutex::default(),
    });
    thread::Builder::new()
        .name("scbox-docker-accept".into())
        .spawn(move || {
            for connection in listener.incoming().flatten() {
                let engine = engine.clone();
                let _ = thread::Builder::new()
                    .name("scbox-docker".into())
                    .spawn(move || {
                        let _ = engine.serve(connection);
                    });
            }
        })?;
    Ok(())
}

impl Engine {
    /// A container by its ID, a prefix of it, or its name.
    fn find(&self, key: &str) -> Option<Arc<Container>> {
        let containers = self.containers.lock().unwrap();
        let key = key.trim_start_matches('/');
        if let Some(container) = containers.get(key) {
            return Some(container.clone());
        }
        let mut matches = containers
            .values()
            .filter(|container| container.name == key || container.id.starts_with(key));
        let first = matches.next()?.clone();
        matches.next().is_none().then_some(first)
    }

    fn serve(self: &Arc<Self>, connection: UnixStream) -> io::Result<()> {
        let mut reader = BufReader::new(connection.try_clone()?);
        let mut writer = connection;
        let Some(request) = Request::read(&mut reader)? else {
            return Ok(());
        };
        let segments = request.segments();
        let method = request.method.as_str();
        match (method, segments.as_slice()) {
            ("GET" | "HEAD", ["_ping"]) => {
                http::respond(&mut writer, 200, "text/plain; charset=utf-8", b"OK")
            }
            ("GET", ["version"]) => http::json(&mut writer, 200, &version()),
            ("GET", ["info"]) => http::json(&mut writer, 200, &self.info()),
            ("GET", ["containers", "json"]) => {
                let all = request.flag("all");
                let list: Vec<Value> = self
                    .containers
                    .lock()
                    .unwrap()
                    .values()
                    .filter(|container| {
                        all || container.state.lock().unwrap().status == Status::Running
                    })
                    .map(|container| container.summary())
                    .collect();
                http::json(&mut writer, 200, &Value::Array(list))
            }
            ("POST", ["containers", "create"]) => self.create(&request, &mut writer),
            ("GET", ["containers", key, "json"]) => match self.find(key) {
                Some(container) => http::json(&mut writer, 200, &container.inspect()),
                None => no_container(&mut writer, key),
            },
            ("POST", ["containers", key, "attach"]) => match self.find(key) {
                Some(container) => {
                    let early = http::leftover(&reader);
                    self.attach(&container, &request, writer, early)
                }
                None => no_container(&mut writer, key),
            },
            ("POST", ["containers", key, "wait"]) => match self.find(key) {
                Some(container) => wait(&container, &mut writer),
                None => no_container(&mut writer, key),
            },
            ("POST", ["containers", key, "start"]) => match self.find(key) {
                Some(container) => self.start_container(&container, &mut writer),
                None => no_container(&mut writer, key),
            },
            ("POST", ["containers", key, "stop"]) => match self.find(key) {
                Some(container) => {
                    let grace = request
                        .query
                        .get("t")
                        .and_then(|seconds| seconds.parse().ok())
                        .unwrap_or(10);
                    self.stop_container(&container, grace, &mut writer)
                }
                None => no_container(&mut writer, key),
            },
            ("POST", ["containers", key, "kill"]) => match self.find(key) {
                Some(container) => {
                    let number = request.query.get("signal").map_or(9, |name| signal(name));
                    self.signal(&container, number);
                    http::respond(&mut writer, 204, "text/plain", b"")
                }
                None => no_container(&mut writer, key),
            },
            ("POST", ["containers", key, "resize"]) => match self.find(key) {
                Some(container) => {
                    let size = |name: &str| request.query.get(name).and_then(|n| n.parse().ok());
                    if let (Some(rows), Some(columns), Some(session)) = (
                        size("h"),
                        size("w"),
                        container.state.lock().unwrap().session,
                    ) {
                        let window = WindowSize { rows, columns };
                        let _ = self
                            .daemon
                            .to_session(session, Frame::Resize { session, window });
                    }
                    http::respond(&mut writer, 200, "text/plain", b"")
                }
                None => no_container(&mut writer, key),
            },
            ("POST", ["containers", key, "exec"]) => match self.find(key) {
                Some(container) => self.create_exec(container, &request, &mut writer),
                None => no_container(&mut writer, key),
            },
            ("POST", ["exec", id, "start"]) => match self.find_exec(id) {
                Some(exec) => {
                    let early = http::leftover(&reader);
                    self.start_exec(exec, &request, writer, early)
                }
                None => no_exec(&mut writer, id),
            },
            ("GET", ["exec", id, "json"]) => match self.find_exec(id) {
                Some(exec) => http::json(&mut writer, 200, &exec.inspect()),
                None => no_exec(&mut writer, id),
            },
            ("POST", ["exec", id, "resize"]) => match self.find_exec(id) {
                Some(exec) => {
                    let size = |name: &str| request.query.get(name).and_then(|n| n.parse().ok());
                    if let (Some(rows), Some(columns), Some(session)) =
                        (size("h"), size("w"), exec.state.lock().unwrap().session)
                    {
                        let window = WindowSize { rows, columns };
                        let _ = self
                            .daemon
                            .to_session(session, Frame::Resize { session, window });
                    }
                    http::respond(&mut writer, 200, "text/plain", b"")
                }
                None => no_exec(&mut writer, id),
            },
            ("GET", ["containers", key, "logs"]) => match self.find(key) {
                Some(container) => logs(&container, &request, &mut writer),
                None => no_container(&mut writer, key),
            },
            ("DELETE", ["containers", key]) => match self.find(key) {
                Some(container) => self.remove(&container, request.flag("force"), &mut writer),
                None => no_container(&mut writer, key),
            },
            ("GET", ["images", "json"]) => match self.images() {
                Ok(lines) => http::json(&mut writer, 200, &api::images(&lines)),
                Err(message) => http::error(&mut writer, 500, &message),
            },
            ("POST", ["images", "create"]) => self.pull(&request, &mut writer),
            ("GET", ["images", name @ .., "json"]) => {
                self.inspect_image(&name.join("/"), &mut writer)
            }
            ("DELETE", ["images", name @ ..]) => self.remove_image(&name.join("/"), &mut writer),
            ("GET", ["volumes"]) => match self.volumes() {
                Ok(volumes) => http::json(
                    &mut writer,
                    200,
                    &json!({ "Volumes": volumes, "Warnings": [] }),
                ),
                Err(message) => http::error(&mut writer, 500, &message),
            },
            ("POST", ["volumes", "create"]) => self.create_volume(&request, &mut writer),
            ("GET", ["volumes", name]) => match self.volumes() {
                Ok(volumes) => match volumes.into_iter().find(|volume| volume["Name"] == *name) {
                    Some(volume) => http::json(&mut writer, 200, &volume),
                    None => no_volume(&mut writer, name),
                },
                Err(message) => http::error(&mut writer, 500, &message),
            },
            ("DELETE", ["volumes", name]) => self.remove_volume(name, &mut writer),
            _ => http::error(
                &mut writer,
                404,
                &format!(
                    "{} {} is not supported by scbox",
                    request.method, request.path
                ),
            ),
        }
    }

    fn info(&self) -> Value {
        let containers = self.containers.lock().unwrap();
        let running = containers
            .values()
            .filter(|container| container.state.lock().unwrap().status == Status::Running)
            .count();
        json!({
            "ID": "scbox",
            "Containers": containers.len(),
            "ContainersRunning": running,
            "ContainersPaused": 0,
            "ContainersStopped": containers.len() - running,
            "Images": 0,
            "Driver": "overlay",
            "Name": "scbox",
            "OperatingSystem": "Scarlet (hosted on macOS)",
            "OSType": "linux",
            "Architecture": "aarch64",
            "KernelVersion": "scarlet",
            "ServerVersion": env!("CARGO_PKG_VERSION"),
            "NCPU": scarlet::hosted::DEFAULT_VCPUS,
            "MemTotal": crate::RAM_BYTES,
            "Plugins": { "Volume": ["local"], "Network": [], "Log": [] },
            "SecurityOptions": [],
            "Warnings": [],
        })
    }

    /// The guest's images, one JSON line each.
    fn images(&self) -> Result<String, String> {
        let argv = ["scbox", "images", "--format", "json"]
            .map(String::from)
            .to_vec();
        let (status, output, errors) = self.daemon.collect(argv)?;
        if status != 0 {
            return Err(String::from_utf8_lossy(&errors).trim().to_owned());
        }
        Ok(String::from_utf8_lossy(&output).into_owned())
    }

    fn has_image(&self, name: &str) -> Result<Option<Value>, String> {
        let wanted = api::full_reference(name);
        let lines = self.images()?;
        Ok(lines
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .find(|image| {
                image["reference"].as_str() == Some(wanted.as_str())
                    || image["config"]
                        .as_str()
                        .is_some_and(|id| id.trim_start_matches("sha256:").starts_with(name))
            }))
    }

    fn find_exec(&self, id: &str) -> Option<Arc<Exec>> {
        self.execs.lock().unwrap().get(id).cloned()
    }

    fn create_exec(
        &self,
        container: Arc<Container>,
        request: &Request,
        writer: &mut UnixStream,
    ) -> io::Result<()> {
        let config = match ExecConfig::parse(&request.body) {
            Ok(config) => config,
            Err(message) => return http::error(writer, 400, &message),
        };
        if container.state.lock().unwrap().status != Status::Running {
            return http::error(
                writer,
                409,
                &format!("container {} is not running", container.id),
            );
        }
        let id = new_id();
        self.execs.lock().unwrap().insert(
            id.clone(),
            Arc::new(Exec {
                id: id.clone(),
                container,
                config,
                state: Mutex::default(),
            }),
        );
        http::json(writer, 201, &json!({ "Id": id }))
    }

    /// Run an exec as a session. Attached, the connection carries its
    /// streams until it exits; detached, it runs on its own.
    fn start_exec(
        self: &Arc<Self>,
        exec: Arc<Exec>,
        request: &Request,
        mut connection: UnixStream,
        early: Vec<u8>,
    ) -> io::Result<()> {
        let start: ExecStart = serde_json::from_slice(&request.body).unwrap_or_default();
        {
            let mut state = exec.state.lock().unwrap();
            if state.running || state.exit_code.is_some() {
                drop(state);
                return http::error(&mut connection, 409, "exec instance already started");
            }
            state.running = true;
        }
        let session = self.daemon.next_session();
        let prepared = match self
            .daemon
            .prepare(exec.config.command(&exec.container.id[..12]), session)
        {
            Ok(prepared) => prepared,
            Err(message) => {
                exec.state.lock().unwrap().running = false;
                return http::error(&mut connection, 500, &message);
            }
        };
        let shares = prepared.shares;
        let window =
            exec.config
                .tty
                .then(|| match start.console_size.or(exec.config.console_size) {
                    Some([rows, columns]) if rows > 0 && columns > 0 => {
                        WindowSize { rows, columns }
                    }
                    _ => WindowSize {
                        rows: 24,
                        columns: 80,
                    },
                });
        let frames = match self
            .daemon
            .open(session, prepared.argv, window, String::from("xterm"))
        {
            Ok(frames) => frames,
            Err(_) => {
                exec.state.lock().unwrap().running = false;
                return http::error(&mut connection, 500, "the instance is stopping");
            }
        };
        exec.state.lock().unwrap().session = Some(session);
        let attached = if start.detach {
            http::respond(&mut connection, 200, "text/plain", b"")?;
            None
        } else {
            http::upgrade(&mut connection, exec.config.tty)?;
            Some(connection.try_clone()?)
        };

        // Input: from the connection, while it is attached and asked for.
        if attached.is_some() && exec.config.attach_stdin {
            let daemon = self.daemon.clone();
            let mut input = connection.try_clone()?;
            thread::spawn(move || {
                if !early.is_empty()
                    && daemon
                        .to_session(
                            session,
                            Frame::Input {
                                session,
                                data: early,
                            },
                        )
                        .is_err()
                {
                    return;
                }
                let mut buffer = vec![0u8; 16 * 1024];
                loop {
                    match input.read(&mut buffer) {
                        Ok(0) | Err(_) => break,
                        Ok(count) => {
                            let frame = Frame::Input {
                                session,
                                data: buffer[..count].to_vec(),
                            };
                            if daemon.to_session(session, frame).is_err() {
                                return;
                            }
                        }
                    }
                }
                if daemon.is_open(session) {
                    let _ = daemon.to_session(session, Frame::InputEnd { session });
                }
            });
        } else {
            let _ = self.daemon.to_session(session, Frame::InputEnd { session });
        }

        // Output: to the connection, until the process exits.
        let engine = self.clone();
        thread::spawn(move || {
            let mut attached = attached;
            while let Ok(frame) = frames.recv() {
                match frame {
                    Frame::Output { stream, data, .. } => {
                        let (number, wanted) = match stream {
                            Stream::Output => (1, exec.config.attach_stdout),
                            Stream::Error => (2, exec.config.attach_stderr),
                        };
                        if let Some(connection) = attached.as_mut().filter(|_| wanted) {
                            let bytes = if exec.config.tty {
                                data
                            } else {
                                api::multiplexed(number, &data)
                            };
                            if connection.write_all(&bytes).is_err() {
                                attached = None;
                            }
                        }
                    }
                    Frame::Exit { status, .. } => {
                        engine.daemon.finish(session, &shares);
                        {
                            // The status is there before the client, seeing
                            // its stream end, asks for it.
                            let mut state = exec.state.lock().unwrap();
                            state.running = false;
                            state.exit_code = Some(status);
                            state.session = None;
                        }
                        if let Some(connection) = attached.take() {
                            let _ = connection.shutdown(std::net::Shutdown::Both);
                        }
                        // Docker keeps exec instances a while; one minute
                        // is enough for a client to read the status.
                        let engine = engine.clone();
                        let id = exec.id.clone();
                        thread::spawn(move || {
                            thread::sleep(Duration::from_secs(60));
                            engine.execs.lock().unwrap().remove(&id);
                        });
                        return;
                    }
                    _ => {}
                }
            }
        });
        Ok(())
    }

    fn create(&self, request: &Request, writer: &mut UnixStream) -> io::Result<()> {
        let config = match CreateConfig::parse(&request.body) {
            Ok(config) => config,
            Err(message) => return http::error(writer, 400, &message),
        };
        // A missing image is 404, so the client pulls it and asks again.
        match self.has_image(&config.image) {
            Ok(Some(_)) => {}
            Ok(None) => {
                return http::error(writer, 404, &format!("No such image: {}", config.image));
            }
            Err(message) => return http::error(writer, 500, &message),
        }
        let id = new_id();
        let name = match request.query.get("name") {
            Some(name) if !name.is_empty() => name.trim_start_matches('/').to_owned(),
            _ => format!("scbox_{}", &id[..12]),
        };
        let mut containers = self.containers.lock().unwrap();
        if containers.values().any(|container| container.name == name) {
            drop(containers);
            return http::error(
                writer,
                409,
                &format!("Conflict. The container name \"/{name}\" is already in use"),
            );
        }
        containers.insert(
            id.clone(),
            Arc::new(Container {
                id: id.clone(),
                name,
                created: now(),
                config,
                state: Mutex::new(State {
                    status: Status::Created,
                    exit_code: 0,
                    started: 0,
                    finished: 0,
                    session: None,
                    attached: None,
                    logs: Vec::new(),
                    log_bytes: 0,
                    removed: false,
                }),
                changed: Condvar::new(),
            }),
        );
        drop(containers);
        http::json(writer, 201, &json!({ "Id": id, "Warnings": [] }))
    }

    /// Hand the connection to the container as its streams.
    fn attach(
        &self,
        container: &Arc<Container>,
        request: &Request,
        mut connection: UnixStream,
        early: Vec<u8>,
    ) -> io::Result<()> {
        http::upgrade(&mut connection, container.config.tty)?;
        container.state.lock().unwrap().attached = Some(connection.try_clone()?);
        if !request.flag("stdin") {
            return Ok(());
        }
        // Input: from the connection to the session, once it runs.
        let container = container.clone();
        let daemon = self.daemon.clone();
        let mut input = connection;
        let send = move |frame: Frame| -> bool {
            let mut state = container.state.lock().unwrap();
            while state.session.is_none() && state.status != Status::Exited {
                state = container.changed.wait(state).unwrap();
            }
            match state.session {
                Some(session) if state.status == Status::Running => {
                    drop(state);
                    daemon.to_session(session, frame).is_ok()
                }
                _ => false,
            }
        };
        if !early.is_empty()
            && !send(Frame::Input {
                session: 0,
                data: early,
            })
        {
            return Ok(());
        }
        let mut buffer = vec![0u8; 16 * 1024];
        loop {
            match input.read(&mut buffer) {
                Ok(0) | Err(_) => break,
                Ok(count) => {
                    let frame = Frame::Input {
                        session: 0,
                        data: buffer[..count].to_vec(),
                    };
                    if !send(frame) {
                        return Ok(());
                    }
                }
            }
        }
        // The client half-closed: the command's input ends.
        send(Frame::InputEnd { session: 0 });
        Ok(())
    }

    fn start_container(
        self: &Arc<Self>,
        container: &Arc<Container>,
        writer: &mut UnixStream,
    ) -> io::Result<()> {
        if container.state.lock().unwrap().status == Status::Running {
            return http::respond(writer, 304, "text/plain", b"");
        }
        let session = self.daemon.next_session();
        let guest_name = &container.id[..12];
        let prepared = match self
            .daemon
            .prepare(container.config.run_command(guest_name), session)
        {
            Ok(prepared) => prepared,
            Err(message) => return http::error(writer, 500, &message),
        };
        let (argv, shares) = (prepared.argv, prepared.shares);
        // Ports are bound before the container starts, so one in use fails it.
        let ports = container.config.publishes().unwrap_or_default();
        let relay = if ports.is_empty() {
            None
        } else {
            match crate::ports::publish(&self.daemon, &ports, guest_name) {
                Ok(relay) => Some(relay),
                Err(message) => return http::error(writer, 500, &message),
            }
        };
        let window =
            container
                .config
                .tty
                .then(|| match container.config.host_config.console_size {
                    Some([rows, columns]) if rows > 0 && columns > 0 => {
                        WindowSize { rows, columns }
                    }
                    _ => WindowSize {
                        rows: 24,
                        columns: 80,
                    },
                });
        let frames = match self
            .daemon
            .open(session, argv, window, String::from("xterm"))
        {
            Ok(frames) => frames,
            Err(_) => return http::error(writer, 500, "the instance is stopping"),
        };
        {
            let mut state = container.state.lock().unwrap();
            state.status = Status::Running;
            state.started = now();
            state.session = Some(session);
            container.changed.notify_all();
        }
        // Without attached input, the command's input is empty.
        if !container.config.open_stdin {
            let _ = self.daemon.to_session(session, Frame::InputEnd { session });
        }
        let watched = container.clone();
        let engine = self.clone();
        let remove_on_exit = container.config.host_config.auto_remove;
        thread::spawn(move || {
            // The ports stay relayed while the container runs.
            let _relay = relay;
            while let Ok(frame) = frames.recv() {
                match frame {
                    Frame::Output { stream, data, .. } => {
                        let number = match stream {
                            Stream::Output => 1,
                            Stream::Error => 2,
                        };
                        let mut state = watched.state.lock().unwrap();
                        if state.log_bytes + data.len() <= LOG_LIMIT {
                            state.log_bytes += data.len();
                            state.logs.push((number, data.clone()));
                        }
                        if let Some(attached) = state.attached.as_mut() {
                            let bytes = if watched.config.tty {
                                data
                            } else {
                                api::multiplexed(number, &data)
                            };
                            if attached.write_all(&bytes).is_err() {
                                state.attached = None;
                            }
                        }
                    }
                    Frame::Exit { status, .. } => {
                        engine.daemon.finish(session, &shares);
                        let mut state = watched.state.lock().unwrap();
                        state.status = Status::Exited;
                        state.exit_code = status;
                        state.finished = now();
                        state.session = None;
                        if let Some(attached) = state.attached.take() {
                            let _ = attached.shutdown(std::net::Shutdown::Both);
                        }
                        if remove_on_exit {
                            state.removed = true;
                            engine.containers.lock().unwrap().remove(&watched.id);
                        }
                        watched.changed.notify_all();
                        return;
                    }
                    _ => {}
                }
            }
        });
        http::respond(writer, 204, "text/plain", b"")
    }

    fn signal(&self, container: &Container, number: u8) {
        if let Some(session) = container.state.lock().unwrap().session {
            let _ = self
                .daemon
                .to_session(session, Frame::Signal { session, number });
        }
    }

    fn stop_container(
        &self,
        container: &Arc<Container>,
        grace: u64,
        writer: &mut UnixStream,
    ) -> io::Result<()> {
        if container.state.lock().unwrap().status != Status::Running {
            return http::respond(writer, 304, "text/plain", b"");
        }
        self.signal(container, 15);
        let state = container.state.lock().unwrap();
        let (state, timeout) = container
            .changed
            .wait_timeout_while(state, Duration::from_secs(grace), |state| {
                state.status == Status::Running
            })
            .unwrap();
        drop(state);
        if timeout.timed_out() {
            self.signal(container, 9);
            let state = container.state.lock().unwrap();
            let _ = container
                .changed
                .wait_timeout_while(state, Duration::from_secs(10), |state| {
                    state.status == Status::Running
                });
        }
        http::respond(writer, 204, "text/plain", b"")
    }

    fn remove(
        &self,
        container: &Arc<Container>,
        force: bool,
        writer: &mut UnixStream,
    ) -> io::Result<()> {
        let running = container.state.lock().unwrap().status == Status::Running;
        if running && !force {
            return http::error(
                writer,
                409,
                &format!(
                    "cannot remove container \"/{}\": container is running: stop the container before removing or force remove",
                    container.name
                ),
            );
        }
        if running {
            self.signal(container, 9);
            let state = container.state.lock().unwrap();
            let _ = container
                .changed
                .wait_timeout_while(state, Duration::from_secs(10), |state| {
                    state.status == Status::Running
                });
        }
        self.containers.lock().unwrap().remove(&container.id);
        let mut state = container.state.lock().unwrap();
        state.removed = true;
        container.changed.notify_all();
        drop(state);
        http::respond(writer, 204, "text/plain", b"")
    }

    fn pull(&self, request: &Request, writer: &mut UnixStream) -> io::Result<()> {
        let Some(image) = request.query.get("fromImage") else {
            return http::error(writer, 400, "no image to pull");
        };
        let reference = match request.query.get("tag") {
            Some(tag) if !tag.is_empty() && !image.contains('@') => format!("{image}:{tag}"),
            _ => image.clone(),
        };
        let session = self.daemon.next_session();
        let argv = vec![String::from("scbox"), String::from("pull"), reference];
        let frames = match self.daemon.open(session, argv, None, String::new()) {
            Ok(frames) => frames,
            Err(_) => return http::error(writer, 500, "the instance is stopping"),
        };
        let _ = self.daemon.to_session(session, Frame::InputEnd { session });
        http::start_chunks(writer, 200, "application/json")?;
        let (mut pending, mut errors) = (Vec::new(), Vec::new());
        while let Ok(frame) = frames.recv() {
            match frame {
                Frame::Output {
                    stream: Stream::Output,
                    data,
                    ..
                } => {
                    pending.extend(data);
                    while let Some(newline) = pending.iter().position(|&byte| byte == b'\n') {
                        let line: Vec<u8> = pending.drain(..=newline).collect();
                        let line = String::from_utf8_lossy(&line);
                        let line = line.trim();
                        if !line.is_empty() {
                            let _ = http::chunk(writer, &api::pull_progress(line));
                        }
                    }
                }
                Frame::Output { data, .. } => errors.extend(data),
                Frame::Exit { status, .. } => {
                    self.daemon.finish(session, &[]);
                    if status != 0 {
                        let message = String::from_utf8_lossy(&errors);
                        let message = message.trim().trim_start_matches("scbox: ");
                        let _ = http::chunk(writer, &api::pull_error(message));
                    }
                    break;
                }
                _ => {}
            }
        }
        http::end_chunks(writer)
    }

    fn inspect_image(&self, name: &str, writer: &mut UnixStream) -> io::Result<()> {
        match self.has_image(name) {
            Ok(Some(image)) => {
                let reference = image["reference"].as_str().unwrap_or_default();
                http::json(
                    writer,
                    200,
                    &json!({
                        "Id": image["config"],
                        "RepoTags": [api::short_reference(reference)],
                        "RepoDigests": [],
                        "Created": image["created"],
                        "Size": image["size"],
                        "Os": "linux",
                        "Architecture": "arm64",
                        "Config": {},
                        "RootFS": { "Type": "layers", "Layers": [] },
                    }),
                )
            }
            Ok(None) => http::error(writer, 404, &format!("No such image: {name}")),
            Err(message) => http::error(writer, 500, &message),
        }
    }

    /// The guest's volumes, as the Docker API describes them.
    fn volumes(&self) -> Result<Vec<Value>, String> {
        let argv = ["scbox", "volume", "ls", "--format", "json"]
            .map(String::from)
            .to_vec();
        let (status, output, errors) = self.daemon.collect(argv)?;
        if status != 0 {
            return Err(String::from_utf8_lossy(&errors).trim().to_owned());
        }
        Ok(String::from_utf8_lossy(&output)
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .map(|line| volume_object(&line))
            .collect())
    }

    fn create_volume(&self, request: &Request, writer: &mut UnixStream) -> io::Result<()> {
        let body: Value = serde_json::from_slice(&request.body).unwrap_or_default();
        // An unnamed volume gets a random name, as docker's does.
        let name = match body["Name"].as_str() {
            Some(name) if !name.is_empty() => name.to_owned(),
            _ => new_id(),
        };
        let argv = ["scbox", "volume", "create", name.as_str()]
            .map(String::from)
            .to_vec();
        match self.daemon.collect(argv) {
            Ok((0, _, _)) => match self.volumes() {
                Ok(volumes) => match volumes.into_iter().find(|volume| volume["Name"] == *name) {
                    Some(volume) => http::json(writer, 201, &volume),
                    None => http::error(writer, 500, &format!("volume {name} was not created")),
                },
                Err(message) => http::error(writer, 500, &message),
            },
            Ok((_, _, errors)) => {
                let message = String::from_utf8_lossy(&errors);
                http::error(writer, 400, message.trim().trim_start_matches("scbox: "))
            }
            Err(message) => http::error(writer, 500, &message),
        }
    }

    fn remove_volume(&self, name: &str, writer: &mut UnixStream) -> io::Result<()> {
        let argv = ["scbox", "volume", "rm", name].map(String::from).to_vec();
        match self.daemon.collect(argv) {
            Ok((0, _, _)) => http::respond(writer, 204, "text/plain", b""),
            Ok((_, _, errors)) => {
                let message = String::from_utf8_lossy(&errors);
                let message = message
                    .lines()
                    .next()
                    .unwrap_or_default()
                    .trim_start_matches("scbox: ");
                let status = if message.contains("in use") { 409 } else { 404 };
                http::error(writer, status, message)
            }
            Err(message) => http::error(writer, 500, &message),
        }
    }

    fn remove_image(&self, name: &str, writer: &mut UnixStream) -> io::Result<()> {
        let argv = vec![
            String::from("scbox"),
            String::from("rmi"),
            api::full_reference(name),
        ];
        match self.daemon.collect(argv) {
            Ok((0, _, _)) => http::json(writer, 200, &json!([{ "Untagged": name }])),
            Ok((_, _, errors)) => {
                let message = String::from_utf8_lossy(&errors);
                http::error(writer, 404, message.trim().trim_start_matches("scbox: "))
            }
            Err(message) => http::error(writer, 500, &message),
        }
    }
}

fn no_volume(writer: &mut UnixStream, name: &str) -> io::Result<()> {
    http::error(writer, 404, &format!("get {name}: no such volume"))
}

/// A volume as the Docker API describes one, from a line of
/// `scbox volume ls --format json`.
fn volume_object(line: &Value) -> Value {
    json!({
        "Name": line["name"],
        "Driver": "local",
        "Mountpoint": line["mountpoint"],
        "Scope": "local",
        "Labels": {},
        "Options": {},
    })
}

fn no_exec(writer: &mut UnixStream, id: &str) -> io::Result<()> {
    http::error(writer, 404, &format!("No such exec instance: {id}"))
}

fn no_container(writer: &mut UnixStream, key: &str) -> io::Result<()> {
    http::error(writer, 404, &format!("No such container: {key}"))
}

/// A signal by name (`SIGTERM`, `TERM`) or number.
fn signal(name: &str) -> u8 {
    if let Ok(number) = name.parse() {
        return number;
    }
    match name.trim_start_matches("SIG") {
        "HUP" => 1,
        "INT" => 2,
        "QUIT" => 3,
        "KILL" => 9,
        "TERM" => 15,
        "CONT" => 18,
        "STOP" => 19,
        _ => 9,
    }
}

/// Answer `wait` when the container has exited.
fn wait(container: &Arc<Container>, writer: &mut UnixStream) -> io::Result<()> {
    http::start_chunks(writer, 200, "application/json")?;
    let state = container.state.lock().unwrap();
    let state = container
        .changed
        .wait_while(state, |state| {
            state.status != Status::Exited && !state.removed
        })
        .unwrap();
    let code = state.exit_code;
    drop(state);
    let mut body = serde_json::to_vec(&json!({ "StatusCode": code })).unwrap_or_default();
    body.push(b'\n');
    // A client that went away (as `docker run -d` does) is no matter.
    let _ = http::chunk(writer, &body);
    let _ = http::end_chunks(writer);
    Ok(())
}

/// The container's kept output, and with `follow` what it writes until it
/// exits.
fn logs(container: &Arc<Container>, request: &Request, writer: &mut UnixStream) -> io::Result<()> {
    let (stdout, stderr) = (request.flag("stdout"), request.flag("stderr"));
    let wanted = |stream: u8| (stream == 1 && stdout) || (stream == 2 && stderr);
    let content_type = if container.config.tty {
        "application/vnd.docker.raw-stream"
    } else {
        "application/vnd.docker.multiplexed-stream"
    };
    let frame = |stream: u8, data: &[u8]| {
        if container.config.tty {
            data.to_vec()
        } else {
            api::multiplexed(stream, data)
        }
    };
    http::start_chunks(writer, 200, content_type)?;
    let mut sent = 0;
    loop {
        let state = container.state.lock().unwrap();
        let entries: Vec<(u8, Vec<u8>)> = state.logs[sent..].to_vec();
        sent = state.logs.len();
        let ended = state.status != Status::Running;
        drop(state);
        for (stream, data) in entries {
            if wanted(stream) {
                http::chunk(writer, &frame(stream, &data))?;
            }
        }
        if !request.flag("follow") || ended {
            break;
        }
        let state = container.state.lock().unwrap();
        let _ = container
            .changed
            .wait_timeout_while(state, Duration::from_millis(200), |state| {
                state.logs.len() == sent && state.status == Status::Running
            });
    }
    http::end_chunks(writer)
}

fn version() -> Value {
    json!({
        "Version": env!("CARGO_PKG_VERSION"),
        "ApiVersion": http::API_VERSION,
        "MinAPIVersion": "1.24",
        "Os": "linux",
        "Arch": "arm64",
        "KernelVersion": "scarlet",
        "Components": [{ "Name": "scbox", "Version": env!("CARGO_PKG_VERSION") }],
    })
}
