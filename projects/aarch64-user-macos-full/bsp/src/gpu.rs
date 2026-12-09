//! macOS configuration for the shared hosted SGFX backend.
pub use common::run_offscreen as run_offscreen_configured;
pub use common::{Config, Endpoint, Host, Worker, create_scanout, upload_scanout};
use scarlet_hosted_devices::sgfx as common;

pub(crate) fn config() -> Config {
    crate::latency_trace::init();
    Config {
        irq: 22,
        trace: Some(|id, fields| crate::latency_trace::gpu_receive(id, || fields)),
    }
}

pub fn run_offscreen(
    boot: impl FnOnce(Option<Endpoint>) -> Result<(), String> + Send + 'static,
) -> Result<(), String> {
    common::run_offscreen(config(), boot)
}
