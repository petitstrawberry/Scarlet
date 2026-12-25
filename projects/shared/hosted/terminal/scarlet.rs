//! The console of a kernel hosted by Scarlet: this process's standard streams.

use super::{Exchange, Port};
use scarlet_sys::{Syscall, syscall3};
use std::{
    io::{self, Read, Write},
    os::fd::AsRawFd,
    sync::{atomic::Ordering, mpsc},
    thread,
    time::Duration,
};

/// The modes that turn a terminal into a plain byte stream, as control
/// operations that read and set each, and the value to set.
const RAW_MODES: [(u32, u32, usize); 7] = [
    (0x5354_0002, 0x5354_0001, 0), // echo
    (0x5354_0004, 0x5354_0003, 0), // canonical input
    (0x5354_0008, 0x5354_0007, 1), // reads wait for one byte
    (0x5354_0011, 0x5354_0010, 0), // signal characters
    (0x5354_0013, 0x5354_0012, 0), // CR to NL on input
    (0x5354_0015, 0x5354_0014, 0), // output processing
    (0x5354_0017, 0x5354_0016, 0), // extended input
];

pub(super) struct RawTerminal {
    /// The modes to go back to, unless standard input is no terminal.
    pub(super) saved: Option<[usize; RAW_MODES.len()]>,
}

fn control(operation: u32, argument: usize) -> io::Result<usize> {
    let handle = io::stdin().as_raw_fd() as usize;
    // SAFETY: the operations take and return plain values.
    let value = unsafe { syscall3(Syscall::HandleControl, handle, operation as usize, argument) };
    if value == usize::MAX {
        return Err(io::Error::other("Terminal control failed"));
    }
    Ok(value)
}

impl RawTerminal {
    pub(super) fn open() -> io::Result<Self> {
        let mut saved = [0; RAW_MODES.len()];
        for (value, (get, _, _)) in saved.iter_mut().zip(RAW_MODES) {
            match control(get, 0) {
                Ok(current) => *value = current,
                Err(_) => return Ok(Self { saved: None }),
            }
        }
        let terminal = Self { saved: Some(saved) };
        for (_, set, raw) in RAW_MODES {
            control(set, raw)?;
        }
        Ok(terminal)
    }

    pub(super) fn restore(&mut self) -> io::Result<()> {
        if let Some(saved) = self.saved.take() {
            for (value, (_, set, _)) in saved.into_iter().zip(RAW_MODES) {
                control(set, value)?;
            }
        }
        Ok(())
    }
}

impl Drop for RawTerminal {
    fn drop(&mut self) {
        let _ = self.restore();
    }
}

pub(super) enum Event {
    Wake,
    Input(io::Result<Vec<u8>>),
}

pub(super) struct Notify(mpsc::Sender<Event>);

impl Notify {
    pub(super) fn wake(&self) {
        // A closed channel has no worker left to notify.
        let _ = self.0.send(Event::Wake);
    }
}

pub(super) fn notifier() -> io::Result<(Notify, mpsc::Receiver<Event>)> {
    let (notify, events) = mpsc::channel();
    // This thread waits in its read for as long as the process lives.
    let input = notify.clone();
    thread::Builder::new()
        .name("scarlet-terminal-input".into())
        .spawn(move || {
            let mut bytes = [0; 4096];
            loop {
                let read = match io::stdin().lock().read(&mut bytes) {
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                    read => read.map(|count| bytes[..count].to_vec()),
                };
                let last = !read.as_ref().is_ok_and(|bytes| !bytes.is_empty());
                if input.send(Event::Input(read)).is_err() || last {
                    return;
                }
            }
        })?;
    Ok((Notify(notify), events))
}

/// Returns true only for an explicit host stop sequence.
pub(super) fn run_terminal(
    _: &mut RawTerminal,
    events: mpsc::Receiver<Event>,
    port: &Port,
    host_escape: bool,
) -> io::Result<bool> {
    let mut exchange = Exchange::default();
    let mut stdout = io::stdout();
    loop {
        if port.closed.load(Ordering::Acquire) {
            return Ok(false);
        }
        let transferred = exchange.transfer(port)?;
        if let Some((packet, _)) = &exchange.output {
            stdout.write_all(packet)?;
            stdout.flush()?;
            exchange.wrote(packet.len());
            continue;
        }
        // Retry a contended queue without waiting for another event.
        let event = if transferred {
            events.recv().ok()
        } else {
            events.recv_timeout(Duration::from_millis(5)).ok()
        };
        // The end of the input leaves the console writable.
        if let Some(Event::Input(bytes)) = event
            && exchange.receive(&bytes?, host_escape)
        {
            return Ok(true);
        }
    }
}
