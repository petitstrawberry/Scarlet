//! Host-side devices shared by Scarlet's hosted BSPs.
//!
//! A BSP enables the features for the devices its host provides and
//! registers them with the kernel; the root disk image and the terminal are
//! common to every hosted BSP.

#[cfg(feature = "audio")]
pub mod audio;
pub mod block;
#[cfg(target_vendor = "apple")]
pub mod hostfs;
#[cfg(feature = "scanout")]
pub mod input;
pub mod job;
pub mod link;
#[cfg(feature = "network")]
pub mod network;
pub mod root_image;
#[cfg(feature = "scanout")]
pub mod scanout;
#[cfg(feature = "sgfx")]
pub mod sgfx;
#[cfg(feature = "sws")]
pub mod sws;
pub mod terminal;
