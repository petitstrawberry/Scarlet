//! CPU scanout through Scarlet's ordinary graphics discovery and display VMAs.
use scarlet::{
    device::graphics::{FramebufferConfig, GraphicsDevice, output::DisplayRegion},
    environment::PAGE_SIZE,
    mem::page::ContiguousPages,
    vm::vmem::MemoryAttribute,
};
use std::sync::{Arc, Mutex};

mod output;
pub use output::{GpuPresent, ModeChanged, Output, dimensions};

/// Only owned pixel snapshots cross to the event-loop thread.
pub struct Frames {
    pixels: Vec<u8>,
    damage: Option<DisplayRegion>,
    stride: usize,
}

impl Frames {
    pub fn new(config: &FramebufferConfig) -> Self {
        Self {
            pixels: vec![0; config.size()],
            damage: None,
            stride: config.stride as usize,
        }
    }
    fn rows(&self, region: DisplayRegion) -> impl Iterator<Item = std::ops::Range<usize>> {
        let stride = self.stride;
        (region.y..region.y + region.height).map(move |y| {
            let start = y as usize * stride + region.x as usize * 4;
            start..start + region.width as usize * 4
        })
    }
    pub fn take(&mut self, out: &mut [u8]) -> Option<DisplayRegion> {
        let region = self.damage.take()?;
        for row in self.rows(region) {
            out[row.clone()].copy_from_slice(&self.pixels[row]);
        }
        Some(region)
    }

    /// Give each damaged row inside `width` and `height` to `draw`, with the
    /// position of its first pixel.
    pub fn take_rows(
        &mut self,
        width: u32,
        height: u32,
        mut draw: impl FnMut(u32, u32, &[u8]),
    ) -> Option<DisplayRegion> {
        let mut region = self.damage.take()?;
        region.width = region.width.min(width.saturating_sub(region.x));
        region.height = region.height.min(height.saturating_sub(region.y));
        if region.width == 0 || region.height == 0 {
            return None;
        }
        for (y, row) in (region.y..).zip(self.rows(region)) {
            draw(region.x, y, &self.pixels[row]);
        }
        Some(region)
    }

    /// Have the next take cover the whole scanout.
    pub fn damage_all(&mut self) {
        let height = self.pixels.len() / self.stride;
        self.damage = Some(DisplayRegion::new(
            0,
            0,
            self.stride as u32 / 4,
            height as u32,
        ));
    }
}

pub struct Scanout {
    pub config: FramebufferConfig,
    pub pages: ContiguousPages,
    device_name: &'static str,
    display_name: &'static str,
    frames: Arc<Mutex<Frames>>,
    pub wake: Arc<dyn Fn() + Send + Sync>,
}

impl Scanout {
    pub fn new(
        device_name: &'static str,
        display_name: &'static str,
        config: FramebufferConfig,
        frames: Arc<Mutex<Frames>>,
        wake: Arc<dyn Fn() + Send + Sync>,
    ) -> Result<Self, &'static str> {
        let alignment =
            scarlet_hosted_runtime::ram::host_page_size().map_err(|_| "Invalid host page size")?;
        let count = config.size().div_ceil(alignment) * (alignment / PAGE_SIZE);
        let pages =
            ContiguousPages::new_aligned(count, alignment).ok_or("Cannot allocate scanout")?;
        Ok(Self {
            device_name,
            display_name,
            config,
            pages,
            frames,
            wake,
        })
    }
}

/// Implement the device-object traits of a display that only Scarlet's display
/// endpoint drives; `$name` maps the device to its name.
#[doc(hidden)]
#[macro_export]
macro_rules! __graphics_endpoint {
    ($ty:ty, $name:expr) => {
        impl $crate::scanout::__private::Device for $ty {
            fn device_type(&self) -> $crate::scanout::__private::DeviceType {
                $crate::scanout::__private::DeviceType::Graphics
            }
            fn name(&self) -> &'static str {
                ($name)(self)
            }
            fn as_any(&self) -> &dyn $crate::scanout::__private::Any {
                self
            }
            fn as_any_mut(&mut self) -> &mut dyn $crate::scanout::__private::Any {
                self
            }
            fn as_graphics_device(
                &self,
            ) -> Option<&dyn $crate::scanout::__private::GraphicsDevice> {
                Some(self)
            }
        }
        impl $crate::scanout::__private::ControlOps for $ty {
            fn control(&self, _: u32, _: usize) -> Result<i32, &'static str> {
                Err("Use the display endpoint")
            }
        }
        impl $crate::scanout::__private::MemoryMappingOps for $ty {
            fn get_mapping_info(
                &self,
                _: usize,
                _: usize,
            ) -> Result<$crate::scanout::__private::MemoryMappingInfo, &'static str> {
                Err("Use the display endpoint")
            }
            fn supports_mmap(&self) -> bool {
                false
            }
        }
        impl $crate::scanout::__private::Selectable for $ty {
            fn wait_until_ready(
                &self,
                _: $crate::scanout::__private::ReadyInterest,
                _: &mut $crate::scanout::__private::Trapframe,
                _: Option<u64>,
                _: u64,
            ) -> $crate::scanout::__private::SelectWaitOutcome {
                $crate::scanout::__private::SelectWaitOutcome::Ready
            }
        }
    };
}
pub use __graphics_endpoint as graphics_endpoint;

#[doc(hidden)]
pub mod __private {
    pub use core::any::Any;
    pub use scarlet::{
        arch::Trapframe,
        device::{Device, DeviceType, graphics::GraphicsDevice},
        object::capability::{
            ControlOps, MemoryMappingInfo, MemoryMappingOps,
            selectable::{ReadyInterest, SelectWaitOutcome, Selectable},
        },
    };
}

graphics_endpoint!(Scanout, |scanout: &Scanout| scanout.device_name);
impl GraphicsDevice for Scanout {
    fn get_display_name(&self) -> &'static str {
        self.display_name
    }
    fn init_graphics(&self) -> Result<(), &'static str> {
        Ok(())
    }
    fn get_framebuffer_config(&self) -> Result<FramebufferConfig, &'static str> {
        Ok(self.config.clone())
    }
    fn get_framebuffer_address(&self) -> Result<u64, &'static str> {
        Ok(self.pages.as_paddr())
    }
    fn framebuffer_mapping_size(&self, config: &FramebufferConfig) -> Result<usize, &'static str> {
        padded_size(config)
    }
    fn framebuffer_memory_attribute(&self) -> MemoryAttribute {
        MemoryAttribute::Normal
    }
    fn present_framebuffer_region(
        &self,
        config: &FramebufferConfig,
        address: u64,
        region: DisplayRegion,
    ) -> Result<(), &'static str> {
        if address != self.pages.as_paddr()
            || config.width != self.config.width
            || config.height != self.config.height
            || config.stride != self.config.stride
            || config.format != self.config.format
        {
            return Err("Stale scanout backing");
        }
        if region
            .x
            .checked_add(region.width)
            .is_none_or(|x| x > config.width)
            || region
                .y
                .checked_add(region.height)
                .is_none_or(|y| y > config.height)
        {
            return Err("Damage outside scanout");
        }
        if region.width == 0 || region.height == 0 {
            return Ok(());
        }
        let mut frames = self.frames.lock().unwrap();
        let stride = frames.stride;
        for y in region.y..region.y + region.height {
            let start = y as usize * stride + region.x as usize * 4;
            // The driver owns these mapped pages for the lifetime of the copy.
            unsafe {
                std::ptr::copy_nonoverlapping(
                    self.pages.as_ptr().cast::<u8>().add(start),
                    frames.pixels.as_mut_ptr().add(start),
                    region.width as usize * 4,
                );
            }
        }
        let wake = frames.damage.is_none();
        frames.damage = Some(frames.damage.map_or(region, |prev| {
            let x = prev.x.min(region.x);
            let y = prev.y.min(region.y);
            DisplayRegion::new(
                x,
                y,
                (prev.x + prev.width).max(region.x + region.width) - x,
                (prev.y + prev.height).max(region.y + region.height) - y,
            )
        }));
        drop(frames);
        if wake {
            (self.wake)();
        }
        Ok(())
    }
}

pub fn padded_size(config: &FramebufferConfig) -> Result<usize, &'static str> {
    let page =
        scarlet_hosted_runtime::ram::host_page_size().map_err(|_| "Invalid host page size")?;
    config
        .size()
        .checked_next_multiple_of(page)
        .ok_or("Scanout size overflow")
}
