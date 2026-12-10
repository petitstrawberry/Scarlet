//! Wire format between `scrun` and `scontainerd`.
//!
//! The client sends three records on a connected local socket: its stdin
//! handle with a JSON [`RunRequest`], then its stdout and stderr handles.
//! The daemon answers with one JSON [`RunReply`] line once the container's
//! first process has exited. Closing the connection early stops the
//! container.

use serde::{Deserialize, Serialize};

/// Socket the daemon listens on. Only its owner may connect.
pub const SOCKET_PATH: &str = "/tmp/scontainerd.sock";

/// Largest request record the daemon accepts.
pub const MAX_REQUEST_BYTES: usize = 64 * 1024;

#[derive(Debug, Serialize, Deserialize)]
pub struct RunRequest {
    /// Directory name of a root filesystem in the daemon's store.
    pub image: String,
    /// Program and arguments; the program is resolved in the container root.
    pub argv: Vec<String>,
    /// Environment variables as `KEY=VALUE`.
    pub env: Vec<String>,
    /// Absolute working directory in the container root.
    pub cwd: String,
    /// Give the container a network of its own, linked to the host.
    pub network: bool,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunReply {
    /// The container's first process exited with this status.
    Exited(i32),
    /// The container could not be started.
    Error(String),
}

/// Whether `name` names a store entry and nothing outside it.
pub fn is_image_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && !name.starts_with('.')
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
}
