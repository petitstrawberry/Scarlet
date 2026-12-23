//! The command line.

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

pub const USAGE: &str = "\
Usage: ushv [options] <image>

Boot a guest from a Linux Image, an ELF file, or a raw binary.

Options:
  -i, --initramfs <file>   Initial RAM file system (also --initrd)
  -m, --memory <MiB>       Guest memory (default: 256)
  -s, --smp <n>            Number of vCPUs (default: 1)
  -a, --append <text>      Add to the kernel command line
  -d, --disk <file>[,ro]   Add a virtio disk; may be repeated
  -n, --net <link>[,mac=<address>]
                           Add a virtio network device behind a TAP link of
                           this name; may be repeated
      --console <kind>     Where the terminal is connected: uart (default) or
                           virtio
  -h, --help               Show this message

The terminal belongs to the guest: Ctrl-A x ends it, Ctrl-A Ctrl-A sends Ctrl-A.";

/// More than the interrupt controller of either architecture needs to be told
/// apart, and enough for a guest whose vCPUs are threads of one process.
const MAX_VCPUS: u32 = 32;

pub struct Disk {
    pub path: String,
    pub read_only: bool,
}

pub struct Net {
    /// The TAP link.
    pub link: String,
    /// The guest's address, if it matters.
    pub mac: Option<[u8; 6]>,
}

impl Net {
    /// `None` if the address is not one that a device can have.
    fn parse(value: &str) -> Option<Self> {
        let Some((link, mac)) = value.split_once(",mac=") else {
            return Some(Self {
                link: value.into(),
                mac: None,
            });
        };
        let mut address = [0; 6];
        let mut parts = mac.split(':');
        for byte in &mut address {
            let part = parts.next().filter(|part| part.len() == 2)?;
            *byte = u8::from_str_radix(part, 16).ok()?;
        }
        let is_multicast = address[0] & 1 != 0;
        (parts.next().is_none() && !is_multicast).then(|| Self {
            link: link.into(),
            mac: Some(address),
        })
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ConsoleKind {
    Uart,
    Virtio,
}

pub struct Options {
    pub image: String,
    pub initramfs: Option<String>,
    /// In bytes.
    pub memory: u64,
    pub vcpus: u32,
    pub append: String,
    pub disks: Vec<Disk>,
    pub nets: Vec<Net>,
    pub console: ConsoleKind,
}

impl Options {
    /// `None` if the user asks for help.
    pub fn parse(arguments: &[String]) -> Result<Option<Self>, String> {
        let mut options = Self {
            image: String::new(),
            initramfs: None,
            memory: 256 << 20,
            vcpus: 1,
            append: String::new(),
            disks: Vec::new(),
            nets: Vec::new(),
            console: ConsoleKind::Uart,
        };
        let mut arguments = arguments.iter();
        while let Some(argument) = arguments.next() {
            let mut value = || {
                arguments
                    .next()
                    .ok_or_else(|| format!("{} needs a value", argument))
            };
            match argument.as_str() {
                "-h" | "--help" => return Ok(None),
                "-i" | "--initrd" | "--initramfs" => options.initramfs = Some(value()?.clone()),
                "-m" | "--memory" => {
                    options.memory = value()?
                        .parse()
                        .ok()
                        .filter(|size| (16..=1 << 20).contains(size))
                        .map(|size: u64| size << 20)
                        .ok_or("the memory size must be a number of MiB from 16 on")?;
                }
                "-s" | "--smp" => {
                    options.vcpus = value()?
                        .parse()
                        .ok()
                        .filter(|count| (1..=MAX_VCPUS).contains(count))
                        .ok_or_else(|| format!("there can be 1 to {} vCPUs", MAX_VCPUS))?;
                }
                "-a" | "--append" => {
                    if !options.append.is_empty() {
                        options.append.push(' ');
                    }
                    options.append.push_str(value()?);
                }
                "-d" | "--disk" => {
                    let value = value()?;
                    let path = value.strip_suffix(",ro");
                    options.disks.push(Disk {
                        path: path.unwrap_or(value).into(),
                        read_only: path.is_some(),
                    });
                }
                "-n" | "--net" => {
                    let value = value()?;
                    let net = Net::parse(value)
                        .ok_or_else(|| format!("{} is no network device", value))?;
                    options.nets.push(net);
                }
                "--console" => {
                    options.console = match value()?.as_str() {
                        "uart" => ConsoleKind::Uart,
                        "virtio" => ConsoleKind::Virtio,
                        other => return Err(format!("unknown console {}", other)),
                    }
                }
                option if option.starts_with('-') => {
                    return Err(format!("unknown option {}", option));
                }
                image if options.image.is_empty() => options.image = image.into(),
                extra => return Err(format!("unexpected argument {}", extra)),
            }
        }
        if options.image.is_empty() {
            return Err("there is no image to boot".into());
        }
        Ok(Some(options))
    }
}
