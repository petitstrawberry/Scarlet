extern crate alloc;

use alloc::sync::Arc;
use core::sync::atomic::{AtomicU32, Ordering};
use scarlet_std::handle::Handle;
use scarlet_std::hypervisor::Vcpu;
use scarlet_std::sync::Mutex;
use scarlet_std::syscall::{Syscall, syscall2, syscall3};
use scarlet_std::thread;
use scarlet_std::tty::{KeyboardMode, ReadPolicy, Terminal};

use crate::devices::uart::Ns16550a;

pub const TIMER_IRQ_TYPE: usize = 1;
pub const EXTERNAL_IRQ_TYPE: usize = 2;
const TIMEBASE_FREQ: u64 = 10_000_000;

pub struct TimerState {
    next_timer: Option<u64>,
    /// When the timer thread wakes up by itself. `None` while it is awake, as
    /// it then looks at `next_timer` again before it sleeps.
    sleeping_until: Option<u64>,
    vcpu_handle: Option<u32>,
}

/// Changes when the timer thread has to wake up early.
static WAKE: AtomicU32 = AtomicU32::new(0);

impl TimerState {
    pub fn new() -> Self {
        Self {
            next_timer: None,
            sleeping_until: None,
            vcpu_handle: None,
        }
    }

    /// Sets the time of the next timer interrupt. `u64::MAX` means none.
    pub fn set_timer(&mut self, stime_value: u64) {
        self.next_timer = (stime_value != u64::MAX).then_some(stime_value);
        if self.sleeping_until.is_some_and(|until| stime_value < until) {
            self.sleeping_until = None;
            WAKE.fetch_add(1, Ordering::Relaxed);
            // SAFETY: WAKE is an aligned word that lives forever.
            let _ = unsafe { syscall2(Syscall::FutexWake, WAKE.as_ptr() as usize, 1) };
        }
    }

    pub fn set_vcpu_handle(&mut self, handle: u32) {
        self.vcpu_handle = Some(handle);
    }

    /// Takes the vCPU to interrupt if its timer has expired. Otherwise the
    /// caller has to sleep for the returned number of nanoseconds, if any.
    fn poll(&mut self, now: u64) -> Result<Option<u32>, Option<u64>> {
        match self.next_timer {
            Some(next) if next <= now => {
                self.next_timer = None;
                self.sleeping_until = None;
                Ok(self.vcpu_handle)
            }
            next => {
                self.sleeping_until = Some(next.unwrap_or(u64::MAX));
                Err(next.map(|next| cycles_to_ns(next - now)))
            }
        }
    }
}

pub fn start_timer_thread(state: Arc<Mutex<TimerState>>) {
    thread::spawn(move || {
        timer_loop(state);
    });
}

pub fn start_uart_thread(uart: Arc<Ns16550a>, vcpu: Arc<Vcpu>) {
    thread::spawn(move || {
        uart_loop(uart, vcpu);
    });
}

fn set_raw_mode() {
    if let Ok(stdin_handle) = unsafe { Handle::from_raw(0) } {
        let terminal = Terminal::from_handle(&stdin_handle);
        let _ = terminal.set_canonical(false);
        let _ = terminal.set_echo(false);
        let _ = terminal.set_keyboard_mode(KeyboardMode::Xlate);
        let _ = terminal.set_read_policy(ReadPolicy::new(1, 0));
        core::mem::forget(stdin_handle);
    }
}

fn uart_loop(uart: Arc<Ns16550a>, vcpu: Arc<Vcpu>) {
    set_raw_mode();

    let stdin = scarlet_std::io::stdin();
    let mut buf = [0u8; 1];

    loop {
        if let Ok(1) = stdin.read(&mut buf) {
            uart.trigger_rx_with_byte(buf[0]);
            let _ = vcpu.inject_interrupt(EXTERNAL_IRQ_TYPE);
        }
    }
}

fn inject_timer_interrupt(vcpu_handle: u32) {
    const VCPU_CTL_INJECT_INTERRUPT: u32 = 0x04;
    // SAFETY: This fixed vCPU timer-interrupt control takes only scalar
    // handle and interrupt values, with no userspace pointer.
    let _ = unsafe {
        syscall3(
            Syscall::HandleControl,
            vcpu_handle as usize,
            VCPU_CTL_INJECT_INTERRUPT as usize,
            TIMER_IRQ_TYPE,
        )
    };
}

fn timer_loop(state: Arc<Mutex<TimerState>>) {
    loop {
        let mut state = state.lock();
        match state.poll(read_time()) {
            // Still under the lock, so that a guest that sets its timer now
            // clears this interrupt and not the next one.
            Ok(vcpu) => {
                if let Some(handle) = vcpu {
                    inject_timer_interrupt(handle);
                }
            }
            Err(timeout_ns) => {
                let wake = WAKE.load(Ordering::Relaxed);
                drop(state);
                // SAFETY: WAKE is an aligned word that lives forever. The call
                // returns at once if it has changed since.
                let _ = unsafe {
                    syscall3(
                        Syscall::FutexWait,
                        WAKE.as_ptr() as usize,
                        wake as usize,
                        timeout_ns.map_or(usize::MAX, |ns| ns as usize),
                    )
                };
            }
        }
    }
}

fn read_time() -> u64 {
    let time: u64;
    unsafe {
        core::arch::asm!(
            "rdtime {0}",
            out(reg) time,
            options(nostack)
        );
    }
    time
}

/// Rounds up, so that a sleep does not end just before the deadline. The
/// largest value means no timeout to the kernel.
fn cycles_to_ns(cycles: u64) -> u64 {
    let ns = (u128::from(cycles) * 1_000_000_000).div_ceil(u128::from(TIMEBASE_FREQ));
    ns.min(u128::from(u64::MAX - 1)) as u64
}
