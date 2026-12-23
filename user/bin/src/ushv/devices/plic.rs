//! The platform-level interrupt controller of RISC-V, with the register layout
//! of SiFive's.
//!
//! Each hart has a context for machine mode, which no guest runs in, and one for
//! supervisor mode, whose output is the external interrupt of the vCPU.

use alloc::sync::Arc;
use alloc::vec::Vec;
use scarlet_std::sync::Mutex;

use crate::device::{IrqLine, IrqSink, MmioDevice};

/// Sources 1 to 63: source 0 means that there is none.
pub const SOURCES: usize = 64;
pub const SIZE: u64 = 0x60_0000;

const PRIORITY_MASK: u32 = 0x7;

const PENDING: u64 = 0x1000;
const ENABLE: u64 = 0x2000;
const ENABLE_STRIDE: u64 = 0x80;
const CONTEXTS: u64 = 0x20_0000;
const CONTEXT_STRIDE: u64 = 0x1000;
const CONTEXT_THRESHOLD: u64 = 0x0;
const CONTEXT_CLAIM: u64 = 0x4;

struct Context {
    enabled: u64,
    threshold: u32,
    output: Option<IrqLine>,
    /// What the output was last set to.
    level: bool,
}

struct State {
    priority: [u32; SOURCES],
    /// The inputs that are high.
    levels: u64,
    /// The sources between claim and completion, which do not interrupt.
    claimed: u64,
    contexts: Vec<Context>,
}

impl State {
    fn pending(&self) -> u64 {
        self.levels & !self.claimed
    }

    /// The source with the highest priority that interrupts a context, or 0. Of
    /// equal ones, it is the first.
    fn best(&self, context: &Context) -> usize {
        let candidates = self.pending() & context.enabled;
        (1..SOURCES)
            .filter(|&source| candidates & 1 << source != 0)
            .filter(|&source| self.priority[source] > context.threshold)
            .min_by_key(|&source| u32::MAX - self.priority[source])
            .unwrap_or(0)
    }

    fn update(&mut self) {
        for index in 0..self.contexts.len() {
            let level = self.best(&self.contexts[index]) != 0;
            let context = &mut self.contexts[index];
            if context.level != level {
                context.level = level;
                if let Some(output) = &context.output {
                    output.set(level);
                }
            }
        }
    }
}

pub struct Plic(Mutex<State>);

struct Input {
    plic: Arc<Plic>,
    source: u32,
}

impl IrqSink for Input {
    fn set_level(&self, level: bool) {
        let mut state = self.plic.0.lock();
        let levels = state.levels & !(1 << self.source) | u64::from(level) << self.source;
        if levels != state.levels {
            state.levels = levels;
            state.update();
        }
    }
}

impl Plic {
    /// `outputs` are the external interrupts of the harts.
    pub fn new(outputs: impl Iterator<Item = IrqLine>) -> Self {
        let context = |output| Context {
            enabled: 0,
            threshold: 0,
            output,
            level: false,
        };
        Self(Mutex::new(State {
            priority: [0; SOURCES],
            levels: 0,
            claimed: 0,
            contexts: outputs
                .flat_map(|output| [context(None), context(Some(output))])
                .collect(),
        }))
    }

    pub fn input(self: &Arc<Self>, source: u32) -> IrqLine {
        assert!((1..SOURCES as u32).contains(&source));
        IrqLine::new(Input {
            plic: Arc::clone(self),
            source,
        })
    }
}

/// A context and the register in it.
fn split(offset: u64, stride: u64) -> (usize, u64) {
    ((offset / stride) as usize, offset % stride)
}

/// Which bits a 32-bit register of a bitmap covers.
fn shift(offset: u64) -> Option<u32> {
    (offset < SOURCES as u64 / 8).then_some(offset as u32 / 4 * 32)
}

impl MmioDevice for Plic {
    fn read(&self, offset: u64, size: u8) -> u64 {
        if size != 4 {
            return 0;
        }
        let mut state = self.0.lock();
        let bits = |bitmap: u64, offset| shift(offset).map_or(0, |shift| (bitmap >> shift) as u32);
        let value = match offset {
            CONTEXTS.. => {
                let (index, register) = split(offset - CONTEXTS, CONTEXT_STRIDE);
                let Some(context) = state.contexts.get(index) else {
                    return 0;
                };
                match register {
                    CONTEXT_THRESHOLD => context.threshold,
                    CONTEXT_CLAIM => {
                        let source = state.best(context);
                        if source != 0 {
                            state.claimed |= 1 << source;
                            state.update();
                        }
                        source as u32
                    }
                    _ => 0,
                }
            }
            ENABLE.. => {
                let (index, register) = split(offset - ENABLE, ENABLE_STRIDE);
                let context = state.contexts.get(index);
                context.map_or(0, |context| bits(context.enabled, register))
            }
            PENDING.. => bits(state.pending(), offset - PENDING),
            _ => state
                .priority
                .get(offset as usize / 4)
                .copied()
                .unwrap_or(0),
        };
        value.into()
    }

    fn write(&self, offset: u64, size: u8, data: u64) {
        if size != 4 {
            return;
        }
        let value = data as u32;
        let mut state = self.0.lock();
        match offset {
            CONTEXTS.. => {
                let (index, register) = split(offset - CONTEXTS, CONTEXT_STRIDE);
                let Some(context) = state.contexts.get_mut(index) else {
                    return;
                };
                match register {
                    CONTEXT_THRESHOLD => context.threshold = value & PRIORITY_MASK,
                    // Only a context that has the source enabled can complete it.
                    CONTEXT_CLAIM if (value as usize) < SOURCES => {
                        let done = 1 << value & context.enabled;
                        state.claimed &= !done;
                    }
                    _ => return,
                }
            }
            ENABLE.. => {
                let (index, register) = split(offset - ENABLE, ENABLE_STRIDE);
                let (Some(context), Some(shift)) = (state.contexts.get_mut(index), shift(register))
                else {
                    return;
                };
                let kept = context.enabled & !(0xffff_ffff << shift);
                context.enabled = (kept | u64::from(value) << shift) & !1;
            }
            PENDING.. => return,
            _ => match state.priority.get_mut(offset as usize / 4) {
                Some(priority) => *priority = value & PRIORITY_MASK,
                None => return,
            },
        }
        state.update();
    }
}
