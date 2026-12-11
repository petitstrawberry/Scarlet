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
//! scbox -- COMMAND [ARG...]      run any guest command the same way
//! scbox system reset             start over from a new root disk
//! ```

use scarlet::{
    device::{
        Device,
        manager::{DeviceManager, DriverPriority},
    },
    interrupt::{CpuId, InterruptId},
};
use scarlet_hosted_devices::{
    block::RootBlock, job, network as hosted_network, root_image::RootImage, terminal::HostTerminal,
};
use scarlet_hosted_runtime::worker::{WORKER_ARG, run_worker};
use std::{
    cell::RefCell,
    ffi::{OsStr, OsString},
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
const ETHERNET_IRQ: InterruptId = 19;
const RAM_BYTES: usize = 4 * 1024 * 1024 * 1024;

const INITRAMFS: &str = "initramfs-aarch64-containers.cpio";
const ROOTFS: &str = "rootfs-aarch64-containers.ext2";

thread_local! {
    static ROOT: RefCell<Option<RootImage>> = const { RefCell::new(None) };
    static TERMINAL: RefCell<Option<HostTerminal>> = const { RefCell::new(None) };
}

scarlet::late_initcall!(register_ethernet);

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
        let result = RootBlock::attach(root, BOOT_CPU, ROOT_IRQ).and_then(|block| {
            manager.register_device_with_name(block.name().into(), Arc::new(block));
            HostTerminal::attach_console(BOOT_CPU, CONSOLE_IRQ, |result| {
                std::process::exit(i32::from(result.is_err()))
            })
        });
        match result {
            Ok(terminal) => {
                job::register_power(terminal.shutdown_handle());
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

/// A copy-on-write clone where APFS offers one, otherwise a copy.
fn clone_file(source: &Path, target: &Path) -> Result<(), String> {
    let c = |path: &Path| std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
    // SAFETY: both paths are NUL-terminated and live for the call.
    if unsafe { libc::clonefile(c(source).as_ptr(), c(target).as_ptr(), 0) } == 0 {
        return Ok(());
    }
    fs::copy(source, target)
        .map(|_| ())
        .map_err(|error| format!("cannot copy {}: {error}", source.display()))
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

/// The guest command for these arguments, or None when this program handles
/// them itself.
fn guest_command(args: &[OsString]) -> Result<Vec<OsString>, String> {
    if args.first().is_some_and(|arg| arg == "--") {
        if args.len() == 1 {
            return Err(String::from("-- takes a command"));
        }
        return Ok(args[1..].to_vec());
    }
    // Each command is an instance of its own, so nothing outlives it.
    let subcommand = args.first().and_then(|arg| arg.to_str()).unwrap_or("");
    match subcommand {
        "ps" | "stop" | "rm" => {
            return Err(format!(
                "`scbox {subcommand}` needs containers that outlive a command, which this \
                 scbox does not keep yet: each command runs in an instance of its own"
            ));
        }
        "run" if detaches(&args[1..]) => {
            return Err(String::from(
                "`scbox run --detach` needs containers that outlive a command, which this \
                 scbox does not keep yet: each command runs in an instance of its own",
            ));
        }
        _ => {}
    }
    let mut command = vec![OsString::from("scbox")];
    command.extend_from_slice(args);
    Ok(command)
}

/// Whether `scbox run` options, before the image, ask to detach.
fn detaches(run: &[OsString]) -> bool {
    let mut options = run.iter().filter_map(|arg| arg.to_str());
    while let Some(option) = options.next() {
        match option {
            "-d" | "--detach" => return true,
            // Options that take a value.
            "--name" => {
                options.next();
            }
            _ if option.starts_with("--") => {}
            _ if option.starts_with('-') && option.len() > 1 => {
                if option[1..].contains('d') {
                    return true;
                }
            }
            // The image: the rest is the container's command.
            _ => return false,
        }
    }
    false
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
        Ok(File::from_raw_fd(own))
    }
}

fn boot(paths: &Paths, command: &[OsString]) -> Result<(), String> {
    let initramfs = paths.images.join(INITRAMFS);
    let image =
        fs::read(&initramfs).map_err(|error| format!("{}: {error}", initramfs.display()))?;
    if image.is_empty() {
        return Err("Empty initramfs".into());
    }
    let cmdline = job::command_line(command, &["init.console=/dev/null"])?;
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

fn run(args: &[OsString]) -> Result<(), String> {
    let paths = Paths::find()?;
    fs::create_dir_all(&paths.state)
        .map_err(|error| format!("{}: {error}", paths.state.display()))?;
    let _lock = lock(&paths)?;
    if args == [OsStr::new("system"), OsStr::new("reset")] {
        return reset(&paths);
    }
    let command = guest_command(args)?;
    prepare_root(&paths)?;
    let mut own_stderr = redirect_messages(&paths)?;
    // Only failures before the guest runs come back here; the guest ends this
    // process when its command exits.
    let error = match boot(&paths, &command) {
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
    match run(&args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("scbox: {error}");
            ExitCode::FAILURE
        }
    }
}
