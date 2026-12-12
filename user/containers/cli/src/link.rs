//! The protocol between the host's scbox and the guest's agent, over a host
//! link.
//!
//! One link carries any number of sessions, each one command in the guest
//! with its streams and status. Every frame is a kind byte, the session
//! number and the payload's length (little endian), then the payload.

use std::io::{self, Read, Write};

/// A frame's payload is at most this long; longer data takes more frames.
pub const MAX_PAYLOAD: usize = 64 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WindowSize {
    pub rows: u16,
    pub columns: u16,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stream {
    Output,
    Error,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Frame {
    /// Host to guest: run `argv`, on a terminal of `window` size when given
    /// (with `term` as `TERM`), else on pipes.
    Start {
        session: u32,
        window: Option<WindowSize>,
        term: String,
        argv: Vec<String>,
    },
    /// Host to guest: bytes for the command's input.
    Input { session: u32, data: Vec<u8> },
    /// Host to guest: the command's input ends.
    InputEnd { session: u32 },
    /// Host to guest: the terminal's new size.
    Resize { session: u32, window: WindowSize },
    /// Host to guest: send the command this signal.
    Signal { session: u32, number: u8 },
    /// Guest to host: bytes the command wrote.
    Output {
        session: u32,
        stream: Stream,
        data: Vec<u8>,
    },
    /// Guest to host: the command ended with this status (a signal is
    /// 128 + its number, as shells report it).
    Exit { session: u32, status: i32 },
    /// To the daemon, and from it to the agent: stop the instance.
    Stop,
    /// Host to guest: connect to TCP `port` at `address` in the instance;
    /// the session's input and output are the connection's bytes, and its
    /// Exit is the connection's end (status 0) or a failure to connect.
    Connect {
        session: u32,
        address: String,
        port: u16,
    },
}

const START: u8 = 1;
const INPUT: u8 = 2;
const INPUT_END: u8 = 3;
const RESIZE: u8 = 4;
const SIGNAL: u8 = 5;
const OUTPUT: u8 = 6;
const ERROR_OUTPUT: u8 = 7;
const EXIT: u8 = 8;
const STOP: u8 = 9;
const CONNECT: u8 = 10;

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.to_owned())
}

impl Frame {
    pub fn session(&self) -> u32 {
        match self {
            Self::Start { session, .. }
            | Self::Input { session, .. }
            | Self::InputEnd { session }
            | Self::Resize { session, .. }
            | Self::Signal { session, .. }
            | Self::Output { session, .. }
            | Self::Exit { session, .. }
            | Self::Connect { session, .. } => *session,
            Self::Stop => 0,
        }
    }

    /// This frame for another session; the session's own frames only.
    pub fn for_session(self, session: u32) -> Self {
        match self {
            Self::Start {
                window, term, argv, ..
            } => Self::Start {
                session,
                window,
                term,
                argv,
            },
            Self::Input { data, .. } => Self::Input { session, data },
            Self::InputEnd { .. } => Self::InputEnd { session },
            Self::Resize { window, .. } => Self::Resize { session, window },
            Self::Signal { number, .. } => Self::Signal { session, number },
            Self::Output { stream, data, .. } => Self::Output {
                session,
                stream,
                data,
            },
            Self::Exit { status, .. } => Self::Exit { session, status },
            Self::Stop => Self::Stop,
            Self::Connect { address, port, .. } => Self::Connect {
                session,
                address,
                port,
            },
        }
    }

    /// The frame's bytes.
    pub fn encode(&self) -> Vec<u8> {
        let window = |payload: &mut Vec<u8>, window: &WindowSize| {
            payload.extend(window.rows.to_le_bytes());
            payload.extend(window.columns.to_le_bytes());
        };
        let (kind, payload) = match self {
            Self::Start {
                window: size,
                term,
                argv,
                ..
            } => {
                let mut payload = Vec::new();
                match size {
                    Some(size) => {
                        payload.push(1);
                        window(&mut payload, size);
                    }
                    None => payload.extend([0; 5]),
                }
                // NUL-terminated strings: TERM, then each argument.
                for text in std::iter::once(term).chain(argv) {
                    payload.extend(text.as_bytes());
                    payload.push(0);
                }
                (START, payload)
            }
            Self::Input { data, .. } => (INPUT, data.clone()),
            Self::InputEnd { .. } => (INPUT_END, Vec::new()),
            Self::Resize { window: size, .. } => {
                let mut payload = Vec::new();
                window(&mut payload, size);
                (RESIZE, payload)
            }
            Self::Signal { number, .. } => (SIGNAL, vec![*number]),
            Self::Output { stream, data, .. } => (
                match stream {
                    Stream::Output => OUTPUT,
                    Stream::Error => ERROR_OUTPUT,
                },
                data.clone(),
            ),
            Self::Exit { status, .. } => (EXIT, status.to_le_bytes().to_vec()),
            Self::Stop => (STOP, Vec::new()),
            Self::Connect { address, port, .. } => {
                let mut payload = port.to_le_bytes().to_vec();
                payload.extend(address.as_bytes());
                (CONNECT, payload)
            }
        };
        let mut bytes = Vec::with_capacity(9 + payload.len());
        bytes.push(kind);
        bytes.extend(self.session().to_le_bytes());
        bytes.extend((payload.len() as u32).to_le_bytes());
        bytes.extend(payload);
        bytes
    }

    pub fn write_to(&self, writer: &mut impl Write) -> io::Result<()> {
        writer.write_all(&self.encode())?;
        writer.flush()
    }

    /// The next frame, or None at the end of the stream between frames.
    pub fn read_from(reader: &mut impl Read) -> io::Result<Option<Self>> {
        let mut header = [0u8; 9];
        match reader.read(&mut header[..1])? {
            0 => return Ok(None),
            _ => reader.read_exact(&mut header[1..])?,
        }
        let session = u32::from_le_bytes(header[1..5].try_into().unwrap());
        let length = u32::from_le_bytes(header[5..9].try_into().unwrap()) as usize;
        if length > MAX_PAYLOAD.max(1 << 20) {
            return Err(invalid("frame too long"));
        }
        let mut payload = vec![0u8; length];
        reader.read_exact(&mut payload)?;
        let window = |bytes: &[u8]| -> io::Result<WindowSize> {
            let bytes: [u8; 4] = bytes.try_into().map_err(|_| invalid("bad window size"))?;
            Ok(WindowSize {
                rows: u16::from_le_bytes([bytes[0], bytes[1]]),
                columns: u16::from_le_bytes([bytes[2], bytes[3]]),
            })
        };
        Ok(Some(match header[0] {
            START => {
                if payload.len() < 5 {
                    return Err(invalid("short start"));
                }
                let size = (payload[0] == 1)
                    .then(|| window(&payload[1..5]))
                    .transpose()?;
                let mut texts = payload[5..]
                    .split(|&byte| byte == 0)
                    .map(|text| String::from_utf8(text.to_vec()));
                let term = texts
                    .next()
                    .transpose()
                    .map_err(|_| invalid("TERM is not UTF-8"))?
                    .unwrap_or_default();
                let mut argv = texts
                    .collect::<Result<Vec<_>, _>>()
                    .map_err(|_| invalid("an argument is not UTF-8"))?;
                // The terminator of the last argument leaves an empty piece.
                if argv.last().is_some_and(String::is_empty) {
                    argv.pop();
                }
                Self::Start {
                    session,
                    window: size,
                    term,
                    argv,
                }
            }
            INPUT => Self::Input {
                session,
                data: payload,
            },
            INPUT_END => Self::InputEnd { session },
            RESIZE => Self::Resize {
                session,
                window: window(&payload)?,
            },
            SIGNAL => Self::Signal {
                session,
                number: *payload.first().ok_or_else(|| invalid("short signal"))?,
            },
            OUTPUT | ERROR_OUTPUT => Self::Output {
                session,
                stream: if header[0] == OUTPUT {
                    Stream::Output
                } else {
                    Stream::Error
                },
                data: payload,
            },
            EXIT => Self::Exit {
                session,
                status: i32::from_le_bytes(
                    payload
                        .as_slice()
                        .try_into()
                        .map_err(|_| invalid("bad status"))?,
                ),
            },
            STOP => Self::Stop,
            CONNECT => {
                if payload.len() < 2 {
                    return Err(invalid("short connect"));
                }
                Self::Connect {
                    session,
                    port: u16::from_le_bytes([payload[0], payload[1]]),
                    address: String::from_utf8(payload[2..].to_vec())
                        .map_err(|_| invalid("an address is not UTF-8"))?,
                }
            }
            _ => return Err(invalid("unknown frame")),
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames_survive_the_wire() {
        let window = WindowSize {
            rows: 40,
            columns: 120,
        };
        let frames = [
            Frame::Start {
                session: 1,
                window: Some(window),
                term: String::from("xterm-256color"),
                argv: vec![String::from("scbox"), String::from("run"), String::new()],
            },
            Frame::Start {
                session: 2,
                window: None,
                term: String::new(),
                argv: vec![String::from("ls")],
            },
            Frame::Input {
                session: 1,
                data: b"echo hi\n".to_vec(),
            },
            Frame::InputEnd { session: 1 },
            Frame::Resize { session: 1, window },
            Frame::Signal {
                session: 2,
                number: 2,
            },
            Frame::Output {
                session: 2,
                stream: Stream::Error,
                data: vec![0, 1, 2],
            },
            Frame::Exit {
                session: 2,
                status: 130,
            },
            Frame::Stop,
            Frame::Connect {
                session: 3,
                address: String::from("10.88.1.2"),
                port: 8080,
            },
        ];
        let mut wire = Vec::new();
        for frame in &frames {
            frame.write_to(&mut wire).unwrap();
        }
        let mut reader = wire.as_slice();
        for frame in &frames {
            let read = Frame::read_from(&mut reader).unwrap().unwrap();
            assert_eq!(&read, frame);
        }
        assert!(Frame::read_from(&mut reader).unwrap().is_none());
    }

    #[test]
    fn a_torn_frame_is_an_error() {
        let bytes = Frame::Exit {
            session: 1,
            status: 0,
        }
        .encode();
        assert!(Frame::read_from(&mut &bytes[..5]).is_err());
        assert!(Frame::read_from(&mut &[99u8, 0, 0, 0, 0, 0, 0, 0, 0][..]).is_err());
    }
}
