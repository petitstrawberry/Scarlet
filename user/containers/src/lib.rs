//! What Scarlet's container runtime and image tool share.

#[cfg(target_os = "scarlet")]
pub mod client;
pub mod image;
pub mod oci;
pub mod protocol;
pub mod tar;
#[cfg(target_os = "scarlet")]
pub mod terminal;
