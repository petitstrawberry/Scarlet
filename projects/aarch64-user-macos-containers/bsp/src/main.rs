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
    io::Write,
    os::fd::{AsRawFd, FromRawFd},
    os::unix::ffi::OsStrExt,
    path::{Path, PathBuf},
    process::ExitCode,
    sync::Arc,
};

const BOOT_CPU: CpuId = 0;
const ROOT_IRQ: InterruptId = 16;
const CONSOLE_IRQ: InterruptId = 17;
const LINK_IRQ: InterruptId = 18;
const ETHERNET_IRQ: InterruptId = 19;
const RAM_BYTES: usize = 4 * 1024 * 1024 * 1024;

const INITRAMFS: &str = "initramfs-aarch64-containers.cpio";
const ROOTFS: &str = "rootfs-aarch64-containers.ext2";

mod session;

/// The guest command the link's session runs once the instance is up.
static COMMAND: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

thread_local! {
    static ROOT: RefCell<Option<RootImage>> = const { RefCell::new(None) };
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
        let root_file = root.file().ok();
        let result = RootBlock::attach(root, BOOT_CPU, ROOT_IRQ).and_then(|block| {
            manager.register_device_with_name(block.name().into(), Arc::new(block));
            // Commands reach the guest over the link, so the console is not
            // this terminal: what the guest writes there goes to the log.
            let console = HostTerminal::attach_log(BOOT_CPU, CONSOLE_IRQ, |result| {
                std::process::exit(i32::from(result.is_err()))
            })?;
            let link = scarlet_hosted_devices::link::attach("hostlink", BOOT_CPU, LINK_IRQ)?;
            session::start(link, std::mem::take(&mut *COMMAND.lock().unwrap()))?;
            Ok(console)
        });
        match result {
            Ok(terminal) => {
                let console = terminal.shutdown_handle();
                let restore = Box::new(move || {
                    session::restore_terminal();
                    console();
                });
                job::register_power(restore, root_file);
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

    /// The image the root disk was made from.
    fn origin(&self) -> PathBuf {
        self.state.join("root.origin")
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
                 run `scbox system reset` to start over from this one (pulled images are lost)",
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
struct HostCli {
    /// The page size Linux programs see: host (16 KiB, the default), or 4k
    /// for programs that assume 4 KiB pages, which then run slower.
    #[arg(long, value_enum)]
    page_size: Option<PageSize>,
    #[command(subcommand)]
    command: Option<HostCommand>,
    /// Run any guest command, as `scbox -- COMMAND [ARG...]`.
    #[arg(last = true)]
    raw: Vec<String>,
}

#[derive(Clone, Copy, ValueEnum)]
enum PageSize {
    #[value(name = "4k")]
    FourKib,
    Host,
}

#[derive(Subcommand)]
enum HostCommand {
    #[command(flatten)]
    Guest(scbox_cli::Command),
    /// Manage scbox's own state on this Mac.
    System {
        #[command(subcommand)]
        action: SystemAction,
    },
}

#[derive(Subcommand)]
enum SystemAction {
    /// Start over from a new root disk; pulled images are lost.
    Reset,
}

/// Where init mounts the directories shared with the guest (hostfs).
const HOST_SHARES: &str = "/host";

/// Share the Mac directories of `-v` volumes with the guest, and name them by
/// their place in the guest instead. Other sources are left to the guest's
/// scbox, which reports what it does not support.
fn share_volumes(volumes: &mut [String]) -> Result<(), String> {
    for (index, volume) in volumes.iter_mut().enumerate() {
        let Some((source, rest)) = volume.split_once(':') else {
            continue;
        };
        if !source.starts_with('/') {
            continue;
        }
        let read_only = rest.rsplit(':').next() == Some("ro") && rest.contains(':');
        let name = format!("volume{index}");
        hostfs::add_share(&name, Path::new(source), read_only)
            .map_err(|error| format!("{source}: {error}"))?;
        *volume = format!("{HOST_SHARES}/{name}:{rest}");
    }
    Ok(())
}

/// The guest command for a command of the guest's scbox.
fn guest_command(mut command: scbox_cli::Command) -> Result<Vec<OsString>, String> {
    use scbox_cli::Command;
    // Each command is an instance of its own, so nothing outlives it.
    let outlives = match &command {
        Command::Ps => Some("ps"),
        Command::Stop { .. } => Some("stop"),
        Command::Rm { .. } => Some("rm"),
        Command::Run { detach: true, .. } => Some("run --detach"),
        _ => None,
    };
    if let Some(command) = outlives {
        return Err(format!(
            "`scbox {command}` needs containers that outlive a command, which this scbox \
             does not keep yet: each command runs in an instance of its own"
        ));
    }
    if let Command::Run { volume, .. } = &mut command {
        share_volumes(volume)?;
    }
    let mut args = vec![OsString::from("scbox")];
    args.extend(command.to_args().into_iter().map(OsString::from));
    Ok(args)
}

/// Keep the terminal for the guest: the kernel's messages go to the log.
/// Returns this program's own stderr, for its errors.
fn redirect_messages(paths: &Paths) -> Result<File, String> {
    let log = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(paths.log())
        .map_err(|error| format!("{}: {error}", paths.log().display()))?;
    // SAFETY: duplicating and replacing standard descriptors this process owns.
    unsafe {
        let own = libc::dup(libc::STDERR_FILENO);
        if own < 0 || libc::dup2(log.as_raw_fd(), libc::STDERR_FILENO) < 0 {
            return Err(String::from("cannot redirect messages to the log"));
        }
        // The guest command's standard error is this process's original one.
        session::set_error_output(libc::dup(own));
        Ok(File::from_raw_fd(own))
    }
}

fn boot(paths: &Paths, command: &[OsString], parameters: &[String]) -> Result<(), String> {
    let initramfs = paths.images.join(INITRAMFS);
    let image =
        fs::read(&initramfs).map_err(|error| format!("{}: {error}", initramfs.display()))?;
    if image.is_empty() {
        return Err("Empty initramfs".into());
    }
    // init mounts the directories shared with the guest at /host.
    let mut extra = vec!["init.console=/dev/null", "hostfs=/host"];
    extra.extend(parameters.iter().map(String::as_str));
    // scbox-agent runs the command, sent over the link, and powers the
    // instance off with its status.
    *COMMAND.lock().unwrap() = command
        .iter()
        .map(|argument| {
            argument
                .to_str()
                .map(str::to_owned)
                .ok_or_else(|| String::from("arguments must be UTF-8"))
        })
        .collect::<Result<_, _>>()?;
    let agent = [OsString::from("scbox-agent"), OsString::from("--once")];
    let cmdline = job::command_line(&agent, &extra)?;
    ROOT.set(Some(RootImage::open(&paths.root()).map_err(|error| {
        format!("{}: {error}", paths.root().display())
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
    println!("scbox: started over from a new root disk");
    Ok(())
}

fn run(cli: HostCli) -> Result<(), String> {
    let paths = Paths::find()?;
    fs::create_dir_all(&paths.state)
        .map_err(|error| format!("{}: {error}", paths.state.display()))?;
    let _lock = lock(&paths)?;
    let parameters: Vec<String> = cli
        .page_size
        .map(|size| match size {
            PageSize::FourKib => String::from("linux.page_size=4k"),
            PageSize::Host => String::from("linux.page_size=host"),
        })
        .into_iter()
        .collect();
    let command = match cli.command {
        Some(HostCommand::System {
            action: SystemAction::Reset,
        }) => return reset(&paths),
        Some(HostCommand::Guest(command)) => guest_command(command)?,
        None => cli.raw.into_iter().map(OsString::from).collect(),
    };
    prepare_root(&paths)?;
    let mut own_stderr = redirect_messages(&paths)?;
    // Only failures before the guest runs come back here; the guest ends this
    // process when its command exits.
    let error = match boot(&paths, &command, &parameters) {
        Ok(()) => String::from("the instance stopped without a status"),
        Err(error) => error,
    };
    let _ = writeln!(
        own_stderr,
        "scbox: {error}\nscbox: see {}",
        paths.log().display()
    );
    std::process::exit(1)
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
    // Signals for this process reach the guest command instead.
    session::catch_forwarded_signals();
    let cli = match HostCli::try_parse_from(std::iter::once(OsString::from("scbox")).chain(args)) {
        Ok(cli) => cli,
        // Help and usage errors, with clap's exit status.
        Err(error) => error.exit(),
    };
    match run(cli) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("scbox: {error}");
            ExitCode::FAILURE
        }
    }
}
