//! Published ports: the host listens, and each connection is relayed over
//! the host link to the container's port, as a Connect session of the
//! guest's scbox-agent. Like docker's userland proxy, this needs no address
//! translation in the guest.

use crate::daemon::Daemon;
use scbox_cli::{
    Publish,
    link::{Frame, Stream},
};
use serde_json::Value;
use std::{
    io::{self, Read, Write},
    net::{TcpListener, TcpStream},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

/// Ports a container publishes; they stop being relayed when this drops.
pub struct Relay {
    stopped: Arc<AtomicBool>,
}

impl Drop for Relay {
    fn drop(&mut self) {
        self.stopped.store(true, Ordering::Relaxed);
    }
}

/// Bind the host's side of `ports` now, so a port in use fails the command,
/// and relay connections to the guest container `name` once it runs.
pub fn publish(daemon: &Arc<Daemon>, ports: &[Publish], name: &str) -> Result<Relay, String> {
    let mut listeners = Vec::new();
    for port in ports {
        let listener =
            TcpListener::bind((port.host_address.as_str(), port.host_port)).map_err(|error| {
                format!(
                    "cannot publish port {}:{}: {error}",
                    port.host_address, port.host_port
                )
            })?;
        listener
            .set_nonblocking(true)
            .map_err(|error| error.to_string())?;
        listeners.push((listener, port.container_port));
    }
    let stopped = Arc::new(AtomicBool::new(false));
    let relay = Relay {
        stopped: stopped.clone(),
    };
    let daemon = daemon.clone();
    let name = name.to_owned();
    thread::Builder::new()
        .name("scbox-ports".into())
        .spawn(move || {
            let Some(address) = container_address(&daemon, &name, &stopped) else {
                return;
            };
            for (listener, port) in listeners {
                let daemon = daemon.clone();
                let address = address.clone();
                let stopped = stopped.clone();
                let _ = thread::Builder::new()
                    .name("scbox-port".into())
                    .spawn(move || accept(&daemon, listener, &address, port, &stopped));
            }
        })
        .map_err(|error| error.to_string())?;
    Ok(relay)
}

/// The guest address of container `name`, once it runs.
fn container_address(daemon: &Daemon, name: &str, stopped: &AtomicBool) -> Option<String> {
    let started = Instant::now();
    while !stopped.load(Ordering::Relaxed) && started.elapsed() < Duration::from_secs(60) {
        let argv = ["scbox", "ps", "--format", "json"]
            .map(String::from)
            .to_vec();
        if let Ok((0, output, _)) = daemon.collect_quietly(argv) {
            let address = String::from_utf8_lossy(&output)
                .lines()
                .filter_map(|line| serde_json::from_str::<Value>(line).ok())
                .find(|state| state["id"] == name && state["status"] == "running")
                .and_then(|state| {
                    state["annotations"]["org.scarlet.address"]
                        .as_str()
                        .map(str::to_owned)
                });
            if address.is_some() {
                return address;
            }
        }
        thread::sleep(Duration::from_millis(100));
    }
    None
}

fn accept(
    daemon: &Arc<Daemon>,
    listener: TcpListener,
    address: &str,
    port: u16,
    stopped: &AtomicBool,
) {
    while !stopped.load(Ordering::Relaxed) {
        match listener.accept() {
            Ok((connection, _)) => {
                let daemon = daemon.clone();
                let address = address.to_owned();
                let _ = thread::Builder::new()
                    .name("scbox-port-connection".into())
                    .spawn(move || relay(&daemon, connection, &address, port));
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(50));
            }
            Err(_) => thread::sleep(Duration::from_millis(50)),
        }
    }
}

/// One connection: its bytes go to the container's port and back.
fn relay(daemon: &Arc<Daemon>, connection: TcpStream, address: &str, port: u16) {
    let _ = connection.set_nonblocking(false);
    let session = daemon.next_session();
    let Ok(frames) = daemon.connect(session, address.to_owned(), port) else {
        return;
    };
    let Ok(mut to_client) = connection.try_clone() else {
        return;
    };
    let writer = thread::spawn(move || {
        while let Ok(frame) = frames.recv() {
            match frame {
                Frame::Output {
                    stream: Stream::Output,
                    data,
                    ..
                } => {
                    if to_client.write_all(&data).is_err() {
                        break;
                    }
                }
                Frame::Exit { .. } => break,
                _ => {}
            }
        }
        let _ = to_client.shutdown(std::net::Shutdown::Write);
    });
    let mut from_client = connection;
    let mut buffer = vec![0u8; 16 * 1024];
    loop {
        match from_client.read(&mut buffer) {
            Ok(0) | Err(_) => break,
            Ok(count) => {
                let frame = Frame::Input {
                    session,
                    data: buffer[..count].to_vec(),
                };
                if daemon.to_session(session, frame).is_err() {
                    break;
                }
            }
        }
    }
    let _ = daemon.to_session(session, Frame::InputEnd { session });
    let _ = writer.join();
    daemon.close(session);
}
