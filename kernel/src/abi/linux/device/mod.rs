//! Linux ABI per-device translation layer.
//!
//! This module contains translation helpers for Linux-specific ioctls and other
//! per-device quirks. The kernel core remains ABI-neutral; any Linux/POSIX
//! specifics are mapped here onto Scarlet-native device controls.

pub mod fuse;
#[cfg(feature = "hypervisor")]
pub mod kvm;
#[cfg(terminal)]
pub mod tty;
#[cfg(not(terminal))]
#[path = "tty_disabled.rs"]
pub mod tty;
#[cfg(feature = "network")]
pub mod tun;

pub mod evdev;
