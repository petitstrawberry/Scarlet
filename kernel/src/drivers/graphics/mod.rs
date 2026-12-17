//! Graphics drivers module.
//!
//! This module contains graphics device drivers for the Scarlet kernel.

pub mod simple_framebuffer;
#[cfg(feature = "gpu")]
pub mod virtio_gpu;
