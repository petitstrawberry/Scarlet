//! scontainerd: run Linux containers as Scarlet Environments.
//!
//! stemd starts the daemon through an administrator grant that hands it a
//! View of the container store as handle 3. Each directory in the store is a
//! Linux root filesystem. For every `scrun` request the daemon builds a View
//! rooted at that directory, puts it in a new Environment as the Linux root,
//! optionally gives the Environment a network of its own behind a masquerading
//! veth link, and starts the requested program with the client's standard
//! streams. The client's connection lasts as long as the container: closing it
//! early kills the container's first process.

#[path = "protocol.rs"]
mod protocol;

use protocol::{MAX_REQUEST_BYTES, RunReply, RunRequest, SOCKET_PATH};
use scarlet_os::{
    Handle,
    environment::{Environment, HandleMapping, SpawnOptions, SpawnPlacement, VfsView},
    network::{self, Ipv4Address, NetworkForwardingConfigureV1},
    process::waitpid,
    socket::Socket,
};
use scarlet_sys::{Syscall, syscall2};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicU32, Ordering},
};

/// Handle slot of the store View in the daemon's grant.
const STORE_HANDLE: i32 = 3;

#[cfg(target_arch = "aarch64")]
const LINUX_ABI: &str = "linux-aarch64";
#[cfg(not(target_arch = "aarch64"))]
const LINUX_ABI: &str = "linux-riscv64";

/// Container links use 10.88.<slot>.0/24: the host end is .1, the container .2.
const SUBNET_SLOTS: usize = 254;
const SIGKILL: usize = 9;

struct Daemon {
    store: VfsView,
    /// The daemon's own View, which supplies the containers' devices.
    host: VfsView,
    slots: Mutex<[bool; SUBNET_SLOTS]>,
    next_link: AtomicU32,
}

/// A container's link to the host, torn down when dropped.
struct NetworkLease<'a> {
    daemon: &'a Daemon,
    slot: usize,
    link: String,
    masquerade: Option<NetworkForwardingConfigureV1>,
}

impl Drop for NetworkLease<'_> {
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
        self.daemon.slots.lock().unwrap()[self.slot] = false;
    }
}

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

impl Daemon {
    fn connect_network(&self, environment: &Environment) -> Result<NetworkLease<'_>, String> {
        let slot = {
            let mut slots = self.slots.lock().unwrap();
            let slot = slots
                .iter()
                .position(|used| !used)
                .ok_or("no container subnet is free")?;
            slots[slot] = true;
            slot
        };
        let link = format!("sc{}", self.next_link.fetch_add(1, Ordering::Relaxed));
        let mut lease = NetworkLease {
            daemon: self,
            slot,
            link,
            masquerade: None,
        };
        environment
            .isolate_network()
            .map_err(|_| "cannot give the container a network")?;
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
        Ok(lease)
    }

    fn root_view(&self, image: &str) -> Result<VfsView, String> {
        let view = self
            .store
            .rooted_at(&format!("/{image}"))
            .map_err(|_| format!("no image named {image}"))?;
        for directory in ["/dev", "/dev/pts", "/tmp"] {
            let _ = view.create_directory(directory);
        }
        view.bind("/dev", &self.host, "/dev")
            .map_err(|_| "cannot provide /dev")?;
        view.bind("/dev/pts", &self.host, "/dev/pts")
            .map_err(|_| "cannot provide /dev/pts")?;
        view.mount("/tmp", "tmpfs", "size=64M")
            .map_err(|_| "cannot provide /tmp")?;
        Ok(view)
    }

    /// Start the container and wait for its first process.
    fn run(
        &self,
        request: &RunRequest,
        streams: &[Handle; 3],
        connection: &Arc<Socket>,
    ) -> Result<i32, String> {
        if !protocol::is_image_name(&request.image) {
            return Err(String::from("invalid image name"));
        }
        let Some(program) = request.argv.first() else {
            return Err(String::from("no program to run"));
        };
        if !request.cwd.starts_with('/') {
            return Err(String::from("working directory must be absolute"));
        }
        let view = self.root_view(&request.image)?;
        let environment = Environment::create().map_err(|_| "cannot create Environment")?;
        environment
            .set_root(LINUX_ABI, &view)
            .map_err(|_| "cannot set the Linux root")?;
        let _lease = if request.network {
            Some(self.connect_network(&environment)?)
        } else {
            None
        };
        environment
            .seal()
            .map_err(|_| "cannot seal the Environment")?;
        let executable = view
            .open(program, 0)
            .map_err(|_| format!("{program}: not found in {}", request.image))?;

        let handles: Vec<_> = streams
            .iter()
            .zip(0..)
            .map(|(source, target)| HandleMapping { source, target })
            .collect();
        let argv: Vec<_> = request.argv.iter().map(String::as_str).collect();
        let env: Vec<_> = request.env.iter().map(String::as_str).collect();
        let pid = environment
            .spawn_with_options(
                &executable,
                &argv,
                &env,
                &request.cwd,
                &handles,
                SpawnOptions {
                    abi: Some(LINUX_ABI),
                    placement: SpawnPlacement::NewSession,
                },
            )
            .map_err(|_| format!("cannot start {program}"))?;
        drop(environment);

        // A client that goes away takes its container with it.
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
                    // SAFETY: scalar PID and signal; no pointers.
                    unsafe { syscall2(Syscall::Kill, pid as usize, SIGKILL) };
                }
            });
        }
        let (waited, status) = waitpid(pid as i32, 0);
        finished.store(true, Ordering::Release);
        if waited < 0 {
            return Err(String::from("lost the container process"));
        }
        Ok(status)
    }

    fn serve(&self, connection: Socket) {
        let connection = Arc::new(connection);
        let reply = match self.accept_request(&connection) {
            Ok((request, streams)) => match self.run(&request, &streams, &connection) {
                Ok(status) => RunReply::Exited(status),
                Err(error) => RunReply::Error(error),
            },
            Err(error) => RunReply::Error(error),
        };
        if let Ok(mut line) = serde_json::to_vec(&reply) {
            line.push(b'\n');
            if let Ok(stream) = connection.as_stream() {
                let _ = stream.write_all(&line);
            }
        }
    }

    fn accept_request(&self, connection: &Socket) -> Result<(RunRequest, [Handle; 3]), String> {
        let mut buffer = vec![0u8; MAX_REQUEST_BYTES];
        let (stdin, length) = connection
            .recv_handle_and_data(&mut buffer)
            .map_err(|_| "malformed request")?;
        let stdout = connection
            .recv_handle()
            .map_err(|_| "missing stdout handle")?;
        let stderr = connection
            .recv_handle()
            .map_err(|_| "missing stderr handle")?;
        let request = serde_json::from_slice(&buffer[..length]).map_err(|_| "malformed request")?;
        Ok((request, [stdin, stdout, stderr]))
    }
}

fn listen() -> Result<Socket, &'static str> {
    let _ = std::fs::remove_file(SOCKET_PATH);
    let server = Socket::new().map_err(|_| "cannot create the socket")?;
    server
        .bind(SOCKET_PATH)
        .map_err(|_| "cannot bind the socket")?;
    // Starting a container needs the daemon's authority: only its owner
    // may connect.
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(SOCKET_PATH, std::fs::Permissions::from_mode(0o600))
            .map_err(|_| "cannot restrict the socket")?;
    }
    server.listen(8).map_err(|_| "cannot listen")?;
    Ok(server)
}

fn start() -> Result<(), &'static str> {
    // SAFETY: the grant maps the store View to this slot and nothing else
    // owns it.
    let store = unsafe { Handle::from_raw(STORE_HANDLE) }
        .and_then(VfsView::from_handle)
        .map_err(|_| "no container store View at handle 3")?;
    let host = VfsView::current().map_err(|_| "no current View")?;
    let daemon = Arc::new(Daemon {
        store,
        host,
        slots: Mutex::new([false; SUBNET_SLOTS]),
        next_link: AtomicU32::new(0),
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
