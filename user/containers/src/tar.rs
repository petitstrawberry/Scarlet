//! Reading tar archives, as image layers are: POSIX ustar with pax extended
//! headers, and GNU long names.
//!
//! Only reading is here; what to make of each entry is the caller's.

use std::io::{self, Read};

const BLOCK: usize = 512;

/// What an entry is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Kind {
    File,
    Directory,
    /// A symbolic link to this target, as the archive gives it.
    Symlink(String),
    /// A hard link to an earlier entry, by its cleaned path.
    HardLink(String),
    /// Devices, FIFOs and the like, by type flag.
    Other(u8),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    /// The path, cleaned: relative, without `.` components, never with
    /// `..`. Empty for the archive's root directory.
    pub path: String,
    pub kind: Kind,
    /// Permission bits, with the set-id and sticky bits.
    pub mode: u32,
    pub size: u64,
    /// Seconds since the Unix epoch.
    pub mtime: u64,
}

fn invalid(why: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, why.into())
}

/// Clean an archive path: drop leading `/`, `.` and empty components, refuse
/// `..` so nothing lands outside the directory unpacked into.
pub fn clean_path(raw: &str) -> io::Result<String> {
    let mut parts = Vec::new();
    for part in raw.split('/') {
        match part {
            "" | "." => {}
            ".." => return Err(invalid(format!("{raw}: path leaves the archive"))),
            part => parts.push(part),
        }
    }
    Ok(parts.join("/"))
}

fn text(field: &[u8]) -> String {
    let end = field.iter().position(|&b| b == 0).unwrap_or(field.len());
    String::from_utf8_lossy(&field[..end]).into_owned()
}

/// A numeric field: octal text, or base-256 when the top bit is set.
fn number(field: &[u8]) -> io::Result<u64> {
    if field.first().is_some_and(|b| b & 0x80 != 0) {
        let mut value: u64 = u64::from(field[0] & 0x7f);
        for &byte in &field[1..] {
            value = value
                .checked_mul(256)
                .and_then(|v| v.checked_add(u64::from(byte)))
                .ok_or_else(|| invalid("numeric field overflows"))?;
        }
        return Ok(value);
    }
    let digits = text(field);
    let digits = digits.trim_matches(|c: char| c == ' ' || c == '\0');
    if digits.is_empty() {
        return Ok(0);
    }
    u64::from_str_radix(digits, 8).map_err(|_| invalid(format!("bad numeric field {digits:?}")))
}

fn checksum_matches(header: &[u8; BLOCK]) -> io::Result<bool> {
    let expected = number(&header[148..156])?;
    let sum: u64 = header
        .iter()
        .enumerate()
        .map(|(index, &byte)| {
            if (148..156).contains(&index) {
                u64::from(b' ')
            } else {
                u64::from(byte)
            }
        })
        .sum();
    Ok(sum == expected)
}

/// Read `count` bytes and the padding to the next block.
fn read_padded(reader: &mut impl Read, count: u64) -> io::Result<Vec<u8>> {
    if count > 1 << 20 {
        return Err(invalid("extended header too large"));
    }
    let mut data = vec![0u8; count as usize];
    reader.read_exact(&mut data)?;
    skip(reader, padding(count))?;
    Ok(data)
}

fn padding(size: u64) -> u64 {
    (BLOCK as u64 - size % BLOCK as u64) % BLOCK as u64
}

fn skip(reader: &mut impl Read, count: u64) -> io::Result<()> {
    let copied = io::copy(&mut reader.take(count), &mut io::sink())?;
    if copied != count {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "archive ends early",
        ));
    }
    Ok(())
}

/// pax records: `<length> <key>=<value>\n`.
fn pax_records(data: &[u8]) -> io::Result<Vec<(String, String)>> {
    let mut records = Vec::new();
    let mut rest = data;
    while !rest.is_empty() {
        let space = rest
            .iter()
            .position(|&b| b == b' ')
            .ok_or_else(|| invalid("malformed pax record"))?;
        let length: usize = std::str::from_utf8(&rest[..space])
            .ok()
            .and_then(|digits| digits.parse().ok())
            .filter(|&length| length > space && length <= rest.len())
            .ok_or_else(|| invalid("malformed pax record"))?;
        let record = &rest[space + 1..length];
        let record = record.strip_suffix(b"\n").unwrap_or(record);
        let equals = record
            .iter()
            .position(|&b| b == b'=')
            .ok_or_else(|| invalid("malformed pax record"))?;
        records.push((
            String::from_utf8_lossy(&record[..equals]).into_owned(),
            String::from_utf8_lossy(&record[equals + 1..]).into_owned(),
        ));
        rest = &rest[length..];
    }
    Ok(records)
}

/// Call `each` with every entry of the archive and a reader of its contents,
/// in archive order. Contents `each` leaves unread are skipped.
pub fn for_each_entry<R: Read>(
    mut reader: R,
    mut each: impl FnMut(&Entry, &mut dyn Read) -> io::Result<()>,
) -> io::Result<()> {
    // Overrides for the next entry, from pax or GNU headers before it.
    let mut long_path: Option<String> = None;
    let mut long_link: Option<String> = None;
    let mut pax_size: Option<u64> = None;
    loop {
        let mut header = [0u8; BLOCK];
        match reader.read_exact(&mut header) {
            Ok(()) => {}
            // Some writers end without the zero blocks.
            Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => return Ok(()),
            Err(error) => return Err(error),
        }
        if header.iter().all(|&b| b == 0) {
            return Ok(());
        }
        if !checksum_matches(&header)? {
            return Err(invalid("header checksum mismatch"));
        }
        let flag = header[156];
        let size = number(&header[124..136])?;
        match flag {
            b'x' => {
                for (key, value) in pax_records(&read_padded(&mut reader, size)?)? {
                    match key.as_str() {
                        "path" => long_path = Some(value),
                        "linkpath" => long_link = Some(value),
                        "size" => {
                            pax_size = Some(value.parse().map_err(|_| invalid("bad pax size"))?)
                        }
                        _ => {}
                    }
                }
                continue;
            }
            // Global pax headers set defaults nothing here relies on.
            b'g' => {
                skip(&mut reader, size + padding(size))?;
                continue;
            }
            b'L' => {
                long_path = Some(text(&read_padded(&mut reader, size)?));
                continue;
            }
            b'K' => {
                long_link = Some(text(&read_padded(&mut reader, size)?));
                continue;
            }
            _ => {}
        }
        let name = long_path.take().unwrap_or_else(|| {
            let name = text(&header[0..100]);
            let prefix = text(&header[345..500]);
            if &header[257..263] == b"ustar\0" && !prefix.is_empty() {
                format!("{prefix}/{name}")
            } else {
                name
            }
        });
        let link = long_link.take().unwrap_or_else(|| text(&header[157..257]));
        let size = pax_size.take().unwrap_or(size);
        let kind = match flag {
            b'0' | b'\0' | b'7' => Kind::File,
            b'5' => Kind::Directory,
            b'2' => Kind::Symlink(link),
            b'1' => Kind::HardLink(clean_path(&link)?),
            other => Kind::Other(other),
        };
        // Old archives mark directories with a trailing slash only.
        let kind = if kind == Kind::File && name.ends_with('/') {
            Kind::Directory
        } else {
            kind
        };
        // Only regular files carry contents.
        let data_size = if kind == Kind::File { size } else { 0 };
        let entry = Entry {
            path: clean_path(&name)?,
            kind,
            mode: (number(&header[100..108])? & 0o7777) as u32,
            size: data_size,
            mtime: number(&header[136..148])?,
        };
        let mut contents = (&mut reader).take(data_size);
        each(&entry, &mut contents)?;
        let left = contents.limit();
        skip(&mut reader, left + padding(data_size))?;
        // A non-file entry may still have stored data.
        if data_size == 0 && size > 0 && entry.kind != Kind::File {
            skip(&mut reader, size + padding(size))?;
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// An archive of entries `(path, type flag, link, contents)`, with ustar
    /// headers; names over 100 bytes get a pax header.
    pub(crate) fn archive(entries: &[(&str, u8, &str, &[u8])]) -> Vec<u8> {
        let mut out = Vec::new();
        for &(path, flag, link, data) in entries {
            if path.len() > 100 {
                let record = format!(" path={path}\n");
                let mut length = record.len() + 1;
                while format!("{length}{record}").len() != length {
                    length += 1;
                }
                let record = format!("{length}{record}");
                header(&mut out, "pax", b'x', "", record.len() as u64);
                body(&mut out, record.as_bytes());
                header(&mut out, &path[..100], flag, link, data.len() as u64);
            } else {
                header(&mut out, path, flag, link, data.len() as u64);
            }
            body(&mut out, data);
        }
        out.extend_from_slice(&[0u8; BLOCK * 2]);
        out
    }

    fn header(out: &mut Vec<u8>, name: &str, flag: u8, link: &str, size: u64) {
        let mut block = [0u8; BLOCK];
        block[..name.len()].copy_from_slice(name.as_bytes());
        let mode = if flag == b'5' {
            "0000755\0"
        } else {
            "0000644\0"
        };
        block[100..108].copy_from_slice(mode.as_bytes());
        block[108..116].copy_from_slice(b"0000000\0");
        block[116..124].copy_from_slice(b"0000000\0");
        block[124..136].copy_from_slice(format!("{size:011o}\0").as_bytes());
        block[136..148].copy_from_slice(b"14000000000\0");
        block[156] = flag;
        block[157..157 + link.len()].copy_from_slice(link.as_bytes());
        block[257..263].copy_from_slice(b"ustar\0");
        block[263..265].copy_from_slice(b"00");
        block[148..156].copy_from_slice(b"        ");
        let sum: u32 = block.iter().map(|&b| u32::from(b)).sum();
        block[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
        out.extend_from_slice(&block);
    }

    fn body(out: &mut Vec<u8>, data: &[u8]) {
        out.extend_from_slice(data);
        out.resize(out.len() + padding(data.len() as u64) as usize, 0);
    }

    fn read_all(bytes: &[u8]) -> io::Result<Vec<(Entry, Vec<u8>)>> {
        let mut entries = Vec::new();
        for_each_entry(bytes, |entry, contents| {
            let mut data = Vec::new();
            contents.read_to_end(&mut data)?;
            entries.push((entry.clone(), data));
            Ok(())
        })?;
        Ok(entries)
    }

    #[test]
    fn entries_of_every_kind_are_read_in_order() {
        let long = format!("usr/share/{}/file", "d".repeat(120));
        let bytes = archive(&[
            ("./", b'5', "", b""),
            ("./etc/", b'5', "", b""),
            ("./etc/hostname", b'0', "", b"box\n"),
            ("./etc/link", b'2', "../etc/hostname", b""),
            ("./etc/hard", b'1', "./etc/hostname", b""),
            ("./etc/.wh.gone", b'0', "", b""),
            ("./dev/null", b'3', "", b""),
            (&long, b'0', "", b"long"),
        ]);
        let entries = read_all(&bytes).unwrap();
        let summary: Vec<_> = entries
            .iter()
            .map(|(entry, data)| (entry.path.as_str(), entry.kind.clone(), data.as_slice()))
            .collect();
        assert_eq!(
            summary,
            [
                ("", Kind::Directory, &b""[..]),
                ("etc", Kind::Directory, b""),
                ("etc/hostname", Kind::File, b"box\n"),
                (
                    "etc/link",
                    Kind::Symlink(String::from("../etc/hostname")),
                    b""
                ),
                (
                    "etc/hard",
                    Kind::HardLink(String::from("etc/hostname")),
                    b""
                ),
                ("etc/.wh.gone", Kind::File, b""),
                ("dev/null", Kind::Other(b'3'), b""),
                (long.as_str(), Kind::File, b"long"),
            ]
        );
        assert_eq!(entries[1].0.mode, 0o755);
        assert_eq!(entries[2].0.mtime, 0o14000000000);
    }

    #[test]
    fn unread_contents_are_skipped() {
        let bytes = archive(&[("a", b'0', "", &[7u8; 1000]), ("b", b'0', "", b"b")]);
        let mut names = Vec::new();
        for_each_entry(&bytes[..], |entry, _| {
            names.push(entry.path.clone());
            Ok(())
        })
        .unwrap();
        assert_eq!(names, ["a", "b"]);
    }

    #[test]
    fn paths_leaving_the_archive_and_corrupt_headers_are_refused() {
        assert!(read_all(&archive(&[("../escape", b'0', "", b"")])).is_err());
        assert!(read_all(&archive(&[("a/../../b", b'0', "", b"")])).is_err());
        assert!(read_all(&archive(&[("link", b'1', "../x", b"")])).is_err());
        let mut corrupt = archive(&[("a", b'0', "", b"a")]);
        corrupt[0] = b'b';
        assert!(read_all(&corrupt).is_err());
        assert_eq!(clean_path("/./a//b/.").unwrap(), "a/b");
    }

    #[test]
    fn base_256_numbers_are_read() {
        let mut field = [0u8; 12];
        field[0] = 0x80;
        field[11] = 5;
        field[10] = 1;
        assert_eq!(number(&field).unwrap(), 261);
        assert_eq!(number(b"0000644 \0").unwrap(), 0o644);
    }
}
