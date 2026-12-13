//! Wire format between `scrun` and `scontainerd`.
//!
//! The client sends one JSON [`Request`] record per connection. Requests that
//! create a container carry handles: the request record carries the client's
//! stdin, and the records after it carry stdout, stderr, the root filesystem
//! directory (or, for a root of [`Creation::layers`] layers, each layer's
//! directory, topmost first) and the source directory of each bind mount, in
//! the order the bundle's configuration lists them. The daemon answers with one JSON
//! [`Reply`] line. A `run` request is answered once the container's process
//! has exited, and closing its connection early kills the container.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Socket the daemon listens on. Only its owner may connect.
pub const SOCKET_PATH: &str = "/tmp/scontainerd.sock";

/// Largest request record the daemon accepts.
pub const MAX_REQUEST_BYTES: usize = 256 * 1024;

/// Most layers a root filesystem may be stacked from, as many as an overlay
/// takes; OCI images have at most 127.
pub const MAX_LAYERS: usize = 128;

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "command", rename_all = "snake_case")]
pub enum Request {
    /// Prepare a container without starting its process.
    Create(Creation),
    /// Create a container, start it and wait for its process to exit, then
    /// delete it.
    Run(Creation),
    Start {
        id: String,
    },
    State {
        id: String,
    },
    Kill {
        id: String,
        signal: i32,
        /// Signal the container process's whole group, as a terminal does
        /// for its foreground, not the process alone (as runc kill does).
        #[serde(default)]
        group: bool,
        /// Signal this process run in the container by `Exec` instead.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        exec: Option<String>,
    },
    Delete {
        id: String,
        force: bool,
    },
    List,
    /// Run another process in a running container and wait for it to exit,
    /// with the streams that come with the request as `Create`'s do:
    /// standard input with it, then output and errors.
    Exec(Execution),
}

/// A process to run in a running container, as `docker exec` runs one.
#[derive(Debug, Serialize, Deserialize)]
pub struct Execution {
    /// The container.
    pub id: String,
    /// A name for the process, unique while it runs, for `Kill`.
    pub exec: String,
    pub args: Vec<String>,
    /// Variables set over the container's own, as NAME=VALUE.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub env: Vec<String>,
    /// The working directory, the container's when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    /// The standard streams are a terminal, which becomes the process's own.
    #[serde(default)]
    pub terminal: bool,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Creation {
    pub id: String,
    /// Absolute bundle path as the client sees it, reported in the state.
    pub bundle: String,
    /// The bundle's `config.json`, unparsed.
    pub config: String,
    /// When not zero, the root filesystem is this many read-only layer
    /// directories stacked as an overlay, the daemon adding an empty
    /// writable layer of the container's own; the configuration's
    /// `root.path` is not read.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub layers: usize,
    /// TCP ports of this instance relayed to the container's, while it runs.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub publish: Vec<PortMapping>,
}

/// A published port: connections to `host_address:host_port` in this
/// instance reach the container's `container_port`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PortMapping {
    pub host_address: String,
    pub host_port: u16,
    pub container_port: u16,
}

impl std::fmt::Display for PortMapping {
    /// As docker shows one: `0.0.0.0:8080->80/tcp`.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let address = &self.host_address;
        if address.contains(':') {
            write!(f, "[{address}]")?;
        } else {
            write!(f, "{address}")?;
        }
        write!(f, ":{}->{}/tcp", self.host_port, self.container_port)
    }
}

/// The state annotation listing a container's published ports, as
/// `PortMapping`s shown and joined with ", ".
pub const PORTS_ANNOTATION: &str = "org.scarlet.ports";

/// The annotation naming the volumes a container mounts, joined with ",".
/// A volume a container names is not removed.
pub const VOLUMES_ANNOTATION: &str = "org.scarlet.volumes";

fn is_zero(value: &usize) -> bool {
    *value == 0
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Reply {
    Done,
    State(ContainerState),
    List(Vec<ContainerState>),
    /// The container's process exited with this status.
    Exited(i32),
    Error(String),
}

/// The OCI runtime state of a container.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ContainerState {
    pub oci_version: String,
    pub id: String,
    /// `created`, `running` or `stopped`.
    pub status: String,
    /// The container's process, once it is running.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid: Option<i32>,
    pub bundle: String,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub annotations: BTreeMap<String, String>,
}

/// Whether `id` is a valid container ID.
pub fn is_container_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && !id.starts_with('.')
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
}
