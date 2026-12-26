//! Scarlet in a window of AArch64 Scarlet.
use scarlet_aarch64_user_scarlet_minimum_bsp::{AttachDisplay, run};
use scarlet_hosted_devices::sws::Window;
use std::{io, process::ExitCode};

const INPUT_IRQ: u32 = 21;
const GPU_IRQ: u32 = 22;

fn open_window(size: Option<(u32, u32)>) -> io::Result<AttachDisplay> {
    let window = Window::open(size)?;
    Ok(Box::new(move |manager, stop| {
        window.register(manager, INPUT_IRQ, GPU_IRQ, stop)
    }))
}

fn main() -> ExitCode {
    run(Some(open_window))
}
