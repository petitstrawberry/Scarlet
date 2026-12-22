//! # Kernel Random Number Generator
//!
//! This module provides a kernel-level random number generation facility.
//! It abstracts away the underlying entropy sources and provides a unified
//! interface for obtaining random numbers throughout the kernel.
//!
//! ## Architecture
//!
//! The RNG subsystem consists of:
//! - A central RNG manager that coordinates entropy sources
//! - Multiple entropy sources (e.g., virtio-rng, hardware RNG, timer jitter)
//! - A buffered output that can be accessed via CharDevice interface
//!
//! ## Usage
//!
//! ```rust
//! use crate::random::RandomManager;
//!
//! // Get random bytes
//! let mut buffer = [0u8; 32];
//! RandomManager::get_random_bytes(&mut buffer);
//! ```

use crate::sync::{IrqSpinLock, Once};
use alloc::collections::VecDeque;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::any::Any;
#[cfg(target_has_atomic = "64")]
use core::sync::atomic::{AtomicU64, Ordering};

use crate::device::char::CharDevice;
use crate::device::manager::DeviceManager;
use crate::device::{Device, DeviceType};
use crate::driver_initcall;
use crate::library::std::usercopy::copy_to_user;
use crate::object::capability::{ControlOps, MemoryMappingOps, Selectable};
use crate::task::mytask;

mod jitter;
pub use jitter::JitterEntropy;

/// Size of the internal random pool buffer
const RANDOM_POOL_SIZE: usize = 4096;
const RANDOM_SYSCALL_CHUNK_SIZE: usize = 256;
const FALLBACK_RANDOM_SEED: u64 = 0x4f1b_bcdc_b7a4_3413;
// Kept in sync with scarlet_abi::GET_RANDOM_FLAG_REQUIRE_ENTROPY. The kernel
// intentionally does not depend on user-space ABI crates.
const GET_RANDOM_FLAG_REQUIRE_ENTROPY: usize = 1 << 0;

/// Non-cryptographic generator state. Native targets advance with a 64-bit
/// CAS; other targets protect the complete operation with an IRQ-safe lock.
struct XorShift64 {
    #[cfg(target_has_atomic = "64")]
    state: AtomicU64,
    #[cfg(not(target_has_atomic = "64"))]
    state: ProtectedXorShift64,
}

fn nonzero_seed(seed: u64) -> u64 {
    if seed == 0 {
        FALLBACK_RANDOM_SEED
    } else {
        seed
    }
}

fn advance_xorshift64(mut state: u64) -> u64 {
    state ^= state << 13;
    state ^= state >> 7;
    state ^= state << 17;
    state
}

impl XorShift64 {
    fn new(seed: u64) -> Self {
        Self {
            #[cfg(target_has_atomic = "64")]
            state: AtomicU64::new(nonzero_seed(seed)),
            #[cfg(not(target_has_atomic = "64"))]
            state: ProtectedXorShift64::new(seed),
        }
    }

    fn next(&self) -> u64 {
        #[cfg(target_has_atomic = "64")]
        {
            let mut current = self.state.load(Ordering::Relaxed);
            loop {
                let next = advance_xorshift64(current);
                match self.state.compare_exchange_weak(
                    current,
                    next,
                    Ordering::Relaxed,
                    Ordering::Relaxed,
                ) {
                    Ok(_) => return next,
                    Err(actual) => current = actual,
                }
            }
        }
        #[cfg(not(target_has_atomic = "64"))]
        self.state.next()
    }
}

#[cfg(any(test, not(target_has_atomic = "64")))]
struct ProtectedXorShift64 {
    state: IrqSpinLock<u64>,
}

#[cfg(any(test, not(target_has_atomic = "64")))]
impl ProtectedXorShift64 {
    fn new(seed: u64) -> Self {
        Self {
            state: IrqSpinLock::new(nonzero_seed(seed)),
        }
    }

    fn next(&self) -> u64 {
        let mut state = self.state.lock();
        *state = advance_xorshift64(*state);
        *state
    }
}

static FALLBACK_RANDOM: Once<XorShift64> = Once::new();

#[cfg(test)]
#[test_case]
fn random_state_backends_agree_for_zero_and_full_width_seeds() {
    for seed in [0, 1, 0x1_0000_0000, 0x1234_5678_9abc_def0, u64::MAX] {
        let selected = XorShift64::new(seed);
        let protected = ProtectedXorShift64::new(seed);
        for _ in 0..256 {
            let value = selected.next();
            assert_eq!(value, protected.next());
            assert_ne!(value, 0);
        }
    }
}

/// Trait for entropy sources that can provide random data
pub trait EntropySource: Send + Sync {
    /// Get a name for this entropy source
    fn name(&self) -> &'static str;

    /// Read random bytes from this source
    ///
    /// # Arguments
    ///
    /// * `buffer` - Buffer to fill with random data
    ///
    /// # Returns
    ///
    /// Number of bytes actually read
    fn read_entropy(&self, buffer: &mut [u8]) -> usize;

    /// Check if this source is available and ready
    fn is_available(&self) -> bool;
}

/// Random number generator manager
///
/// This is the central component that manages entropy sources and provides
/// random numbers to the rest of the kernel.
pub struct RandomManager {
    /// Registered entropy sources
    sources: IrqSpinLock<Vec<Arc<dyn EntropySource>>>,
    /// Internal random pool buffer
    pool: IrqSpinLock<VecDeque<u8>>,
}

impl RandomManager {
    /// Create a new RandomManager
    fn new() -> Self {
        Self {
            sources: IrqSpinLock::new(Vec::new()),
            pool: IrqSpinLock::new(VecDeque::with_capacity(RANDOM_POOL_SIZE)),
        }
    }

    /// Get the global RandomManager instance
    fn instance() -> &'static RandomManager {
        static INSTANCE: Once<RandomManager> = Once::new();
        INSTANCE.call_once(|| RandomManager::new())
    }

    /// Register an entropy source
    ///
    /// # Arguments
    ///
    /// * `source` - The entropy source to register
    pub fn register_entropy_source(source: Arc<dyn EntropySource>) {
        let manager = Self::instance();
        let mut sources = manager.sources.lock();
        crate::println!("[Random] Registering entropy source: {}", source.name());
        sources.push(source);
    }

    /// Fill the internal pool with entropy from available sources
    fn fill_pool(&self) -> Result<usize, &'static str> {
        // Entropy reads may sleep or perform slow device I/O. Clone the Arc
        // registry under the short IRQ-safe lock, then release it before
        // calling providers.
        let sources = self.sources.lock().clone();

        if sources.is_empty() {
            return Err("No entropy sources available");
        }

        let mut total_bytes = 0;
        let mut temp_buffer = [0u8; 256];

        // Try each source until we get some data
        for source in sources.iter() {
            if !source.is_available() {
                continue;
            }

            let bytes_read = source.read_entropy(&mut temp_buffer);
            if bytes_read > 0 {
                let mut pool = self.pool.lock();
                let available_space = RANDOM_POOL_SIZE.saturating_sub(pool.len());
                let bytes_to_add = bytes_read.min(available_space);

                if bytes_to_add < bytes_read {
                    crate::println!(
                        "[Random] Pool full, discarding {} entropy bytes",
                        bytes_read - bytes_to_add
                    );
                }

                for i in 0..bytes_to_add {
                    pool.push_back(temp_buffer[i]);
                }
                total_bytes += bytes_to_add;
                break; // Got data from one source, that's enough for now
            }
        }

        if total_bytes == 0 {
            Err("Failed to read from any entropy source")
        } else {
            Ok(total_bytes)
        }
    }

    /// Get random bytes from the pool
    ///
    /// # Arguments
    ///
    /// * `buffer` - Buffer to fill with random data
    ///
    /// # Returns
    ///
    /// Number of bytes actually written
    pub fn get_random_bytes(buffer: &mut [u8]) -> usize {
        let manager = Self::instance();
        let mut bytes_read = 0;

        for i in 0..buffer.len() {
            // Try to get byte from pool
            let mut pool = manager.pool.lock();
            if let Some(byte) = pool.pop_front() {
                buffer[i] = byte;
                bytes_read += 1;
            } else {
                // Pool is empty, try to refill while holding the lock
                drop(pool);
                if manager.fill_pool().is_err() {
                    // Can't get more entropy
                    return bytes_read;
                }
                // Try again after refill
                pool = manager.pool.lock();
                if let Some(byte) = pool.pop_front() {
                    buffer[i] = byte;
                    bytes_read += 1;
                } else {
                    // Still empty, give up
                    drop(pool);
                    return bytes_read;
                }
            }
        }

        bytes_read
    }

    /// Read a single random byte
    pub fn get_random_byte() -> Option<u8> {
        let mut buffer = [0u8; 1];
        if Self::get_random_bytes(&mut buffer) == 1 {
            Some(buffer[0])
        } else {
            None
        }
    }
}

fn next_fallback_random_u64() -> u64 {
    let generator = match FALLBACK_RANDOM.get() {
        Some(generator) => generator,
        None => {
            // Clock access precedes initialization and any state protection.
            let seed = crate::time::current_time()
                ^ crate::timer::get_time_ns().rotate_left(17)
                ^ FALLBACK_RANDOM_SEED;
            FALLBACK_RANDOM.get_or_init(|| XorShift64::new(seed))
        }
    };
    generator.next()
}

/// Fill from the existing non-cryptographic generator when no entropy is available.
pub(crate) fn fill_fallback_random(buffer: &mut [u8]) {
    let mut offset = 0usize;
    while offset < buffer.len() {
        let bytes = next_fallback_random_u64().to_le_bytes();
        let count = core::cmp::min(bytes.len(), buffer.len() - offset);
        buffer[offset..offset + count].copy_from_slice(&bytes[..count]);
        offset += count;
    }
}

/// Fill a user-space buffer with random bytes.
///
/// # Arguments
///
/// * `trapframe.arg(0)` - User-space buffer pointer.
/// * `trapframe.arg(1)` - Number of bytes to fill.
/// * `trapframe.arg(2)` - Zero, or `GET_RANDOM_FLAG_REQUIRE_ENTROPY` to fail
///   instead of using the non-cryptographic emergency fallback.
///
/// # Returns
///
/// Number of bytes written, or `usize::MAX` on error.
pub fn sys_get_random(trapframe: &mut crate::arch::Trapframe) -> usize {
    let task = match mytask() {
        Some(task) => task,
        None => return usize::MAX,
    };

    let buffer_ptr = trapframe.get_arg(0);
    let buffer_len = trapframe.get_arg(1);
    let flags = trapframe.get_arg(2);

    trapframe.increment_pc_next(&task);

    if flags & !GET_RANDOM_FLAG_REQUIRE_ENTROPY != 0 {
        return usize::MAX;
    }
    if buffer_len == 0 {
        return 0;
    }

    let mut total_written = 0usize;
    let mut chunk = [0u8; RANDOM_SYSCALL_CHUNK_SIZE];
    while total_written < buffer_len {
        let chunk_len = core::cmp::min(chunk.len(), buffer_len - total_written);
        let bytes_read = RandomManager::get_random_bytes(&mut chunk[..chunk_len]);
        if bytes_read < chunk_len {
            if flags & GET_RANDOM_FLAG_REQUIRE_ENTROPY != 0 {
                return usize::MAX;
            }
            fill_fallback_random(&mut chunk[bytes_read..chunk_len]);
        }

        if copy_to_user(&task, buffer_ptr + total_written, &chunk[..chunk_len]).is_err() {
            return usize::MAX;
        }
        total_written += chunk_len;
    }

    total_written
}

/// Character device interface for /dev/random
///
/// This provides the /dev/random device that userspace can read from.
pub struct RandomCharDevice;

impl RandomCharDevice {
    /// Create a random character device.
    ///
    /// # Returns
    ///
    /// A new random character device instance.
    pub fn new() -> Self {
        Self
    }
}

impl Device for RandomCharDevice {
    fn device_type(&self) -> DeviceType {
        DeviceType::Char
    }

    fn name(&self) -> &'static str {
        "random"
    }

    fn as_any(&self) -> &dyn Any {
        self
    }

    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }

    fn as_char_device(&self) -> Option<&dyn CharDevice> {
        Some(self)
    }
}

impl CharDevice for RandomCharDevice {
    fn read_byte(&self) -> Option<u8> {
        let mut buffer = [0u8; 1];
        self.read(&mut buffer);
        Some(buffer[0])
    }

    fn read(&self, buffer: &mut [u8]) -> usize {
        let bytes_read = RandomManager::get_random_bytes(buffer);
        if bytes_read < buffer.len() {
            fill_fallback_random(&mut buffer[bytes_read..]);
        }
        buffer.len()
    }

    fn write_byte(&self, _byte: u8) -> Result<(), &'static str> {
        Err("Write not supported for random device")
    }

    fn write(&self, _buffer: &[u8]) -> Result<usize, &'static str> {
        Err("Write not supported for random device")
    }

    fn can_read(&self) -> bool {
        true
    }

    fn can_write(&self) -> bool {
        false
    }
}

impl ControlOps for RandomCharDevice {
    fn control(&self, _command: u32, _arg: usize) -> Result<i32, &'static str> {
        Err("Control operations not supported for random device")
    }
}

impl MemoryMappingOps for RandomCharDevice {
    fn get_mapping_info(
        &self,
        _offset: usize,
        _length: usize,
    ) -> Result<crate::object::capability::MemoryMappingInfo, &'static str> {
        Err("Memory mapping not supported for random device")
    }
}

impl Selectable for RandomCharDevice {
    fn wait_until_ready(
        &self,
        _interest: crate::object::capability::selectable::ReadyInterest,
        _trapframe: &mut crate::arch::Trapframe,
        _timeout_ticks: Option<u64>,
        _min_wait_ticks: u64,
    ) -> crate::object::capability::selectable::SelectWaitOutcome {
        crate::object::capability::selectable::SelectWaitOutcome::Ready
    }
}

fn register_random_devices() {
    let dm = DeviceManager::get_manager();
    let random_char_dev: Arc<dyn Device> = Arc::new(RandomCharDevice::new());
    dm.register_device_with_name(String::from("random"), random_char_dev.clone());
    dm.register_device_with_name(String::from("urandom"), random_char_dev);
}

driver_initcall!(register_random_devices);
