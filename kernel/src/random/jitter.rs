//! CPU timing-jitter entropy, for boards without a hardware random number
//! generator.
//!
//! A sample is the number of counter ticks one fixed walk over a private
//! buffer takes. The work never changes, so a counter that only measures work
//! gives the same delta every time; caches, the pipeline, the memory bus and
//! interrupts are what make it vary. SHA-256 condenses many samples into each
//! output block.
//!
//! The kernel does not register this source itself. A board that has no
//! better source registers it with
//! [`RandomManager::register_entropy_source`](super::RandomManager::register_entropy_source).
//! Registration is deliberately not unconditional: on some targets reading
//! the counter traps, for example in a guest whose hypervisor does not pass
//! the counter through, and a coarse counter cannot provide useful timing
//! variation.

use alloc::vec;
use sha2::{Digest, Sha256};

use super::EntropySource;

/// One output block: a SHA-256 digest.
const BLOCK_BYTES: usize = 32;
/// Samples hashed into a block that are not stuck. Each is credited a
/// quarter of a bit, so 1024 of them carry the 256 bits of a block.
const SAMPLES_PER_BLOCK: usize = 1024;
/// Samples measured for one block at most, stuck ones included.
const MAX_SAMPLES: usize = 4 * SAMPLES_PER_BLOCK;
/// A block is discarded when one delta repeats this many times in a row:
/// 1 + 20 / H for H = 1/4 bit per sample, as SP 800-90B's repetition count
/// test sets it.
const REPETITION_CUTOFF: usize = 81;
/// Attempts at a block before `read_entropy` gives up.
const BLOCK_ATTEMPTS: usize = 3;
/// Size of the buffer a sample walks over.
const WALK_BYTES: usize = 8192;
/// Accesses in one walk.
const WALK_STEPS: usize = 64;
/// Bytes between two accesses of a walk, a prime so that walks cover the
/// buffer.
const WALK_STRIDE: usize = 67;

/// Entropy from the variation in how long the CPU takes for the same work.
///
/// Each collection allocates its own walk buffer, so readers on several CPUs
/// share no state. A block whose samples fail the health tests is collected
/// again; when that keeps failing, `read_entropy` returns what it had.
pub struct JitterEntropy;

impl JitterEntropy {
    /// Collects one block as a start-up test. `None` if the counter varies too
    /// little for the health tests, as a coarse or stopped counter does.
    ///
    /// Call it only where supervisor mode may read the counter: where reading
    /// it traps, this does not return.
    pub fn new() -> Option<Self> {
        let mut block = [0u8; BLOCK_BYTES];
        collect_block(&mut block).then_some(JitterEntropy)
    }
}

/// Fills `out` with one conditioned block. `false` if a health test failed,
/// in which case `out` is unchanged.
fn collect_block(out: &mut [u8; BLOCK_BYTES]) -> bool {
    // Interrupts stay enabled: one arriving during a walk only adds timing
    // variation, and the health tests below reject a counter that does not
    // vary.
    let mut memory = vec![0u8; WALK_BYTES];
    let base = memory.as_mut_ptr();
    let mut position = 0usize;
    let mut hasher = Sha256::new();
    let (mut previous, mut previous_change) = (0u64, 0i64);
    let mut repetitions = 0usize;
    let mut counted = 0usize;

    for _ in 0..MAX_SAMPLES {
        let delta = measure_walk(base, &mut position);
        hasher.update(delta.to_le_bytes());
        let change = delta.wrapping_sub(previous) as i64;
        let change_of_change = change.wrapping_sub(previous_change);
        if change == 0 {
            repetitions += 1;
            if repetitions >= REPETITION_CUTOFF {
                return false;
            }
        } else {
            repetitions = 0;
        }
        // Stuck, as jitterentropy counts it: the delta or its first or second
        // difference is zero. Stuck samples are hashed but not credited.
        if delta != 0 && change != 0 && change_of_change != 0 {
            counted += 1;
            if counted == SAMPLES_PER_BLOCK {
                out.copy_from_slice(&hasher.finalize());
                return true;
            }
        }
        previous = delta;
        previous_change = change;
    }
    false
}

fn measure_walk(base: *mut u8, position: &mut usize) -> u64 {
    let start = crate::arch::jitter_counter();
    for _ in 0..WALK_STEPS {
        *position = (*position + WALK_STRIDE) % WALK_BYTES;
        // SAFETY: `position` is below WALK_BYTES, inside the allocation owned
        // by `collect_block`, which nothing else borrows. Volatile keeps the
        // walk from being removed.
        unsafe {
            let cell = base.add(*position);
            cell.write_volatile(cell.read_volatile().wrapping_add(1));
        }
    }
    crate::arch::jitter_counter().wrapping_sub(start)
}

impl EntropySource for JitterEntropy {
    fn name(&self) -> &'static str {
        "cpu-jitter"
    }

    fn read_entropy(&self, buffer: &mut [u8]) -> usize {
        let mut written = 0;
        let mut block = [0u8; BLOCK_BYTES];
        while written < buffer.len() {
            if !(0..BLOCK_ATTEMPTS).any(|_| collect_block(&mut block)) {
                break;
            }
            let count = (buffer.len() - written).min(BLOCK_BYTES);
            buffer[written..written + count].copy_from_slice(&block[..count]);
            written += count;
        }
        written
    }

    fn is_available(&self) -> bool {
        true
    }
}

#[cfg(test)]
#[test_case]
fn jitter_blocks_differ_when_the_counter_varies() {
    // Under emulation the counter may not vary enough; then there is nothing
    // to compare.
    if JitterEntropy::new().is_none() {
        return;
    }
    let (mut first, mut second) = ([0u8; BLOCK_BYTES], [0u8; BLOCK_BYTES]);
    if collect_block(&mut first) && collect_block(&mut second) {
        assert_ne!(first, second);
    }
}
