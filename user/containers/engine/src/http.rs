//! Just enough HTTP/1.1 for the Docker CLI: one request per connection,
//! bodies by length, and responses that are whole, chunked, or the start of
//! a hijacked stream.

use std::collections::BTreeMap;
use std::io::{self, BufRead, Read, Write};

/// A request's head and body.
#[derive(Debug, PartialEq, Eq)]
pub struct Request {
    pub method: String,
    /// The path, without the query and without an API version prefix.
    pub path: String,
    pub query: BTreeMap<String, String>,
    /// Header names in lower case.
    pub headers: BTreeMap<String, String>,
    pub body: Vec<u8>,
}

/// A request body is at most this long.
const MAX_BODY: usize = 16 * 1024 * 1024;

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.to_owned())
}

/// `%XX` and `+` decoding of a query component.
pub fn decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'+' => decoded.push(b' '),
            b'%' if index + 2 < bytes.len() => {
                match u8::from_str_radix(&text[index + 1..index + 3], 16) {
                    Ok(byte) => {
                        decoded.push(byte);
                        index += 2;
                    }
                    Err(_) => decoded.push(b'%'),
                }
            }
            byte => decoded.push(byte),
        }
        index += 1;
    }
    String::from_utf8_lossy(&decoded).into_owned()
}

/// The path without a `/vX.Y` API version prefix.
fn unversioned(path: &str) -> &str {
    let Some(rest) = path.strip_prefix("/v") else {
        return path;
    };
    match rest.find('/') {
        Some(slash)
            if rest[..slash]
                .chars()
                .all(|c| c.is_ascii_digit() || c == '.') =>
        {
            &rest[slash..]
        }
        _ => path,
    }
}

impl Request {
    /// The next request on a connection, or None at its end.
    pub fn read(reader: &mut impl BufRead) -> io::Result<Option<Self>> {
        let mut line = String::new();
        if reader.read_line(&mut line)? == 0 {
            return Ok(None);
        }
        let mut parts = line.trim_end().splitn(3, ' ');
        let (Some(method), Some(target)) = (parts.next(), parts.next()) else {
            return Err(invalid("bad request line"));
        };
        let mut headers = BTreeMap::new();
        loop {
            let mut header = String::new();
            if reader.read_line(&mut header)? == 0 {
                return Err(invalid("headers end early"));
            }
            let header = header.trim_end();
            if header.is_empty() {
                break;
            }
            if let Some((name, value)) = header.split_once(':') {
                headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_owned());
            }
        }
        let (path, query_text) = target.split_once('?').unwrap_or((target, ""));
        let query = query_text
            .split('&')
            .filter(|pair| !pair.is_empty())
            .map(|pair| {
                let (name, value) = pair.split_once('=').unwrap_or((pair, ""));
                (decode(name), decode(value))
            })
            .collect();
        let length = match headers.get("content-length") {
            Some(length) => length.parse::<usize>().map_err(|_| invalid("bad length"))?,
            None => 0,
        };
        if length > MAX_BODY {
            return Err(invalid("body too long"));
        }
        if headers
            .get("transfer-encoding")
            .is_some_and(|encoding| encoding.eq_ignore_ascii_case("chunked"))
        {
            return Err(invalid("chunked request bodies are not supported"));
        }
        let mut body = vec![0u8; length];
        reader.read_exact(&mut body)?;
        Ok(Some(Self {
            method: method.to_owned(),
            path: unversioned(decode(path).as_str()).to_owned(),
            query,
            headers,
            body,
        }))
    }

    /// Whether the query's `name` is set to a true value (`1` or `true`).
    pub fn flag(&self, name: &str) -> bool {
        self.query
            .get(name)
            .is_some_and(|value| value == "1" || value.eq_ignore_ascii_case("true"))
    }

    /// The path's segments, without empty ones.
    pub fn segments(&self) -> Vec<&str> {
        self.path
            .split('/')
            .filter(|part| !part.is_empty())
            .collect()
    }
}

/// The API version this engine speaks.
pub const API_VERSION: &str = "1.47";

fn reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        201 => "Created",
        204 => "No Content",
        304 => "Not Modified",
        400 => "Bad Request",
        404 => "Not Found",
        409 => "Conflict",
        500 => "Internal Server Error",
        501 => "Not Implemented",
        _ => "Status",
    }
}

fn head(writer: &mut impl Write, status: u16, headers: &[(&str, &str)]) -> io::Result<()> {
    write!(writer, "HTTP/1.1 {status} {}\r\n", reason(status))?;
    write!(writer, "Api-Version: {API_VERSION}\r\n")?;
    write!(writer, "Ostype: linux\r\n")?;
    write!(writer, "Server: scbox\r\n")?;
    for (name, value) in headers {
        write!(writer, "{name}: {value}\r\n")?;
    }
    Ok(())
}

/// A whole response; the connection closes after it.
pub fn respond(
    writer: &mut impl Write,
    status: u16,
    content_type: &str,
    body: &[u8],
) -> io::Result<()> {
    head(
        writer,
        status,
        &[("Content-Type", content_type), ("Connection", "close")],
    )?;
    write!(writer, "Content-Length: {}\r\n\r\n", body.len())?;
    writer.write_all(body)?;
    writer.flush()
}

pub fn json(writer: &mut impl Write, status: u16, value: &serde_json::Value) -> io::Result<()> {
    let mut body = serde_json::to_vec(value).unwrap_or_default();
    body.push(b'\n');
    respond(writer, status, "application/json", &body)
}

/// An error as the API reports one: `{"message": ...}`.
pub fn error(writer: &mut impl Write, status: u16, message: &str) -> io::Result<()> {
    json(writer, status, &serde_json::json!({ "message": message }))
}

/// Start a chunked response; write the body with [`chunk`] and end it with
/// [`end_chunks`].
pub fn start_chunks(writer: &mut impl Write, status: u16, content_type: &str) -> io::Result<()> {
    head(
        writer,
        status,
        &[
            ("Content-Type", content_type),
            ("Transfer-Encoding", "chunked"),
            ("Connection", "close"),
        ],
    )?;
    writer.write_all(b"\r\n")?;
    writer.flush()
}

pub fn chunk(writer: &mut impl Write, data: &[u8]) -> io::Result<()> {
    if data.is_empty() {
        return Ok(());
    }
    write!(writer, "{:x}\r\n", data.len())?;
    writer.write_all(data)?;
    writer.write_all(b"\r\n")?;
    writer.flush()
}

pub fn end_chunks(writer: &mut impl Write) -> io::Result<()> {
    writer.write_all(b"0\r\n\r\n")?;
    writer.flush()
}

/// Answer an attach request: from here the connection is the container's
/// streams, raw for a terminal and multiplexed otherwise.
pub fn upgrade(writer: &mut impl Write, terminal: bool) -> io::Result<()> {
    let content_type = if terminal {
        "application/vnd.docker.raw-stream"
    } else {
        "application/vnd.docker.multiplexed-stream"
    };
    write!(writer, "HTTP/1.1 101 UPGRADED\r\n")?;
    write!(writer, "Content-Type: {content_type}\r\n")?;
    write!(writer, "Connection: Upgrade\r\nUpgrade: tcp\r\n\r\n")?;
    writer.flush()
}

/// What a reader has left after the request's head: bytes the client sent
/// after it, on a hijacked connection.
pub fn leftover(reader: &mut impl BufRead) -> Vec<u8> {
    let buffered = reader.fill_buf().map(<[u8]>::to_vec).unwrap_or_default();
    reader.consume(buffered.len());
    buffered
}

/// Discard a request body that was not read (unused by this server, which
/// reads every body).
pub fn drain(reader: &mut impl Read, length: usize) -> io::Result<()> {
    io::copy(&mut reader.take(length as u64), &mut io::sink()).map(drop)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requests_from_the_docker_cli_parse() {
        let wire = b"POST /v1.56/containers/create?name=web%20one&x=1 HTTP/1.1\r\nHost: api.moby.localhost\r\nContent-Length: 2\r\nContent-Type: application/json\r\n\r\n{}HEAD /_ping HTTP/1.1\r\nHost: x\r\n\r\n";
        let mut reader = io::BufReader::new(&wire[..]);
        let request = Request::read(&mut reader).unwrap().unwrap();
        assert_eq!(request.method, "POST");
        assert_eq!(request.path, "/containers/create");
        assert_eq!(request.query["name"], "web one");
        assert!(request.flag("x"));
        assert_eq!(request.body, b"{}");
        assert_eq!(request.headers["content-type"], "application/json");
        let ping = Request::read(&mut reader).unwrap().unwrap();
        assert_eq!(
            (ping.method.as_str(), ping.path.as_str()),
            ("HEAD", "/_ping")
        );
        assert!(Request::read(&mut reader).unwrap().is_none());
    }

    #[test]
    fn paths_lose_only_a_version_prefix() {
        assert_eq!(unversioned("/v1.47/images/json"), "/images/json");
        assert_eq!(unversioned("/images/json"), "/images/json");
        assert_eq!(unversioned("/volumes"), "/volumes");
        assert_eq!(
            decode("docker.io%2Flibrary%2Falpine"),
            "docker.io/library/alpine"
        );
    }

    #[test]
    fn chunked_bodies_frame_their_data() {
        let mut out = Vec::new();
        chunk(&mut out, b"{\"StatusCode\":0}\n").unwrap();
        end_chunks(&mut out).unwrap();
        assert_eq!(out, b"11\r\n{\"StatusCode\":0}\n\r\n0\r\n\r\n");
    }
}
