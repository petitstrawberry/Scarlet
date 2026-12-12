//! `scbox` for macOS: Scarlet as a container host, without a VM.
//!
//! This program is the hosted Scarlet kernel. Each command boots an instance
//! on a root disk kept across commands, runs `scbox` with the given arguments
//! inside it in place of a login, and exits with that command's status. The
//! kernel's and services' messages go to a log file, not the terminal.
//!
//! ```text
//! scbox pull alpine
//! scbox run -it alpine sh
//! scbox run -v ~/src:/src alpine ls /src   a Mac directory in the container
//! scbox -- COMMAND [ARG...]      run any guest command the same way
//! scbox system reset             start over from a new root disk
//! ```

use clap::{Parser, Subcommand, ValueEnum};
use scarlet::{
    device::{
        Device,
        manager::{DeviceManager, DriverPriority},
    },
    interrupt::{CpuId, InterruptId},
};
use scarlet_hosted_devices::{
    block::RootBlock, hostfs, job, network as hosted_network, root_image::RootImage,
    terminal::HostTerminal,
};
use scarlet_hosted_runtime::worker::{WORKER_ARG, run_worker};
use std::{
    cell::RefCell,
    ffi::OsString,
    fs::{self, File, OpenOptions},
    os::fd::AsRawFd,
    os::unix::{ffi::OsStrExt, net::UnixStream, process::CommandExt},
    path::{Path, PathBuf},
    process::ExitCode,
    sync::Arc,
};

const BOOT_CPU: CpuId = 0;
const ROOT_IRQ: InterruptId = 16;
const CONSOLE_IRQ: InterruptId = 17;
const LINK_IRQ: InterruptId = 18;
const ETHERNET_IRQ: InterruptId = 19;
const DATA_IRQ: InterruptId = 20;

/// The data disk's device in the guest, and where init mounts it: the
/// store of the guest's scbox, with pulled images and containers' files.
const DATA_DEVICE: &str = "hostdata";
const DATA_DIRECTORY: &str = "/var/lib/scbox";
pub(crate) const RAM_BYTES: usize = 4 * 1024 * 1024 * 1024;

const INITRAMFS: &str = "initramfs-aarch64-containers.cpio";
const ROOTFS: &str = "rootfs-aarch64-containers.ext2";

mod client;
mod daemon;
mod docker;
mod ports;
mod signals;

thread_local! {
    static ROOT: RefCell<Option<RootImage>> = const { RefCell::new(None) };
    static DATA: RefCell<Option<RootImage>> = const { RefCell::new(None) };
    static TERMINAL: RefCell<Option<HostTerminal>> = const { RefCell::new(None) };
}

scarlet::late_initcall!(register_ethernet);
scarlet::driver_initcall!(register_hostfs);

fn register_hostfs() {
    scarlet_hosted_devices::hostfs::register();
}

fn register_ethernet() {
    let library = std::env::var_os("SCARLET_HOSTED_SLIRP")
        .or_else(|| option_env!("SCARLET_HOSTED_SLIRP").map(Into::into))
        .unwrap_or_else(|| "libslirp.0.dylib".into());
    if let Err(error) = hosted_network::attach(0, ETHERNET_IRQ, library.into()) {
        scarlet::println!("[hosted Ethernet] {}", error);
    }
}

fn populate(manager: &DeviceManager, priority: DriverPriority) {
    if priority != DriverPriority::Core {
        return;
    }
    if let Some(root) = ROOT.take() {
        let data = DATA.take();
        // Each disk's writes are made durable when a command ends and when
        // the instance powers off.
        let disks = || {
            [
                root.file().ok(),
                data.as_ref().and_then(|data| data.file().ok()),
            ]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>()
        };
        let power_disks = disks();
        let sync_disks = disks();
        let result = RootBlock::attach(root, BOOT_CPU, ROOT_IRQ).and_then(|block| {
            manager.register_device_with_name(block.name().into(), Arc::new(block));
            if let Some(data) = data {
                let block = RootBlock::attach_named(DATA_DEVICE, data, BOOT_CPU, DATA_IRQ)?;
                manager.register_device_with_name(block.name().into(), Arc::new(block));
            }
            // Commands reach the guest over the link, so the console is not
            // this terminal: what the guest writes there goes to the log.
            let console = HostTerminal::attach_log(BOOT_CPU, CONSOLE_IRQ, |result| {
                std::process::exit(i32::from(result.is_err()))
            })?;
            let link = scarlet_hosted_devices::link::attach("hostlink", BOOT_CPU, LINK_IRQ)?;
            let setup = DAEMON
                .lock()
                .unwrap()
                .take()
                .ok_or_else(|| std::io::Error::other("the daemon's setup is missing"))?;
            let daemon = daemon::start(link, &setup.socket, sync_disks, setup.page_size)?;
            docker::start(daemon, &setup.docker_socket)?;
            Ok(console)
        });
        match result {
            Ok(terminal) => {
                job::register_power(terminal.shutdown_handle(), power_disks);
                TERMINAL.set(Some(terminal));
            }
            Err(error) => {
                eprintln!("scarlet: cannot attach hosted boot devices: {error}");
                std::process::exit(1);
            }
        }
    }
}

/// Where this command's files are: the images it boots from, and its state
/// (the root disk, its lock and the log).
struct Paths {
    images: PathBuf,
    state: PathBuf,
}

impl Paths {
    fn find() -> Result<Self, String> {
        // Installed by Nix as bin/scbox beside share/scbox.
        let images = match std::env::var_os("SCBOX_IMAGES") {
            Some(images) => PathBuf::from(images),
            None => std::env::current_exe()
                .map_err(|error| format!("cannot find this program: {error}"))?
                .parent()
                .and_then(Path::parent)
                .ok_or("cannot find this program's directory")?
                .join("share/scbox"),
        };
        let state = match std::env::var_os("SCBOX_HOME") {
            Some(state) => PathBuf::from(state),
            None => PathBuf::from(std::env::var_os("HOME").ok_or("HOME is not set")?)
                .join("Library/Application Support/scbox"),
        };
        Ok(Self { images, state })
    }

    fn root(&self) -> PathBuf {
        self.state.join("root.ext2")
    }

    /// The data disk: the guest's image store, kept when the root disk is
    /// made again.
    fn data(&self) -> PathBuf {
        self.state.join("data.ext2")
    }

    /// The image the root disk was made from.
    fn origin(&self) -> PathBuf {
        self.state.join("root.origin")
    }

    /// Where the daemon listens for clients.
    fn socket(&self) -> PathBuf {
        self.socket_named("scbox.sock")
    }

    /// Where the daemon serves the Docker Engine API.
    fn docker_socket(&self) -> PathBuf {
        self.socket_named("docker.sock")
    }

    /// A socket's path must be short (`SUN_LEN`); for a long state directory,
    /// this process works in it and names the socket relative to it.
    fn socket_named(&self, name: &str) -> PathBuf {
        let path = self.state.join(name);
        if path.as_os_str().len() < 100 {
            return path;
        }
        match std::env::set_current_dir(&self.state) {
            Ok(()) => PathBuf::from(name),
            Err(_) => path,
        }
    }

    /// The daemon's process ID, while it runs.
    fn pid(&self) -> PathBuf {
        self.state.join("daemon.pid")
    }

    fn log(&self) -> PathBuf {
        self.state.join("scarlet.log")
    }
}

/// The identity of the shipped root filesystem: its resolved path, which
/// names one build in the Nix store.
fn image_identity(paths: &Paths) -> Result<String, String> {
    let rootfs = paths.images.join(ROOTFS);
    let resolved =
        fs::canonicalize(&rootfs).map_err(|error| format!("{}: {error}", rootfs.display()))?;
    Ok(resolved.to_string_lossy().into_owned())
}

/// Make the root disk from the shipped image if there is none. The disk holds
/// pulled images, so one made from another image is never replaced silently.
fn prepare_root(paths: &Paths) -> Result<(), String> {
    let identity = image_identity(paths)?;
    let root = paths.root();
    if root.exists() {
        let origin = fs::read_to_string(paths.origin()).unwrap_or_default();
        if origin.trim() != identity {
            return Err(format!(
                "the root disk {} was made from another Scarlet image\n\
                 run `scbox system reset` to start over from this one (pulled images are kept)",
                root.display()
            ));
        }
        return Ok(());
    }
    let source = paths.images.join(ROOTFS);
    let partial = paths.state.join("root.ext2.partial");
    let _ = fs::remove_file(&partial);
    clone_file(&source, &partial)?;
    let mut permissions = fs::metadata(&partial)
        .map_err(|error| error.to_string())?
        .permissions();
    std::os::unix::fs::PermissionsExt::set_mode(&mut permissions, 0o644);
    fs::set_permissions(&partial, permissions).map_err(|error| error.to_string())?;
    fs::write(paths.origin(), format!("{identity}\n")).map_err(|error| error.to_string())?;
    fs::rename(&partial, &root).map_err(|error| error.to_string())
}

/// The empty data disk scbox ships, as the blocks of it that are not zero:
/// `SPARSE01`, the disk's size (u64), then records of an offset (u64), a
/// length (u32) and that many bytes; numbers are little-endian.
const DATA_TEMPLATE: &str = "data.sparse";

/// Make the data disk from the shipped empty one if there is none. It is
/// never replaced: it holds what was pulled and made in the guest.
fn prepare_data(paths: &Paths) -> Result<(), String> {
    let data = paths.data();
    if data.exists() {
        // The guest would stop at boot, with no word here, on a disk it
        // cannot mount; a damaged one is refused before.
        return if is_ext2(&data) {
            Ok(())
        } else {
            Err(format!(
                "the data disk {} is not an ext2 filesystem; move it away to start \
                 with an empty one (pulled images are lost)",
                data.display()
            ))
        };
    }
    let template = paths.images.join(DATA_TEMPLATE);
    let bytes = fs::read(&template).map_err(|error| format!("{}: {error}", template.display()))?;
    let partial = paths.state.join("data.ext2.partial");
    let _ = fs::remove_file(&partial);
    let file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&partial)
        .map_err(|error| format!("{}: {error}", partial.display()))?;
    let result = (|| {
        use std::os::unix::fs::{FileExt, PermissionsExt};
        let (size, records) = sparse_records(&bytes)?;
        // Unwritten, the rest is a hole that reads as zeros.
        file.set_len(size).map_err(|error| error.to_string())?;
        for (offset, block) in records {
            file.write_all_at(block, offset)
                .map_err(|error| error.to_string())?;
        }
        file.set_permissions(fs::Permissions::from_mode(0o644))
            .map_err(|error| error.to_string())?;
        file.sync_all().map_err(|error| error.to_string())?;
        fs::rename(&partial, &data).map_err(|error| error.to_string())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&partial);
    }
    result.map_err(|error| format!("cannot make the data disk {}: {error}", data.display()))
}

/// Whether the disk at `path` has an ext2 superblock's magic number.
fn is_ext2(path: &Path) -> bool {
    use std::os::unix::fs::FileExt;
    let mut magic = [0u8; 2];
    File::open(path)
        .and_then(|file| file.read_exact_at(&mut magic, 1024 + 56))
        .is_ok_and(|()| magic == [0x53, 0xef])
}

/// The size of a sparse image and its (offset, bytes) records.
fn sparse_records(bytes: &[u8]) -> Result<(u64, Vec<(u64, &[u8])>), String> {
    let invalid = || String::from("the shipped data disk is damaged");
    let rest = bytes.strip_prefix(b"SPARSE01").ok_or_else(invalid)?;
    let (size, mut rest) = rest.split_first_chunk::<8>().ok_or_else(invalid)?;
    let size = u64::from_le_bytes(*size);
    let mut records = Vec::new();
    while !rest.is_empty() {
        let (offset, after) = rest.split_first_chunk::<8>().ok_or_else(invalid)?;
        let (length, after) = after.split_first_chunk::<4>().ok_or_else(invalid)?;
        let offset = u64::from_le_bytes(*offset);
        let length = u32::from_le_bytes(*length) as usize;
        if after.len() < length || offset + length as u64 > size {
            return Err(invalid());
        }
        let (block, after) = after.split_at(length);
        records.push((offset, block));
        rest = after;
    }
    Ok((size, records))
}

/// A copy-on-write clone where APFS offers one (the same volume), otherwise
/// a copy of the source's data that keeps its holes: the image is a sparse
/// 16 GiB file with about 2 GiB of data.
fn clone_file(source: &Path, target: &Path) -> Result<(), String> {
    let c = |path: &Path| std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
    // SAFETY: both paths are NUL-terminated and live for the call.
    if unsafe { libc::clonefile(c(source).as_ptr(), c(target).as_ptr(), 0) } == 0 {
        return Ok(());
    }
    sparse_copy(source, target)
        .map_err(|error| format!("cannot copy {}: {error}", source.display()))
}

fn sparse_copy(source: &Path, target: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::FileExt;
    let input = File::open(source)?;
    let output = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(target)?;
    let size = input.metadata()?.len();
    output.set_len(size)?;
    let fd = input.as_raw_fd();
    let mut buffer = vec![0u8; 1 << 20];
    let mut offset: libc::off_t = 0;
    while (offset as u64) < size {
        // SAFETY: lseek on an open descriptor.
        let data = unsafe { libc::lseek(fd, offset, libc::SEEK_DATA) };
        if data < 0 {
            // ENXIO: no data after `offset`.
            break;
        }
        // SAFETY: as above.
        let hole = unsafe { libc::lseek(fd, data, libc::SEEK_HOLE) };
        let end = if hole < 0 { size as libc::off_t } else { hole };
        let mut position = data as u64;
        while position < end as u64 {
            let length = buffer.len().min((end as u64 - position) as usize);
            input.read_exact_at(&mut buffer[..length], position)?;
            // A block of zeros inside the data stays a hole too.
            if buffer[..length].iter().any(|&byte| byte != 0) {
                output.write_all_at(&buffer[..length], position)?;
            }
            position += length as u64;
        }
        offset = end;
    }
    output.sync_all()
}

/// One command at a time owns the root disk.
fn lock(paths: &Paths) -> Result<File, String> {
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(paths.state.join("lock"))
        .map_err(|error| error.to_string())?;
    // SAFETY: the descriptor is open for the call.
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        return Err(String::from(
            "another scbox command is running; scbox runs one command at a time for now",
        ));
    }
    Ok(file)
}

/// The macOS scbox's command line: the guest's, with what concerns the host.
#[derive(Parser)]
#[command(
    name = "scbox",
    about = "Run Linux containers on this Mac, without a VM",
    arg_required_else_help = true
)]
pub(crate) struct HostCli {
    /// The page size Linux programs see: host (16 KiB, the default), or 4k
    /// for programs that assume 4 KiB pages, which then run slower. It is
    /// the daemon's: change it by stopping the daemon.
    #[arg(long, value_enum)]
    pub(crate) page_size: Option<PageSize>,
    #[command(subcommand)]
    pub(crate) command: Option<HostCommand>,
    /// Run any guest command, as `scbox -- COMMAND [ARG...]`.
    #[arg(last = true)]
    pub(crate) raw: Vec<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub(crate) enum PageSize {
    #[value(name = "4k")]
    FourKib,
    Host,
}

impl PageSize {
    fn name(self) -> &'static str {
        match self {
            Self::FourKib => "4k",
            Self::Host => "host",
        }
    }
}

#[derive(Subcommand)]
pub(crate) enum HostCommand {
    #[command(flatten)]
    Guest(scbox_cli::Command),
    /// Manage scbox's own state on this Mac.
    System {
        #[command(subcommand)]
        action: SystemAction,
    },
}

#[derive(Subcommand)]
pub(crate) enum SystemAction {
    /// Start the daemon, which runs scbox's commands in one instance.
    /// Commands start it when it is not running.
    Start,
    /// Stop the daemon and its containers.
    Stop,
    /// Tell whether the daemon runs.
    Status,
    /// Start over from a new root disk. The data disk, with pulled images,
    /// is kept.
    Reset,
    /// Run as the daemon (what `start` does in the background).
    #[command(hide = true)]
    Daemon,
}

/// Where init mounts the directories shared with the guest (hostfs).
const HOST_SHARES: &str = "/host";

/// Share the Mac directories of `-v` volumes with the guest, and name them by
/// their place in the guest instead. Other sources are left to the guest's
/// scbox, which reports what it does not support. The shares' names start
/// with `prefix` and are added to `shares`.
fn share_volumes(
    volumes: &mut [String],
    prefix: &str,
    shares: &mut Vec<String>,
) -> Result<(), String> {
    for (index, volume) in volumes.iter_mut().enumerate() {
        let Some((source, rest)) = volume.split_once(':') else {
            continue;
        };
        if !source.starts_with('/') {
            continue;
        }
        let read_only = rest.rsplit(':').next() == Some("ro") && rest.contains(':');
        let name = format!("{prefix}volume{index}");
        hostfs::add_share(&name, Path::new(source), read_only)
            .map_err(|error| format!("{source}: {error}"))?;
        shares.push(name.clone());
        *volume = format!("{HOST_SHARES}/{name}:{rest}");
    }
    Ok(())
}

/// The guest command for a command of the guest's scbox. Mac directories it
/// binds are shared under `prefix`, and their shares added to `shares`.
pub(crate) fn guest_command(
    mut command: scbox_cli::Command,
    prefix: &str,
    shares: &mut Vec<String>,
    publish: &mut Option<(String, Vec<scbox_cli::Publish>)>,
) -> Result<Vec<String>, String> {
    use scbox_cli::Command;
    // Published ports are relayed on the Mac by the daemon, to a container
    // it names. The guest publishes them too, in the instance, as it does
    // for a `scbox run -p` of its own; there the Mac's addresses mean
    // nothing, so it is given the ports alone.
    if let Command::Run {
        name,
        publish: ports,
        ..
    } = &mut command
        && !ports.is_empty()
    {
        let parsed = ports
            .iter()
            .map(|port| scbox_cli::Publish::parse(port))
            .collect::<Result<Vec<_>, _>>()?;
        let name = name
            .get_or_insert_with(|| format!("{prefix}container"))
            .clone();
        *ports = parsed
            .iter()
            .map(|port| format!("{}:{}", port.host_port, port.container_port))
            .collect();
        *publish = Some((name, parsed));
    }
    if let Command::Run {
        detach: true,
        volume,
        ..
    } = &command
        && volume.iter().any(|volume| volume.starts_with('/'))
    {
        // A share lives as long as the client's command, not the container.
        return Err(String::from(
            "a detached container cannot bind a Mac directory yet",
        ));
    }
    if let Command::Run { volume, .. } = &mut command {
        share_volumes(volume, prefix, shares)?;
    }
    let mut args = vec![String::from("scbox")];
    args.extend(command.to_args());
    Ok(args)
}

/// Send the kernel's and services' messages to the log; nothing reads this
/// daemon's standard input or output.
fn redirect_messages(paths: &Paths) -> Result<(), String> {
    let log = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(paths.log())
        .map_err(|error| format!("{}: {error}", paths.log().display()))?;
    let null = OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/null")
        .map_err(|error| format!("/dev/null: {error}"))?;
    // SAFETY: replacing standard descriptors this process owns.
    unsafe {
        if libc::dup2(null.as_raw_fd(), libc::STDIN_FILENO) < 0
            || libc::dup2(null.as_raw_fd(), libc::STDOUT_FILENO) < 0
            || libc::dup2(log.as_raw_fd(), libc::STDERR_FILENO) < 0
        {
            return Err(String::from("cannot redirect messages to the log"));
        }
    }
    Ok(())
}

/// What the daemon's instance needs once its devices are up.
struct DaemonSetup {
    socket: PathBuf,
    docker_socket: PathBuf,
    page_size: Option<PageSize>,
}

static DAEMON: std::sync::Mutex<Option<DaemonSetup>> = std::sync::Mutex::new(None);

fn boot(paths: &Paths, page_size: Option<PageSize>) -> Result<(), String> {
    let initramfs = paths.images.join(INITRAMFS);
    let image =
        fs::read(&initramfs).map_err(|error| format!("{}: {error}", initramfs.display()))?;
    if image.is_empty() {
        return Err("Empty initramfs".into());
    }
    // init mounts the directories shared with the guest at /host.
    let page_parameter = page_size.map(|size| format!("linux.page_size={}", size.name()));
    let data_device = format!("data=/dev/{DATA_DEVICE}");
    let data_directory = format!("datadir={DATA_DIRECTORY}");
    let mut extra = vec![
        "init.console=/dev/null",
        "hostfs=/host",
        &data_device,
        &data_directory,
    ];
    extra.extend(page_parameter.as_deref());
    *DAEMON.lock().unwrap() = Some(DaemonSetup {
        socket: paths.socket(),
        docker_socket: paths.docker_socket(),
        page_size,
    });
    // scbox-agent runs the clients' commands, sent over the link, until the
    // daemon stops it; then the instance powers off.
    let cmdline = job::command_line(&[OsString::from("scbox-agent")], &extra)?;
    ROOT.set(Some(RootImage::open(&paths.root()).map_err(|error| {
        format!("{}: {error}", paths.root().display())
    })?));
    DATA.set(Some(RootImage::open(&paths.data()).map_err(|error| {
        format!("{}: {error}", paths.data().display())
    })?));
    let platform = scarlet::hosted::prepare(scarlet::hosted::DEFAULT_VCPUS, RAM_BYTES)?;
    platform.boot(&image, &cmdline, scarlet::DeviceSource::Hosted(populate))
}

fn reset(paths: &Paths) -> Result<(), String> {
    for path in [paths.root(), paths.origin()] {
        match fs::remove_file(&path) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(format!("{}: {error}", path.display())),
        }
    }
    prepare_root(paths)?;
    println!("scbox: started over from a new root disk; the data disk is kept");
    Ok(())
}

/// Run as the daemon until its instance powers off.
fn daemon(paths: &Paths, page_size: Option<PageSize>) -> Result<(), String> {
    // Another daemon holds the state already.
    let Ok(_lock) = lock(paths) else {
        return Ok(());
    };
    redirect_messages(paths)?;
    prepare_root(paths)?;
    prepare_data(paths)?;
    fs::write(paths.pid(), std::process::id().to_string())
        .map_err(|error| format!("{}: {error}", paths.pid().display()))?;
    signals::catch(&daemon::STOPPING);
    // Only failures before the guest runs come back here; the instance's
    // power-off ends this process.
    let error = match boot(paths, page_size) {
        Ok(()) => String::from("the instance stopped without a status"),
        Err(error) => error,
    };
    eprintln!("scbox: {error}");
    std::process::exit(1)
}

/// A connection to the daemon, which is started when it does not run.
fn connect(paths: &Paths, page_size: Option<PageSize>) -> Result<UnixStream, String> {
    if let Ok(stream) = UnixStream::connect(paths.socket()) {
        return Ok(stream);
    }
    let exe = std::env::current_exe().map_err(|error| format!("cannot find scbox: {error}"))?;
    let mut command = std::process::Command::new(exe);
    if let Some(size) = page_size {
        command.args(["--page-size", size.name()]);
    }
    command
        .args(["system", "daemon"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    // SAFETY: setsid is async-signal-safe; the daemon leaves this terminal's
    // session, so the terminal's signals and hang-up do not reach it.
    unsafe {
        command.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    let mut child = command
        .spawn()
        .map_err(|error| format!("cannot start the scbox daemon: {error}"))?;
    let started = std::time::Instant::now();
    loop {
        if let Ok(stream) = UnixStream::connect(paths.socket()) {
            return Ok(stream);
        }
        if let Ok(Some(_)) = child.try_wait() {
            // Another daemon may have won the race; otherwise this one failed.
            if let Ok(stream) = UnixStream::connect(paths.socket()) {
                return Ok(stream);
            }
            // The daemon's last word says why.
            let log = fs::read_to_string(paths.log()).unwrap_or_default();
            let last = log
                .rfind("scbox: ")
                .map(|start| log[start + "scbox: ".len()..].trim_end());
            return Err(match last {
                Some(reason) => format!(
                    "the scbox daemon did not start: {reason}\n(see {})",
                    paths.log().display()
                ),
                None => format!(
                    "the scbox daemon did not start; see {}",
                    paths.log().display()
                ),
            });
        }
        if started.elapsed() > std::time::Duration::from_secs(30) {
            return Err(String::from("the scbox daemon did not answer"));
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}

/// Whether the daemon runs: it holds the lock while it does.
fn daemon_runs(paths: &Paths) -> bool {
    lock(paths).is_err()
}

fn stop(paths: &Paths) -> Result<(), String> {
    let Ok(mut stream) = UnixStream::connect(paths.socket()) else {
        println!("scbox: the daemon is not running");
        return Ok(());
    };
    scbox_cli::link::Frame::Stop
        .write_to(&mut stream)
        .map_err(|error| format!("cannot stop the daemon: {error}"))?;
    let started = std::time::Instant::now();
    while daemon_runs(paths) {
        if started.elapsed() > std::time::Duration::from_secs(30) {
            return Err(String::from("the scbox daemon did not stop"));
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    println!("scbox: the daemon stopped");
    Ok(())
}

fn run(cli: HostCli, args: Vec<String>) -> Result<i32, String> {
    let paths = Paths::find()?;
    fs::create_dir_all(&paths.state)
        .map_err(|error| format!("{}: {error}", paths.state.display()))?;
    match &cli.command {
        Some(HostCommand::System { action }) => {
            match action {
                SystemAction::Daemon => daemon(&paths, cli.page_size)?,
                SystemAction::Start => {
                    connect(&paths, cli.page_size)?;
                    println!("scbox: the daemon is running");
                }
                SystemAction::Stop => stop(&paths)?,
                SystemAction::Status => {
                    if daemon_runs(&paths) {
                        let pid = fs::read_to_string(paths.pid()).unwrap_or_default();
                        println!("scbox: the daemon is running (pid {})", pid.trim());
                        // The socket for `docker`: docker context create
                        // scbox --docker "host=unix://PATH".
                        println!(
                            "scbox: Docker Engine API at unix://{}",
                            paths.state.join("docker.sock").display()
                        );
                    } else {
                        println!("scbox: the daemon is not running");
                    }
                }
                SystemAction::Reset => {
                    let _lock = lock(&paths).map_err(|_| {
                        String::from("the daemon is running; stop it first (scbox system stop)")
                    })?;
                    reset(&paths)?;
                }
            }
            return Ok(0);
        }
        _ => {}
    }
    let daemon = connect(&paths, cli.page_size)?;
    client::run(daemon, args).map_err(|error| error.to_string())
}

fn main() -> ExitCode {
    let args: Vec<OsString> = std::env::args_os().skip(1).collect();
    if matches!(args.as_slice(), [command] if command == WORKER_ARG) {
        // Once confined, the worker's original stderr descriptor may be reused.
        return if run_worker().is_ok() {
            ExitCode::SUCCESS
        } else {
            ExitCode::FAILURE
        };
    }
    let cli = match HostCli::try_parse_from(
        std::iter::once(OsString::from("scbox")).chain(args.iter().cloned()),
    ) {
        Ok(cli) => cli,
        // Help and usage errors, with clap's exit status.
        Err(error) => error.exit(),
    };
    let Ok(args) = args
        .into_iter()
        .map(|argument| argument.into_string())
        .collect::<Result<Vec<_>, _>>()
    else {
        eprintln!("scbox: arguments must be UTF-8");
        return ExitCode::from(125);
    };
    // A client's signals reach its command; the daemon catches its own.
    if !matches!(
        cli.command,
        Some(HostCommand::System {
            action: SystemAction::Daemon
        })
    ) {
        signals::catch(&client::FORWARDED);
    }
    match run(cli, args) {
        Ok(status) => ExitCode::from(status.clamp(0, 255) as u8),
        Err(error) => {
            eprintln!("scbox: {error}");
            ExitCode::from(125)
        }
    }
}
