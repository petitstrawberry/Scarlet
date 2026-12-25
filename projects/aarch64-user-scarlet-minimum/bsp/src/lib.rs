//! Scarlet as a program on AArch64 Scarlet.

#[cfg(not(all(target_arch = "aarch64", target_os = "scarlet")))]
compile_error!("This BSP requires AArch64 Scarlet");

use scarlet::{
    device::{
        Device,
        manager::{DeviceManager, DriverPriority},
    },
    interrupt::{CpuId, InterruptId},
};
use scarlet_hosted_devices::{
    block::RootBlock, job, root_image::RootImage, terminal::HostTerminal,
};
use std::{cell::RefCell, env, ffi::OsString, fs, io, path::Path, process::ExitCode, sync::Arc};

const BOOT_CPU: CpuId = 0;
const ROOT_IRQ: InterruptId = 16;
const CONSOLE_IRQ: InterruptId = 17;
const DEFAULT_RAM_MIB: usize = 256;
const OPTIONS: &str = "[--cpus N] [--memory MIB]";
const OPERANDS: &str = "INITRAMFS ROOTFS [COMMAND [ARGUMENT...]]";

/// The host half of a display. It gets the size asked for with `--size`.
pub type OpenDisplay = fn(Option<(u32, u32)>) -> io::Result<AttachDisplay>;
/// Registers the display's devices. Calling the second argument stops the
/// instance.
pub type AttachDisplay =
    Box<dyn FnOnce(&DeviceManager, Box<dyn FnOnce() + Send>) -> io::Result<()>>;

thread_local! {
    static ROOT: RefCell<Option<RootImage>> = const { RefCell::new(None) };
    static DISPLAY: RefCell<Option<AttachDisplay>> = const { RefCell::new(None) };
    static TERMINAL: RefCell<Option<HostTerminal>> = const { RefCell::new(None) };
}

fn populate(manager: &DeviceManager, priority: DriverPriority) {
    if priority != DriverPriority::Core {
        return;
    }
    let Some(root) = ROOT.take() else {
        return;
    };
    let attach = || {
        let disk = root.file()?;
        let block = RootBlock::attach(root, BOOT_CPU, ROOT_IRQ)?;
        manager.register_device_with_name(block.name().into(), Arc::new(block));
        let terminal = HostTerminal::attach_console(BOOT_CPU, CONSOLE_IRQ, |result| {
            if let Err(error) = result {
                eprintln!("scarlet: cannot restore host terminal: {error}");
                std::process::exit(1);
            }
            std::process::exit(0);
        })?;
        job::register_power(terminal.shutdown_handle(), vec![disk]);
        if let Some(attach) = DISPLAY.take() {
            let restore_terminal = terminal.shutdown_handle();
            attach(
                manager,
                Box::new(move || {
                    restore_terminal();
                    std::process::exit(0);
                }),
            )?;
        }
        io::Result::Ok(terminal)
    };
    match attach() {
        Ok(terminal) => TERMINAL.set(Some(terminal)),
        Err(error) => {
            eprintln!("scarlet: cannot attach hosted boot devices: {error}");
            std::process::exit(1);
        }
    }
}

struct Options {
    cpus: usize,
    ram_mib: usize,
    size: Option<(u32, u32)>,
    initramfs: OsString,
    rootfs: OsString,
    job: Vec<OsString>,
}

fn options(display: bool) -> Option<Options> {
    let mut arguments = env::args_os().skip(1).peekable();
    let (mut cpus, mut ram_mib) = (scarlet::hosted::DEFAULT_VCPUS, DEFAULT_RAM_MIB);
    let mut size = None;
    while let Some(option) = arguments.next_if(|argument| {
        matches!(argument.to_str(), Some("--cpus" | "--memory"))
            || (display && argument == "--size")
    }) {
        let value = arguments.next()?;
        let value = value.to_str()?;
        match option.to_str()? {
            "--cpus" => cpus = value.parse().ok()?,
            "--memory" => ram_mib = value.parse().ok()?,
            _ => {
                let (width, height) = value.split_once('x')?;
                size = Some((width.parse().ok()?, height.parse().ok()?));
            }
        }
    }
    Some(Options {
        cpus,
        ram_mib,
        size,
        initramfs: arguments.next()?,
        rootfs: arguments.next()?,
        job: arguments.collect(),
    })
}

fn boot(options: Options, display: Option<OpenDisplay>) -> Result<(), String> {
    let (initramfs, rootfs) = (Path::new(&options.initramfs), Path::new(&options.rootfs));
    let command_line = job::command_line(&options.job, &[])?;
    let ram_bytes = options
        .ram_mib
        .checked_mul(1024 * 1024)
        .ok_or("The memory size is too large")?;
    let image = fs::read(initramfs).map_err(|error| format!("{}: {error}", initramfs.display()))?;
    if image.is_empty() {
        return Err("Empty initramfs".into());
    }
    ROOT.set(Some(
        RootImage::open(rootfs).map_err(|error| format!("{}: {error}", rootfs.display()))?,
    ));
    if let Some(open) = display {
        DISPLAY.set(Some(open(options.size).map_err(|error| error.to_string())?));
    }
    let platform = scarlet::hosted::prepare(options.cpus, ram_bytes)?;
    platform.boot(
        &image,
        &command_line,
        scarlet::DeviceSource::Hosted(populate),
    )
}

/// Boot what the command line names, with the display that `display` opens.
pub fn run(display: Option<OpenDisplay>) -> ExitCode {
    let result = match options(display.is_some()) {
        Some(options) => boot(options, display),
        None => {
            let size = if display.is_some() {
                " [--size WIDTHxHEIGHT]"
            } else {
                ""
            };
            Err(format!("usage: scarlet {OPTIONS}{size} {OPERANDS}"))
        }
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("scarlet: {error}");
            ExitCode::FAILURE
        }
    }
}
