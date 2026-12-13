//! scontainerd: an OCI container runtime built on Scarlet Environments.
//!
//! Clients (`scrun`) hand the daemon an OCI bundle: its `config.json` and
//! open handles to the bundle's root filesystem and bind-mount sources, so the
//! bundle can live anywhere the client can read. For each container the daemon
//! builds a View rooted at that root filesystem, places it in a new Environment
//! as the Linux root, gives the Environment the bundle's user identity (with no
//! authority) and, if asked, a network of its own, and starts the bundle's
//! process when told to.
//!
//! A configuration the runtime cannot honour is refused rather than run with
//! less isolation than it asks for.
//!
//! stemd starts the daemon through an administrator grant that hands it a
//! writable View as handle 3: building Views needs one.

use scarlet_containers::oci::{self, MountStep, Plan, plan};
use scarlet_containers::protocol::{
    self, ContainerState, Creation, Execution, MAX_LAYERS, MAX_REQUEST_BYTES, PORTS_ANNOTATION,
    Reply, Request, SOCKET_PATH,
};
use scarlet_containers::terminal::{Pty, TERMINAL_RECORD};

#[path = "scontainerd/ports.rs"]
mod ports;
use scarlet_os::{
    Handle,
    environment::{
        Environment, FilePublication, HandleMapping, SpawnOptions, SpawnPlacement, VfsView,
    },
    network::{self, Ipv4Address, NetworkForwardingConfigureV1},
    process::waitpid,
    socket::Socket,
};
use scarlet_sys::{Syscall, syscall2};
use std::{
    collections::{BTreeMap, HashMap},
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, AtomicU32, Ordering},
    },
};

/// Handle slot of the builder View in the daemon's grant.
const BUILDER_HANDLE: i32 = 3;

#[cfg(target_arch = "aarch64")]
const LINUX_ABI: &str = "linux-aarch64";
#[cfg(not(target_arch = "aarch64"))]
const LINUX_ABI: &str = "linux-riscv64";

/// Container links use 10.88.<slot>.0/24: the host end is .1, the container .2.
const SUBNET_SLOTS: usize = 254;

/// The options of a container's writable layer.
const WRITABLE_LAYER_OPTIONS: &str = "size=2G";
const SIGKILL: i32 = 9;

/// Devices every container gets in `/dev`. The second field is the access
/// to publish: 1 read, 3 read and write.
const DEFAULT_DEVICES: [(&str, u32); 5] = [
    ("null", 3),
    ("zero", 3),
    ("full", 3),
    ("random", 1),
    ("urandom", 1),
];

// ---------------------------------------------------------------------------
// Networks

/// A container's link to the host, torn down when dropped.
struct NetworkLease {
    slots: Arc<Mutex<[bool; SUBNET_SLOTS]>>,
    slot: usize,
    link: String,
    masquerade: Option<NetworkForwardingConfigureV1>,
}

impl Drop for NetworkLease {
    fn drop(&mut self) {
        if let Some(rule) = self.masquerade.take() {
            let _ = network::configure_forwarding(&NetworkForwardingConfigureV1 {
                operation: scarlet_abi::network::FORWARDING_CONFIGURE_MASQUERADE_REMOVE,
                ..rule
            });
        }
        // The host end leaves with the container's network; until then it
        // must not keep routing the subnet the next container gets.
        let _ = network::clear_interface_ipv4(&self.link);
        self.slots.lock().unwrap()[self.slot] = false;
    }
}

/// The state annotation that gives a container's address.
const ADDRESS_ANNOTATION: &str = "org.scarlet.address";

fn subnet_address(slot: usize, host: u8) -> Ipv4Address {
    Ipv4Address::new(10, 88, slot as u8 + 1, host)
}

fn netmask() -> Ipv4Address {
    Ipv4Address::new(255, 255, 255, 0)
}

/// The interface the host reaches other networks through, if any.
fn uplink(except: &str) -> Option<String> {
    network::list_interface_configs()
        .ok()?
        .into_iter()
        .filter(|config| config.ip_set != 0 && config.is_default != 0)
        .filter_map(|config| config.interface_name().map(str::to_owned))
        .find(|name| name != except && name != "lo")
}

// ---------------------------------------------------------------------------
// Containers

/// Everything needed to start a created container's process.
struct Prepared {
    environment: Environment,
    view: VfsView,
    executable: Handle,
    plan: Plan,
    streams: [Handle; 3],
}

/// What a running container keeps for processes `Exec` runs in it.
struct Started {
    environment: Environment,
    view: VfsView,
    env: Vec<String>,
    cwd: String,
    /// Those processes, by name.
    execs: HashMap<String, i32>,
}

enum Status {
    Created(Box<Prepared>),
    Running(i32),
    Stopped(i32),
}

struct Container {
    bundle: String,
    annotations: BTreeMap<String, String>,
    status: Status,
    /// Kept until the container stops.
    lease: Option<NetworkLease>,
    started: Option<Started>,
    /// Its published ports, relayed until the container stops.
    ports: Option<ports::Relay>,
}

impl Container {
    fn state(&self, id: &str) -> ContainerState {
        let (status, pid) = match &self.status {
            Status::Created(_) => ("created", None),
            Status::Running(pid) => ("running", Some(*pid)),
            Status::Stopped(_) => ("stopped", None),
        };
        let mut annotations = self.annotations.clone();
        // Where the container can be reached in this instance's network.
        if let Some(relay) = &self.ports {
            annotations.insert(String::from(PORTS_ANNOTATION), relay.describe());
        }
        if let Some(lease) = &self.lease {
            let address = subnet_address(lease.slot, 2).0;
            annotations.insert(
                String::from(ADDRESS_ANNOTATION),
                format!(
                    "{}.{}.{}.{}",
                    address[0], address[1], address[2], address[3]
                ),
            );
        }
        ContainerState {
            oci_version: String::from(oci::OCI_VERSION),
            id: id.to_owned(),
            status: status.to_owned(),
            pid,
            bundle: self.bundle.clone(),
            annotations,
        }
    }
}

struct Daemon {
    builder: VfsView,
    /// Default devices, opened from the daemon's own View.
    devices: Vec<(&'static str, u32, Handle)>,
    slots: Arc<Mutex<[bool; SUBNET_SLOTS]>>,
    next_link: AtomicU32,
    containers: Mutex<HashMap<String, Container>>,
    /// Signalled whenever a container stops.
    stopped: Condvar,
}

/// Where a mount step mounts, if it makes a mount of its own.
fn destination(step: &MountStep) -> Option<&str> {
    match step {
        MountStep::Tmpfs { destination, .. }
        | MountStep::Devpts { destination, .. }
        | MountStep::Bind { destination, .. } => Some(destination),
        MountStep::DeviceDirectory | MountStep::Synthesized => None,
    }
}

/// Create `path` and its missing parents in `view`.
fn create_directories(view: &VfsView, path: &str) {
    let mut prefix = String::new();
    for part in path.split('/').skip(1) {
        prefix.push('/');
        prefix.push_str(part);
        let _ = view.create_directory(&prefix);
    }
}

impl Daemon {
    fn connect_network(
        &self,
        environment: &Environment,
        nat: bool,
    ) -> Result<Option<NetworkLease>, String> {
        environment
            .isolate_network()
            .map_err(|_| "cannot give the container a network")?;
        if !nat {
            return Ok(None);
        }
        let slot = {
            let mut slots = self.slots.lock().unwrap();
            let slot = slots
                .iter()
                .position(|used| !used)
                .ok_or("no container subnet is free")?;
            slots[slot] = true;
            slot
        };
        let mut lease = NetworkLease {
            slots: Arc::clone(&self.slots),
            slot,
            link: format!("sc{}", self.next_link.fetch_add(1, Ordering::Relaxed)),
            masquerade: None,
        };
        environment
            .create_veth(&lease.link, "eth0")
            .map_err(|_| "cannot link the container network")?;
        network::configure_interface_ipv4(
            &lease.link,
            subnet_address(slot, 1),
            netmask(),
            None,
            0,
            false,
        )
        .map_err(|_| "cannot configure the host end of the link")?;
        environment
            .configure_ipv4(
                "eth0",
                subnet_address(slot, 2),
                netmask(),
                Some(subnet_address(slot, 1)),
            )
            .map_err(|_| "cannot configure the container end of the link")?;

        // Without an uplink the container still reaches the host.
        if let Some(uplink) = uplink(&lease.link) {
            let mut interface = [0u8; 32];
            let name = uplink.as_bytes();
            if name.len() < interface.len() {
                interface[..name.len()].copy_from_slice(name);
                let rule = NetworkForwardingConfigureV1 {
                    version: scarlet_abi::network::FORWARDING_CONFIGURE_VERSION_V1,
                    operation: scarlet_abi::network::FORWARDING_CONFIGURE_MASQUERADE_ADD,
                    source: subnet_address(slot, 0).0,
                    prefix_len: 24,
                    interface,
                    ..Default::default()
                };
                network::configure_forwarding(&NetworkForwardingConfigureV1 {
                    version: scarlet_abi::network::FORWARDING_CONFIGURE_VERSION_V1,
                    operation: scarlet_abi::network::FORWARDING_CONFIGURE_ENABLE,
                    ..Default::default()
                })
                .map_err(|_| "cannot enable forwarding")?;
                network::configure_forwarding(&rule)
                    .map_err(|_| "cannot masquerade the container network")?;
                lease.masquerade = Some(rule);
            }
        }
        Ok(Some(lease))
    }

    /// The container's `/dev`: the default devices, and a directory for each
    /// mount the configuration makes directly beneath it.
    fn publish_devices(&self, view: &VfsView, plan: &Plan) -> Result<(), String> {
        let mut directories: Vec<&str> = Vec::new();
        for destination in plan.mounts.iter().filter_map(destination) {
            if let Some(rest) = destination.strip_prefix("/dev/") {
                let name = rest.split('/').next().unwrap_or(rest);
                if DEFAULT_DEVICES.iter().any(|(device, _)| *device == name) {
                    return Err(format!("{destination} would hide a default device"));
                }
                if !directories.contains(&name) {
                    directories.push(name);
                }
            }
        }
        let mut entries: Vec<FilePublication<'_>> = self
            .devices
            .iter()
            .map(|(name, access, handle)| FilePublication {
                name,
                file: Some(handle),
                access: *access,
            })
            .collect();
        entries.extend(directories.iter().map(|name| FilePublication {
            name,
            file: None,
            access: 0,
        }));
        create_directories(view, "/dev");
        view.publish_files("/dev", &entries)
            .map_err(|_| String::from("cannot provide /dev"))
    }

    fn build_view(
        &self,
        plan: &Plan,
        rootfs: &Handle,
        binds: &[Handle],
    ) -> Result<VfsView, String> {
        let unreadable = |_| String::from("the root filesystem is not a readable directory");
        if plan.readonly_root {
            // Mount points must exist before the root becomes read-only, as
            // runc makes them. Those beneath another mount are made in it.
            let writable = self
                .builder
                .rooted_at_directory(rootfs, 0)
                .map_err(unreadable)?;
            create_directories(&writable, "/dev");
            for (index, step) in plan.mounts.iter().enumerate() {
                let Some(target) = destination(step) else {
                    continue;
                };
                let covered = plan.mounts[..index]
                    .iter()
                    .filter_map(destination)
                    .chain(["/dev"])
                    .any(|outer| target.starts_with(&format!("{outer}/")));
                if !covered {
                    create_directories(&writable, target);
                }
            }
        }
        let restrictions = if plan.readonly_root {
            oci::READ_ONLY
        } else {
            0
        };
        let view = self
            .builder
            .rooted_at_directory(rootfs, restrictions)
            .map_err(unreadable)?;
        self.publish_devices(&view, plan)?;
        for step in &plan.mounts {
            match step {
                MountStep::DeviceDirectory | MountStep::Synthesized => {}
                MountStep::Tmpfs {
                    destination,
                    options,
                    restrictions,
                } => {
                    create_directories(&view, destination);
                    view.mount_restricted(destination, "tmpfs", options, *restrictions)
                        .map_err(|_| format!("cannot mount tmpfs on {destination}"))?;
                }
                MountStep::Devpts {
                    destination,
                    restrictions,
                } => {
                    create_directories(&view, destination);
                    view.mount_restricted(destination, "devpts", "", *restrictions)
                        .map_err(|_| format!("cannot mount devpts on {destination}"))?;
                }
                MountStep::Bind {
                    destination,
                    source,
                    recursive,
                    restrictions,
                } => {
                    let source = self
                        .builder
                        .rooted_at_directory(&binds[*source], 0)
                        .map_err(|_| format!("the source of {destination} is not a directory"))?;
                    create_directories(&view, destination);
                    view.bind_restricted(destination, &source, "/", *restrictions, *recursive)
                        .map_err(|_| format!("cannot bind {destination}"))?;
                }
            }
        }
        for path in &plan.readonly_paths {
            // As runc does, a path the container does not have is skipped.
            if view.open(path, 0).is_err() {
                continue;
            }
            view.bind_restricted(path, &view, path, oci::READ_ONLY, true)
                .map_err(|_| format!("cannot make {path} read-only (only directories can be)"))?;
        }
        Ok(view)
    }

    /// A directory handle of a root stacked from `layers`, topmost first, over
    /// an empty writable layer in memory of the container's own.
    fn layered_root(&self, layers: &[Handle]) -> Result<Handle, String> {
        // Overlay renames need a tmpfs upper. Its default limit (64 MiB) is
        // too small to install a toolchain; memory is used only as written.
        let upper = VfsView::create("tmpfs", WRITABLE_LAYER_OPTIONS)
            .map_err(|_| "cannot make the container's writable layer")?;
        let lowers: Vec<&Handle> = layers.iter().collect();
        let root = self
            .builder
            .overlay_directories(Some((&upper, "/")), &lowers)
            .map_err(|_| "cannot stack the image layers")?;
        root.open("/", 0)
            .map_err(|_| String::from("cannot open the stacked root"))
    }

    /// Prepare a container. With a terminal, its streams are a new
    /// pseudo-terminal of its own devpts, whose master is returned.
    fn create(
        &self,
        creation: &Creation,
        streams: [Handle; 3],
        rootfs: Vec<Handle>,
        binds: Vec<Handle>,
    ) -> Result<Option<Handle>, String> {
        if !protocol::is_container_id(&creation.id) {
            return Err(String::from("invalid container ID"));
        }
        if self.containers.lock().unwrap().contains_key(&creation.id) {
            return Err(format!("container {} already exists", creation.id));
        }
        let spec: oci::Spec = serde_json::from_str(&creation.config)
            .map_err(|error| format!("config.json: {error}"))?;
        let plan = plan(&spec)?;
        if binds.len() != plan.binds {
            return Err(String::from(
                "bind mount sources do not match the configuration",
            ));
        }
        let rootfs = if creation.layers == 0 {
            rootfs.into_iter().next().ok_or("no root filesystem")?
        } else {
            self.layered_root(&rootfs)?
        };
        let view = self.build_view(&plan, &rootfs, &binds)?;
        let (streams, master) = if plan.terminal {
            let pty = Pty::open_in(&view)
                .map_err(|error| format!("the container's terminal: {error}"))?;
            (pty.streams()?, Some(pty.master))
        } else {
            (streams, None)
        };
        if !creation.publish.is_empty() && !plan.own_network {
            return Err(String::from(
                "publishing ports needs the container's own network",
            ));
        }
        let environment = Environment::create().map_err(|_| "cannot create Environment")?;
        environment
            .set_root(LINUX_ABI, &view)
            .map_err(|_| "cannot set the Linux root")?;
        environment
            .set_identity(plan.uid, plan.gid, &plan.groups)
            .map_err(|_| "cannot set the process identity")?;
        // As docker's default capabilities let a container's root: change
        // files' owners, become another user or group, and pass permission
        // checks, all within the container's own view. Images such as nginx
        // chown their directories and switch their workers to a user.
        if plan.uid == 0 {
            use scarlet_abi::shield::authority::{
                CHANGE_GROUPS, CHANGE_PRINCIPAL, MANAGE_OWNERS, OVERRIDE_DAC,
            };
            environment
                .set_authority(CHANGE_PRINCIPAL | CHANGE_GROUPS | MANAGE_OWNERS | OVERRIDE_DAC)
                .map_err(|_| "cannot give the container's root its authority")?;
        }
        let lease = if plan.own_network {
            self.connect_network(&environment, plan.nat)?
        } else {
            None
        };
        environment
            .seal()
            .map_err(|_| "cannot seal the Environment")?;
        // Bound now, so a port in use fails the container before it starts.
        let ports = match (&lease, creation.publish.is_empty()) {
            (_, true) => None,
            (Some(lease), false) => Some(ports::publish(
                &creation.publish,
                subnet_address(lease.slot, 2),
            )?),
            (None, false) => {
                return Err(String::from(
                    "publishing ports needs the container's own network",
                ));
            }
        };
        let mut plan = plan;
        let (path, mut executable) = oci::executable_candidates(&plan)
            .into_iter()
            .find_map(|path| view.open(&path, 0).ok().map(|handle| (path, handle)))
            .ok_or_else(|| format!("{}: not found in the root filesystem", plan.args[0]))?;
        // Starting from a handle, the kernel does not look for `#!` as it
        // does when a script is executed by path: run the interpreter.
        let mut header = [0u8; 256];
        let read = executable
            .as_stream()
            .ok()
            .and_then(|stream| stream.read(&mut header).ok())
            .unwrap_or(0);
        if let Some(command) = oci::script_command(&header[..read], &path, &plan.args) {
            let command = command?;
            executable = view
                .open(&command[0], 0)
                .map_err(|_| format!("{}: interpreter {} not found", path, command[0]))?;
            plan.args = command;
        }
        let container = Container {
            bundle: creation.bundle.clone(),
            annotations: plan.annotations.clone(),
            status: Status::Created(Box::new(Prepared {
                environment,
                view,
                executable,
                plan,
                streams,
            })),
            lease,
            started: None,
            ports,
        };
        let mut containers = self.containers.lock().unwrap();
        if containers.contains_key(&creation.id) {
            return Err(format!("container {} already exists", creation.id));
        }
        containers.insert(creation.id.clone(), container);
        Ok(master)
    }

    fn start(self: &Arc<Self>, id: &str) -> Result<i32, String> {
        let mut containers = self.containers.lock().unwrap();
        let container = containers
            .get_mut(id)
            .ok_or_else(|| format!("no container named {id}"))?;
        if !matches!(container.status, Status::Created(_)) {
            return Err(format!("container {id} is not created"));
        }
        let Status::Created(prepared) =
            std::mem::replace(&mut container.status, Status::Stopped(-1))
        else {
            unreachable!()
        };
        let Prepared {
            environment,
            view,
            executable,
            plan,
            streams,
        } = *prepared;
        let handles: Vec<_> = streams
            .iter()
            .zip(0..)
            .map(|(source, target)| HandleMapping { source, target })
            .collect();
        let args: Vec<_> = plan.args.iter().map(String::as_str).collect();
        let env: Vec<_> = plan.env.iter().map(String::as_str).collect();
        let spawned = environment.spawn_with_options(
            &executable,
            &args,
            &env,
            &plan.cwd,
            &handles,
            SpawnOptions {
                abi: Some(LINUX_ABI),
                // A terminal sent as the streams becomes the session's.
                placement: if plan.terminal {
                    SpawnPlacement::NewSessionWithTerminal(0)
                } else {
                    SpawnPlacement::NewSession
                },
            },
        );
        let pid = match spawned {
            Ok(pid) => pid as i32,
            Err(_) => {
                // A container that could not start is stopped.
                container.lease = None;
                return Err(format!("cannot start {}", plan.args[0]));
            }
        };
        container.status = Status::Running(pid);
        container.started = Some(Started {
            environment,
            view,
            env: plan.env.clone(),
            cwd: plan.cwd.clone(),
            execs: HashMap::new(),
        });
        drop(containers);

        let daemon = Arc::clone(self);
        let id = id.to_owned();
        std::thread::spawn(move || {
            let (_, status) = waitpid(pid, 0);
            let mut containers = daemon.containers.lock().unwrap();
            if let Some(container) = containers.get_mut(&id) {
                container.status = Status::Stopped(status);
                container.lease = None;
                // Its relay stops on its own; nothing waits under this lock.
                container.ports = None;
                // As docker's do, processes run in it end with the container.
                if let Some(started) = container.started.take() {
                    for pid in started.execs.into_values() {
                        let _ = kill_group(pid, SIGKILL);
                    }
                }
            }
            daemon.stopped.notify_all();
        });
        Ok(pid)
    }

    fn kill(&self, id: &str, signal: i32, group: bool, exec: Option<&str>) -> Result<(), String> {
        let containers = self.containers.lock().unwrap();
        let container = containers
            .get(id)
            .ok_or_else(|| format!("no container named {id}"))?;
        let Status::Running(pid) = container.status else {
            return Err(format!("container {id} is not running"));
        };
        let pid = match exec {
            Some(exec) => *container
                .started
                .as_ref()
                .and_then(|started| started.execs.get(exec))
                .ok_or_else(|| format!("no process {exec} in container {id}"))?,
            None => pid,
        };
        if !(1..=64).contains(&signal) {
            return Err(format!("invalid signal {signal}"));
        }
        // The container's process leads its own session and process group.
        if group {
            return kill_group(pid, signal).map_err(|_| format!("cannot signal container {id}"));
        }
        // SAFETY: scalar PID and signal; no pointers.
        let result = unsafe { syscall2(Syscall::Kill, pid as usize, signal as usize) };
        if result == usize::MAX {
            return Err(format!("cannot signal container {id}"));
        }
        Ok(())
    }

    /// Wait until container `id` is no longer running; return its status.
    fn wait(&self, id: &str) -> Option<i32> {
        let mut containers = self.containers.lock().unwrap();
        loop {
            match &containers.get(id)?.status {
                Status::Stopped(status) => return Some(*status),
                Status::Created(_) => return None,
                Status::Running(_) => containers = self.stopped.wait(containers).unwrap(),
            }
        }
    }

    fn delete(&self, id: &str, force: bool) -> Result<(), String> {
        let running = {
            let containers = self.containers.lock().unwrap();
            let container = containers
                .get(id)
                .ok_or_else(|| format!("no container named {id}"))?;
            matches!(container.status, Status::Running(_))
        };
        if running {
            if !force {
                return Err(format!("container {id} is running"));
            }
            let _ = self.kill(id, SIGKILL, true, None);
            self.wait(id);
        }
        self.containers.lock().unwrap().remove(id);
        Ok(())
    }

    fn state(&self, id: &str) -> Result<ContainerState, String> {
        let containers = self.containers.lock().unwrap();
        let container = containers
            .get(id)
            .ok_or_else(|| format!("no container named {id}"))?;
        Ok(container.state(id))
    }

    fn list(&self) -> Vec<ContainerState> {
        let containers = self.containers.lock().unwrap();
        let mut states: Vec<_> = containers
            .iter()
            .map(|(id, container)| container.state(id))
            .collect();
        states.sort_by(|a, b| a.id.cmp(&b.id));
        states
    }

    /// Create, start and wait for a container, then delete it. A client
    /// that goes away takes its container with it.
    fn run(
        self: &Arc<Self>,
        creation: &Creation,
        streams: [Handle; 3],
        rootfs: Vec<Handle>,
        binds: Vec<Handle>,
        connection: &Arc<Socket>,
        terminal_sent: &mut bool,
    ) -> Result<i32, String> {
        let master = self.create(creation, streams, rootfs, binds)?;
        if let Err(error) = self.start(&creation.id) {
            let _ = self.delete(&creation.id, true);
            return Err(error);
        }
        if let Some(master) = master {
            send_terminal(connection, &master, true);
            *terminal_sent = true;
        }
        let finished = Arc::new(AtomicBool::new(false));
        {
            let connection = Arc::clone(connection);
            let finished = Arc::clone(&finished);
            let daemon = Arc::clone(self);
            let id = creation.id.clone();
            std::thread::spawn(move || {
                let mut byte = [0u8; 1];
                while let Ok(stream) = connection.as_stream() {
                    match stream.read(&mut byte) {
                        Ok(0) | Err(_) => break,
                        Ok(_) => {}
                    }
                }
                if !finished.load(Ordering::Acquire) {
                    let _ = daemon.kill(&id, SIGKILL, true, None);
                }
            });
        }
        let status = self.wait(&creation.id);
        finished.store(true, Ordering::Release);
        let _ = self.delete(&creation.id, true);
        status.ok_or_else(|| String::from("lost the container process"))
    }

    /// Run a process in a running container and wait for it. A client that
    /// goes away takes the process with it.
    fn exec(
        &self,
        execution: &Execution,
        streams: [Handle; 3],
        connection: &Arc<Socket>,
        terminal_sent: &mut bool,
    ) -> Result<i32, String> {
        let id = &execution.id;
        if execution.args.is_empty() {
            return Err(String::from("no command to run"));
        }
        let mut containers = self.containers.lock().unwrap();
        let started = containers
            .get_mut(id)
            .filter(|container| matches!(container.status, Status::Running(_)))
            .and_then(|container| container.started.as_mut())
            .ok_or_else(|| format!("container {id} is not running"))?;
        if started.execs.contains_key(&execution.exec) {
            return Err(format!("process {} already runs in {id}", execution.exec));
        }
        // The container's variables, each set again replaced.
        let mut env: Vec<String> = started
            .env
            .iter()
            .filter(|entry| {
                let name = entry.split('=').next().unwrap_or_default();
                !execution
                    .env
                    .iter()
                    .any(|set| set.split('=').next() == Some(name))
            })
            .cloned()
            .collect();
        env.extend(execution.env.iter().cloned());
        let cwd = execution.cwd.clone().unwrap_or_else(|| started.cwd.clone());
        let mut args = execution.args.clone();
        let (path, mut executable) = oci::program_candidates(&args[0], &env, &cwd)
            .into_iter()
            .find_map(|path| {
                started
                    .view
                    .open(&path, 0)
                    .ok()
                    .map(|handle| (path, handle))
            })
            .ok_or_else(|| format!("{}: not found in the container", args[0]))?;
        let mut header = [0u8; 256];
        let read = executable
            .as_stream()
            .ok()
            .and_then(|stream| stream.read(&mut header).ok())
            .unwrap_or(0);
        if let Some(command) = oci::script_command(&header[..read], &path, &args) {
            let command = command?;
            executable = started
                .view
                .open(&command[0], 0)
                .map_err(|_| format!("{}: interpreter {} not found", path, command[0]))?;
            args = command;
        }
        let (streams, master) = if execution.terminal {
            let pty = Pty::open_in(&started.view)
                .map_err(|error| format!("the process's terminal: {error}"))?;
            (pty.streams()?, Some(pty.master))
        } else {
            (streams, None)
        };
        let handles: Vec<_> = streams
            .iter()
            .zip(0..)
            .map(|(source, target)| HandleMapping { source, target })
            .collect();
        let arg_refs: Vec<_> = args.iter().map(String::as_str).collect();
        let env_refs: Vec<_> = env.iter().map(String::as_str).collect();
        let pid = started
            .environment
            .spawn_with_options(
                &executable,
                &arg_refs,
                &env_refs,
                &cwd,
                &handles,
                SpawnOptions {
                    abi: Some(LINUX_ABI),
                    placement: if execution.terminal {
                        SpawnPlacement::NewSessionWithTerminal(0)
                    } else {
                        SpawnPlacement::NewSession
                    },
                },
            )
            .map_err(|_| format!("cannot start {}", args[0]))? as i32;
        started.execs.insert(execution.exec.clone(), pid);
        drop(containers);
        drop(streams);
        if let Some(master) = master {
            send_terminal(connection, &master, true);
            *terminal_sent = true;
        }

        let finished = Arc::new(AtomicBool::new(false));
        {
            let connection = Arc::clone(connection);
            let finished = Arc::clone(&finished);
            std::thread::spawn(move || {
                let mut byte = [0u8; 1];
                while let Ok(stream) = connection.as_stream() {
                    match stream.read(&mut byte) {
                        Ok(0) | Err(_) => break,
                        Ok(_) => {}
                    }
                }
                if !finished.load(Ordering::Acquire) {
                    let _ = kill_group(pid, SIGKILL);
                }
            });
        }
        let (_, status) = waitpid(pid, 0);
        finished.store(true, Ordering::Release);
        if let Some(started) = self
            .containers
            .lock()
            .unwrap()
            .get_mut(id)
            .and_then(|container| container.started.as_mut())
        {
            started.execs.remove(&execution.exec);
        }
        Ok(status)
    }

    /// A request with a terminal that failed still gets its first record,
    /// for the client waiting on it, with a handle of no use.
    fn refuse_terminal(&self, connection: &Socket) {
        if let Ok(null) = self.builder.open("/dev/null", 2) {
            send_terminal(connection, &null, false);
        }
    }

    fn serve(self: &Arc<Self>, connection: Socket) {
        let connection = Arc::new(connection);
        let reply = self.handle(&connection).unwrap_or_else(Reply::Error);
        if let Ok(mut line) = serde_json::to_vec(&reply) {
            line.push(b'\n');
            if let Ok(stream) = connection.as_stream() {
                let _ = stream.write_all(&line);
            }
        }
    }

    fn handle(self: &Arc<Self>, connection: &Arc<Socket>) -> Result<Reply, String> {
        let mut buffer = vec![0u8; MAX_REQUEST_BYTES];
        let (first, length) = connection
            .recv_handle_and_data(&mut buffer)
            .map_err(|_| "malformed request")?;
        let request: Request =
            serde_json::from_slice(&buffer[..length]).map_err(|_| "malformed request")?;
        match request {
            Request::Create(creation) => {
                let (streams, rootfs, binds) = receive_handles(connection, first, &creation)?;
                if has_terminal(&creation) {
                    return Err(String::from(
                        "a container with a terminal runs in the foreground only",
                    ));
                }
                self.create(&creation, streams, rootfs, binds)?;
                Ok(Reply::Done)
            }
            Request::Run(creation) => {
                let terminal = has_terminal(&creation);
                let (streams, rootfs, binds) = receive_handles(connection, first, &creation)?;
                let mut sent = false;
                let result = self.run(&creation, streams, rootfs, binds, connection, &mut sent);
                if terminal && !sent {
                    self.refuse_terminal(connection);
                }
                result.map(Reply::Exited)
            }
            Request::Start { id } => self.start(&id).map(|_| Reply::Done),
            Request::State { id } => self.state(&id).map(Reply::State),
            Request::Kill {
                id,
                signal,
                group,
                exec,
            } => self
                .kill(&id, signal, group, exec.as_deref())
                .map(|_| Reply::Done),
            Request::Exec(execution) => {
                let stdout = connection
                    .recv_handle()
                    .map_err(|_| "missing stdout handle")?;
                let stderr = connection
                    .recv_handle()
                    .map_err(|_| "missing stderr handle")?;
                let mut sent = false;
                let result = self.exec(
                    &execution,
                    [inheritable(first), inheritable(stdout), inheritable(stderr)],
                    connection,
                    &mut sent,
                );
                if execution.terminal && !sent {
                    self.refuse_terminal(connection);
                }
                result.map(Reply::Exited)
            }
            Request::Delete { id, force } => self.delete(&id, force).map(|_| Reply::Done),
            Request::List => Ok(Reply::List(self.list())),
        }
    }
}

/// Let a process's standard stream survive its execs. A handle mapped into
/// a process keeps close-on-exec, which an opened handle (such as the
/// /dev/null a detached container gets) has; its children would then start
/// without the stream.
fn inheritable(handle: Handle) -> Handle {
    // SAFETY: scalar handle and flag; no pointers.
    unsafe {
        syscall2(
            Syscall::HandleSetDescriptorFlags,
            handle.as_raw() as usize,
            0,
        )
    };
    handle
}

/// Whether a creation gives its process a terminal.
fn has_terminal(creation: &Creation) -> bool {
    serde_json::from_str::<oci::Spec>(&creation.config)
        .ok()
        .and_then(|spec| spec.process)
        .is_some_and(|process| process.terminal)
}

/// The first record of a request with a terminal: its master, or with
/// `made` false, a stand-in for a terminal that was not made.
fn send_terminal(connection: &Socket, handle: &Handle, made: bool) {
    let word: &[u8] = if made { TERMINAL_RECORD } else { b"error" };
    let _ = connection.send_handle_and_data(handle, word);
}

/// Send `signal` to the process group `pid` leads.
fn kill_group(pid: i32, signal: i32) -> Result<(), ()> {
    use scarlet_os::ipc::{ProcessControl, send_process_control_to_group};
    let control = match signal {
        1 => ProcessControl::Hangup,
        2 => ProcessControl::Interrupt,
        3 => ProcessControl::Quit,
        9 => ProcessControl::Kill,
        15 => ProcessControl::Terminate,
        18 => ProcessControl::Continue,
        19 => ProcessControl::Stop,
        _ => return Err(()),
    };
    send_process_control_to_group(Some(pid as u32), control).map_err(|_| ())
}

/// Receive the handles after a creation request: stdout, stderr, the root
/// filesystem (or its layers) and one per bind mount. `stdin` came with the
/// request.
fn receive_handles(
    connection: &Socket,
    stdin: Handle,
    creation: &Creation,
) -> Result<([Handle; 3], Vec<Handle>, Vec<Handle>), String> {
    if creation.layers > MAX_LAYERS {
        return Err(format!("a root of more than {MAX_LAYERS} layers"));
    }
    let spec: oci::Spec =
        serde_json::from_str(&creation.config).map_err(|error| format!("config.json: {error}"))?;
    let binds = spec.mounts.iter().filter(|mount| mount.is_bind()).count();
    let next = |what: &str| {
        connection
            .recv_handle()
            .map_err(|_| format!("missing {what} handle"))
    };
    let stdout = next("stdout")?;
    let stderr = next("stderr")?;
    let rootfs = (0..creation.layers.max(1))
        .map(|_| next("root filesystem"))
        .collect::<Result<_, _>>()?;
    let binds = (0..binds)
        .map(|_| next("bind mount source"))
        .collect::<Result<_, _>>()?;
    Ok((
        [inheritable(stdin), inheritable(stdout), inheritable(stderr)],
        rootfs,
        binds,
    ))
}

fn listen() -> Result<Socket, &'static str> {
    let _ = std::fs::remove_file(SOCKET_PATH);
    let server = Socket::new().map_err(|_| "cannot create the socket")?;
    server
        .bind(SOCKET_PATH)
        .map_err(|_| "cannot bind the socket")?;
    // Starting a container needs the daemon's authority: only its owner
    // may connect.
    let node = VfsView::current()
        .and_then(|view| view.open(SOCKET_PATH, 0))
        .map_err(|_| "cannot open the socket")?;
    // SAFETY: the handle is live for the call, and the mode is a scalar.
    if unsafe { syscall2(Syscall::FileSetMode, node.as_raw() as usize, 0o600) } != 0 {
        return Err("cannot restrict the socket");
    }
    server.listen(8).map_err(|_| "cannot listen")?;
    Ok(server)
}

fn start() -> Result<(), String> {
    // SAFETY: the grant maps the builder View to this slot and nothing else
    // owns it.
    let builder = unsafe { Handle::from_raw(BUILDER_HANDLE) }
        .and_then(VfsView::from_handle)
        .map_err(|_| "no builder View at handle 3")?;
    let host = VfsView::current().map_err(|_| "no current View")?;
    let mut devices = Vec::new();
    for (name, access) in DEFAULT_DEVICES {
        let flags = if access == 3 { 2 } else { 0 };
        let handle = host
            .open(&format!("/dev/{name}"), flags)
            .map_err(|_| format!("cannot open /dev/{name}"))?;
        devices.push((name, access, handle));
    }
    let daemon = Arc::new(Daemon {
        builder,
        devices,
        slots: Arc::new(Mutex::new([false; SUBNET_SLOTS])),
        next_link: AtomicU32::new(0),
        containers: Mutex::new(HashMap::new()),
        stopped: Condvar::new(),
    });
    let server = listen()?;
    println!("scontainerd: listening at {SOCKET_PATH}");
    loop {
        let Ok(connection) = server.accept() else {
            continue;
        };
        let daemon = Arc::clone(&daemon);
        std::thread::spawn(move || daemon.serve(connection));
    }
}

fn main() {
    if let Err(error) = start() {
        eprintln!("scontainerd: {error}");
        std::process::exit(1);
    }
}
