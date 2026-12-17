//! Device drivers module.
//!
//! This module encapsulates various device drivers for the Scarlet kernel.

pub mod block;
pub mod clk;
pub mod cpufreq;
pub mod display;
pub mod gpio;
#[cfg(feature = "graphics")]
pub mod graphics;
pub mod i2c;
pub mod iommu;
pub mod mmc;
#[cfg(feature = "network")]
pub mod network;
pub mod nvmem;
pub mod pcie;
pub mod phy;
pub mod pic;
pub mod rtc;
pub mod soc;
pub mod special;
pub mod spi;
pub mod uart;
#[cfg(feature = "usb")]
pub mod usb;
pub mod virtio;
pub mod virtio_input;
pub mod virtio_rng;
pub mod virtio_snd;
pub mod virtio_video;
pub mod watchdog;
