//! The terminal of U-SHV, which the console of the guest uses.

use alloc::collections::VecDeque;
use alloc::sync::Arc;
use core::time::Duration;
use scarlet_std::handle::Handle;
use scarlet_std::io;
use scarlet_std::sync::Mutex;
use scarlet_std::thread;
use scarlet_std::tty::{KeyboardMode, ReadPolicy, Terminal, TerminalSettings};

/// Ctrl-A, after which a key is for U-SHV.
const ESCAPE: u8 = 0x01;
/// The input that waits for the guest, before U-SHV stops reading more.
const CAPACITY: usize = 4096;

pub struct Console {
    input: Mutex<VecDeque<u8>>,
    /// How the terminal was before.
    settings: Mutex<Option<TerminalSettings>>,
}

/// Use the terminal at the standard input, which stays open.
fn with_terminal<T>(action: impl FnOnce(&Terminal<'_>) -> io::Result<T>) -> Option<T> {
    // SAFETY: the handle is not closed, as it is forgotten below.
    let handle = unsafe { Handle::from_raw(0) }.ok()?;
    let result = action(&Terminal::from_handle(&handle)).ok();
    core::mem::forget(handle);
    result
}

impl Console {
    pub fn new() -> Self {
        Self {
            input: Mutex::new(VecDeque::new()),
            settings: Mutex::new(None),
        }
    }

    pub fn has_input(&self) -> bool {
        !self.input.lock().is_empty()
    }

    pub fn read(&self, data: &mut [u8]) -> usize {
        let mut input = self.input.lock();
        let count = data.len().min(input.len());
        for (byte, next) in data.iter_mut().zip(input.drain(..count)) {
            *byte = next;
        }
        count
    }

    pub fn write(&self, data: &[u8]) {
        // The guest runs on, even if nobody sees its output.
        let _ = io::stdout().write_all(data);
    }

    /// Pass each key on to the guest, telling the device behind `notify` about
    /// it. `quit` is called when the user wants to end the guest.
    pub fn start_input(
        self: &Arc<Self>,
        notify: impl Fn() + Send + 'static,
        quit: impl Fn() + Send + 'static,
    ) {
        // The standard input may also be a file or a pipe.
        *self.settings.lock() = with_terminal(|terminal| {
            let settings = terminal.settings()?;
            terminal.apply_settings(TerminalSettings {
                echo: false,
                canonical: false,
                signal_chars: false,
                crnl_input: false,
                extended_input: false,
                keyboard_mode: KeyboardMode::Xlate,
                read_policy: ReadPolicy::new(1, 0),
                ..settings
            })?;
            Ok(settings)
        });
        let console = Arc::clone(self);
        thread::spawn(move || {
            let mut escaped = false;
            let mut buffer = [0; 64];
            while let Ok(count @ 1..) = io::stdin().read(&mut buffer) {
                for key in &buffer[..count] {
                    match (core::mem::take(&mut escaped), *key) {
                        (false, ESCAPE) => escaped = true,
                        (true, b'x') => quit(),
                        (_, key) => console.input.lock().push_back(key),
                    }
                }
                notify();
                while console.input.lock().len() > CAPACITY {
                    thread::sleep(Duration::from_millis(10));
                }
            }
        });
    }

    /// Give the terminal back.
    pub fn restore(&self) {
        if let Some(settings) = self.settings.lock().take() {
            with_terminal(|terminal| terminal.apply_settings(settings));
        }
    }
}
