//! A 16550A UART, whose registers are bytes next to each other.
//!
//! Its line is infinitely fast: what the guest transmits is gone at once, and the
//! next byte that it receives is there as soon as it has read the last one.

use alloc::collections::VecDeque;
use alloc::sync::Arc;
use scarlet_std::sync::Mutex;

use crate::console::Console;
use crate::device::{IrqLine, MmioDevice};

pub const SIZE: u64 = 0x100;
/// The input clock in Hz, which the guest divides for the baud rate.
pub const CLOCK: u32 = 3_686_400;

mod register {
    /// Receive and transmit, or the low byte of the divisor.
    pub const DATA: u64 = 0;
    /// Interrupt enable, or the high byte of the divisor.
    pub const INTERRUPT_ENABLE: u64 = 1;
    /// Interrupt identification when read, FIFO control when written.
    pub const INTERRUPT_ID: u64 = 2;
    pub const LINE_CONTROL: u64 = 3;
    pub const MODEM_CONTROL: u64 = 4;
    pub const LINE_STATUS: u64 = 5;
    pub const MODEM_STATUS: u64 = 6;
    pub const SCRATCH: u64 = 7;
}

const ENABLE_RECEIVE: u8 = 1 << 0;
const ENABLE_TRANSMIT: u8 = 1 << 1;

const ID_NONE: u8 = 0x1;
const ID_TRANSMIT: u8 = 0x2;
const ID_RECEIVE: u8 = 0x4;
const ID_FIFO: u8 = 0xc0;

const FIFO_ENABLE: u8 = 1 << 0;
const FIFO_CLEAR_RECEIVE: u8 = 1 << 1;

const LINE_DIVISOR_ACCESS: u8 = 1 << 7;
const LINE_DATA_READY: u8 = 1 << 0;
const LINE_TRANSMIT_EMPTY: u8 = 1 << 5 | 1 << 6;

const MODEM_LOOPBACK: u8 = 1 << 4;
/// Carrier detected, data set ready, clear to send.
const MODEM_CONNECTED: u8 = 0xb0;

#[derive(Default)]
struct State {
    interrupt_enable: u8,
    fifo: bool,
    line_control: u8,
    modem_control: u8,
    scratch: u8,
    divisor: [u8; 2],
    /// Whether the guest has not been told yet that the transmitter is empty.
    transmit_interrupt: bool,
    /// What the guest sent to itself.
    loopback: VecDeque<u8>,
}

pub struct Uart {
    /// The input is that of another device if this is not the console.
    receives: bool,
    console: Arc<Console>,
    irq: IrqLine,
    state: Mutex<State>,
}

impl Uart {
    pub fn new(console: Arc<Console>, receives: bool, irq: IrqLine) -> Self {
        Self {
            receives,
            console,
            irq,
            state: Mutex::new(State::default()),
        }
    }

    /// Tell the guest about new input.
    pub fn receive(&self) {
        self.update_interrupt(&self.state.lock());
    }

    fn has_data(&self, state: &State) -> bool {
        if state.modem_control & MODEM_LOOPBACK != 0 {
            return !state.loopback.is_empty();
        }
        self.receives && self.console.has_input()
    }

    fn take_data(&self, state: &mut State) -> u8 {
        if state.modem_control & MODEM_LOOPBACK != 0 {
            return state.loopback.pop_front().unwrap_or(0);
        }
        let mut byte = [0];
        if self.receives {
            self.console.read(&mut byte);
        }
        byte[0]
    }

    /// The most urgent interrupt that the guest wants.
    fn interrupt(&self, state: &State) -> u8 {
        if state.interrupt_enable & ENABLE_RECEIVE != 0 && self.has_data(state) {
            ID_RECEIVE
        } else if state.interrupt_enable & ENABLE_TRANSMIT != 0 && state.transmit_interrupt {
            ID_TRANSMIT
        } else {
            ID_NONE
        }
    }

    fn update_interrupt(&self, state: &State) {
        self.irq.set(self.interrupt(state) != ID_NONE);
    }

    fn read_register(&self, state: &mut State, offset: u64) -> u8 {
        let divisor = state.line_control & LINE_DIVISOR_ACCESS != 0;
        match offset {
            register::DATA if divisor => state.divisor[0],
            register::DATA => self.take_data(state),
            register::INTERRUPT_ENABLE if divisor => state.divisor[1],
            register::INTERRUPT_ENABLE => state.interrupt_enable,
            register::INTERRUPT_ID => {
                let id = self.interrupt(state);
                if id == ID_TRANSMIT {
                    state.transmit_interrupt = false;
                }
                id | if state.fifo { ID_FIFO } else { 0 }
            }
            register::LINE_CONTROL => state.line_control,
            register::MODEM_CONTROL => state.modem_control,
            register::LINE_STATUS => {
                let ready = self.has_data(state);
                LINE_TRANSMIT_EMPTY | if ready { LINE_DATA_READY } else { 0 }
            }
            register::MODEM_STATUS if state.modem_control & MODEM_LOOPBACK != 0 => {
                // The outputs DTR, RTS, OUT1, OUT2 are the inputs DSR, CTS, RI, DCD.
                let outputs = state.modem_control;
                (outputs & 0x1) << 5 | (outputs & 0x2) << 3 | (outputs & 0xc) << 4
            }
            register::MODEM_STATUS => MODEM_CONNECTED,
            register::SCRATCH => state.scratch,
            _ => 0,
        }
    }

    fn write_register(&self, state: &mut State, offset: u64, value: u8) {
        let divisor = state.line_control & LINE_DIVISOR_ACCESS != 0;
        match offset {
            register::DATA if divisor => state.divisor[0] = value,
            register::DATA => {
                if state.modem_control & MODEM_LOOPBACK != 0 {
                    state.loopback.push_back(value);
                    // Nothing longer is in a FIFO.
                    state.loopback.truncate(16);
                } else {
                    self.console.write(&[value]);
                }
                state.transmit_interrupt = true;
            }
            register::INTERRUPT_ENABLE if divisor => state.divisor[1] = value,
            register::INTERRUPT_ENABLE => {
                if value & !state.interrupt_enable & ENABLE_TRANSMIT != 0 {
                    state.transmit_interrupt = true;
                }
                state.interrupt_enable = value & 0xf;
            }
            register::INTERRUPT_ID => {
                state.fifo = value & FIFO_ENABLE != 0;
                if value & FIFO_CLEAR_RECEIVE != 0 {
                    state.loopback.clear();
                }
            }
            register::LINE_CONTROL => state.line_control = value,
            register::MODEM_CONTROL => state.modem_control = value & 0x1f,
            register::SCRATCH => state.scratch = value,
            _ => {}
        }
    }
}

impl MmioDevice for Uart {
    fn read(&self, offset: u64, _size: u8) -> u64 {
        let mut state = self.state.lock();
        let value = self.read_register(&mut state, offset);
        self.update_interrupt(&state);
        value.into()
    }

    fn write(&self, offset: u64, _size: u8, data: u64) {
        let mut state = self.state.lock();
        self.write_register(&mut state, offset, data as u8);
        self.update_interrupt(&state);
    }
}
