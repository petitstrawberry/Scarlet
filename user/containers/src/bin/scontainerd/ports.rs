//! Published ports: scontainerd listens on this instance's ports and relays
//! each connection to the container's, as docker's userland proxy does.

use scarlet_containers::protocol::PortMapping;
use scarlet_os::network::Ipv4Address;
use std::{
    io,
    net::{Ipv4Addr, Shutdown, SocketAddr, TcpListener, TcpStream},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::Duration,
};

/// A container's published ports; they stop being relayed, and their
/// listeners close, shortly after it drops.
pub struct Relay {
    ports: Vec<PortMapping>,
    stopped: Arc<AtomicBool>,
}

impl Relay {
    /// The ports as the container's state lists them.
    pub fn describe(&self) -> String {
        self.ports
            .iter()
            .map(PortMapping::to_string)
            .collect::<Vec<_>>()
            .join(", ")
    }
}

impl Drop for Relay {
    fn drop(&mut self) {
        self.stopped.store(true, Ordering::Release);
    }
}

/// Bind `ports` now, so a port in use fails the container, and relay their
/// connections to `container` (the container's address).
pub fn publish(ports: &[PortMapping], container: Ipv4Address) -> Result<Relay, String> {
    let target = Ipv4Addr::from(container.0);
    let mut listeners = Vec::new();
    for port in ports {
        let listener =
            TcpListener::bind((port.host_address.as_str(), port.host_port)).map_err(|error| {
                match error.kind() {
                    io::ErrorKind::AddrInUse => {
                        format!("cannot publish port {port}: port is already in use")
                    }
                    _ => format!("cannot publish port {port}: {error}"),
                }
            })?;
        // Accepting polls, so a stopped relay closes its listener.
        listener
            .set_nonblocking(true)
            .map_err(|error| format!("cannot publish port {port}: {error}"))?;
        listeners.push((listener, port.container_port));
    }
    let stopped = Arc::new(AtomicBool::new(false));
    for (listener, container_port) in listeners {
        let stopped = stopped.clone();
        let destination = SocketAddr::from((target, container_port));
        thread::spawn(move || accept(listener, destination, &stopped));
    }
    Ok(Relay {
        ports: ports.to_vec(),
        stopped,
    })
}

fn accept(listener: TcpListener, destination: SocketAddr, stopped: &AtomicBool) {
    while !stopped.load(Ordering::Acquire) {
        match listener.accept() {
            Ok((connection, _)) => {
                let _ = connection.set_nonblocking(false);
                thread::spawn(move || relay(connection, destination));
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(50));
            }
            Err(_) => thread::sleep(Duration::from_millis(50)),
        }
    }
}

/// One connection: its bytes go to the container's port and back, each
/// direction's end passed on as a half-close.
fn relay(client: TcpStream, destination: SocketAddr) {
    let Ok(container) = TcpStream::connect(destination) else {
        return;
    };
    let (Ok(mut client_in), Ok(mut container_out)) = (client.try_clone(), container.try_clone())
    else {
        return;
    };
    let upstream = thread::spawn(move || {
        let _ = io::copy(&mut client_in, &mut container_out);
        let _ = container_out.shutdown(Shutdown::Write);
    });
    let (mut container_in, mut client_out) = (container, client);
    let _ = io::copy(&mut container_in, &mut client_out);
    let _ = client_out.shutdown(Shutdown::Write);
    let _ = upstream.join();
}
