//! GPU execution on the host's Metal device through wgpu.
use super::{
    Config, Endpoint, Host,
    host::Retirement,
    scale::ScanoutScaler,
    transport::{Inbox, Rect, ResultBytes},
};
use sgfx_backend_wgpu as sgfx;
pub(super) use sgfx_core::ir;
use std::{
    cell::OnceCell,
    rc::Rc,
    sync::{Arc, mpsc},
};

pub(super) type Image = Arc<sgfx::Image>;
pub(super) type Scanout = wgpu::Texture;
pub(super) type Fence = wgpu::Maintain;

pub(super) struct Gpu {
    context: sgfx::Context,
    scaler: OnceCell<ScanoutScaler>,
}
impl Gpu {
    fn new(device: wgpu::Device, queue: wgpu::Queue) -> Self {
        Self {
            context: sgfx::Device::new(device, queue).create_context(),
            scaler: OnceCell::new(),
        }
    }
    pub(super) fn waiter(&self) -> Waiter {
        Waiter(self.context.raw_device().clone())
    }
    /// The queue does not expose the index of a recording's submission, so
    /// recordings wait for everything submitted before.
    pub(super) fn checkpoint(&self) -> Option<Fence> {
        Some(wgpu::Maintain::Wait)
    }
    pub(super) fn create_image(&self, w: u32, h: u32) -> Result<Image, &'static str> {
        self.context
            .create_image(w, h, ir::TextureFormat::Bgra8Unorm)
            .map_err(|_| "Cannot create SGFX image")
    }
    pub(super) fn create_commands(
        &self,
        table: Rc<ir::ResourceTable>,
    ) -> Result<Commands, &'static str> {
        Ok(Commands {
            resources: self.context.create_resources(table),
            queue: self.context.create_queue(),
        })
    }
    /// An image can stay on the GPU on its way to one of the same layout.
    pub(super) fn copyable(src: &Image, target: &Image) -> bool {
        src.raw_texture().size() == target.raw_texture().size() && !Arc::ptr_eq(src, target)
    }
    pub(super) fn copy(&self, src: &Image, target: &Image) -> Result<Option<Fence>, &'static str> {
        let (src, target) = (src.raw_texture(), target.raw_texture());
        let mut encoder = self
            .context
            .raw_device()
            .create_command_encoder(&Default::default());
        encoder.copy_texture_to_texture(src.as_image_copy(), target.as_image_copy(), target.size());
        Ok(self.submit(Some(encoder.finish())))
    }
    pub(super) fn upload(
        &self,
        image: &Image,
        rect: Rect,
        bytes: &[u8],
    ) -> Result<Option<Fence>, &'static str> {
        self.context.raw_queue().write_texture(
            rect.copy(image.raw_texture())?,
            bytes,
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(rect.width * 4),
                rows_per_image: None,
            },
            rect.extent(),
        );
        // wgpu schedules write_texture on the next queue submission.
        Ok(self.submit(None))
    }
    pub(super) fn present(
        &self,
        _: u64,
        src: &Image,
        rect: Rect,
        dst: &Scanout,
    ) -> Result<Option<Fence>, &'static str> {
        let src = src.raw_texture();
        let device = self.context.raw_device();
        let mut encoder = device.create_command_encoder(&Default::default());
        if src.size() == dst.size() {
            encoder.copy_texture_to_texture(rect.copy(src)?, rect.copy(dst)?, rect.extent());
        } else {
            let damage = rect.scaled(src.size(), dst.size());
            self.scaler
                .get_or_init(|| ScanoutScaler::new(device))
                .encode(device, &mut encoder, src, dst, damage);
        }
        Ok(self.submit(Some(encoder.finish())))
    }
    pub(super) fn forget(&self, _: u64, _: &Scanout) {}
    fn submit(&self, commands: Option<wgpu::CommandBuffer>) -> Option<Fence> {
        let index = self.context.raw_queue().submit(commands);
        Some(wgpu::Maintain::WaitForSubmissionIndex(index))
    }
    pub(super) fn readback(&self, image: &Image, rect: Rect) -> ResultBytes {
        let source = rect.copy(image.raw_texture())?;
        let row = rect.width * 4;
        let pitch = row.next_multiple_of(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT);
        let size = u64::from(rect.height) * u64::from(pitch);
        let device = self.context.raw_device();
        if size > device.limits().max_buffer_size {
            return Err("Readback exceeds device limit");
        }
        let staging = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("SGFX readback"),
            size,
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        let mut encoder = device.create_command_encoder(&Default::default());
        encoder.copy_texture_to_buffer(
            source,
            wgpu::TexelCopyBufferInfo {
                buffer: &staging,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(pitch),
                    rows_per_image: None,
                },
            },
            rect.extent(),
        );
        self.context.raw_queue().submit([encoder.finish()]);
        let slice = staging.slice(..);
        let (tx, rx) = mpsc::sync_channel(1);
        slice.map_async(wgpu::MapMode::Read, move |r| {
            let _ = tx.send(r);
        });
        device.poll(wgpu::Maintain::Wait);
        rx.recv()
            .map_err(|_| "Readback interrupted")?
            .map_err(|_| "Metal readback failed")?;
        let mut bytes = Vec::with_capacity(row as usize * rect.height as usize);
        for src in slice.get_mapped_range().chunks_exact(pitch as usize) {
            bytes.extend_from_slice(&src[..row as usize]);
        }
        Ok(bytes)
    }
}

/// A session's materialized resources and its ordered queue.
pub(super) struct Commands {
    pub(super) resources: sgfx::Resources,
    queue: sgfx::Queue,
}
impl Commands {
    pub(super) fn map(
        &mut self,
        texture: ir::TextureId,
        usage: ir::TextureUsage,
        image: &Image,
    ) -> Result<(), &'static str> {
        let image = image.clone();
        if usage.contains(ir::TextureUsage::PRESENT) {
            self.resources.map_image(texture, image)
        } else if usage.contains(ir::TextureUsage::RENDER_ATTACHMENT) {
            self.resources.map_color_target(texture, image)
        } else if usage.contains(ir::TextureUsage::COPY_DST) {
            self.resources.map_sampled_transfer_image(texture, image)
        } else {
            self.resources.import_sampled_image(texture, image)
        }
        .map_err(|_| "SGFX image layout mismatch")
    }
    pub(super) fn unmap(&mut self, texture: ir::TextureId) {
        self.resources.unmap_image(texture);
    }
    pub(super) fn read_texture(&mut self, texture: ir::TextureId) -> ResultBytes {
        self.resources
            .read_texture(texture)
            .map_err(|_| "SGFX texture readback failed")
    }
    pub(super) fn submit(
        &mut self,
        commands: &ir::CommandBuffer<'_, '_>,
    ) -> Result<Option<Fence>, &'static str> {
        self.queue
            .submit(&mut self.resources, commands)
            .map_err(|_| "SGFX wgpu submission failed")?;
        Ok(None)
    }
}

pub(super) struct Waiter(wgpu::Device);
impl Waiter {
    pub(super) fn retire(&self, batch: &mut Vec<Retirement>, inbox: &Inbox) {
        // All GPU writes use the same ordered Metal queue. The last fence
        // covers every preceding request in this batch. Later scanout draws
        // have no bearing on when the guest may reuse its presentation source.
        if let Some(fence) = batch.iter_mut().rev().find_map(|(_, fence)| fence.take()) {
            self.0.poll(fence);
        }
        for (retired, _) in batch.drain(..) {
            retired.finish(inbox, true);
        }
    }
    pub(super) fn idle(&self) {
        self.0.poll(wgpu::Maintain::Wait);
    }
}

impl Host {
    pub fn new(
        device: wgpu::Device,
        queue: wgpu::Queue,
        config: Config,
        wake: impl Fn() + Send + Sync + 'static,
    ) -> Result<(Self, Endpoint), String> {
        Self::open(Gpu::new(device, queue), config, wake, true)
    }
}
impl Rect {
    pub(super) fn scaled(self, from: wgpu::Extent3d, to: wgpu::Extent3d) -> Self {
        fn span(start: u32, len: u32, from: u32, to: u32) -> (u32, u32) {
            let from = u64::from(from);
            let to = u64::from(to);
            let end = ((u64::from(start) + u64::from(len)) * to).div_ceil(from);
            let start = u64::from(start) * to / from;
            (start as u32, (end - start) as u32)
        }
        let (x, width) = span(self.x, self.width, from.width, to.width);
        let (y, height) = span(self.y, self.height, from.height, to.height);
        Self {
            x,
            y,
            width,
            height,
        }
    }

    fn extent(&self) -> wgpu::Extent3d {
        wgpu::Extent3d {
            width: self.width,
            height: self.height,
            depth_or_array_layers: 1,
        }
    }
    pub(super) fn copy<'a>(
        &self,
        texture: &'a wgpu::Texture,
    ) -> Result<wgpu::TexelCopyTextureInfo<'a>, &'static str> {
        if self.width == 0
            || self.height == 0
            || self
                .x
                .checked_add(self.width)
                .is_none_or(|n| n > texture.width())
            || self
                .y
                .checked_add(self.height)
                .is_none_or(|n| n > texture.height())
        {
            return Err("Invalid SGFX texture region");
        }
        let mut copy = texture.as_image_copy();
        copy.origin = wgpu::Origin3d {
            x: self.x,
            y: self.y,
            z: 0,
        };
        Ok(copy)
    }
}
/// In headless mode the main thread remains the Metal owner while the BSP boots.
pub fn run_offscreen(
    config: Config,
    boot: impl FnOnce(Option<Endpoint>) -> Result<(), String> + Send + 'static,
) -> Result<(), String> {
    let instance = wgpu::Instance::new(&wgpu::InstanceDescriptor {
        backends: wgpu::Backends::METAL,
        ..Default::default()
    });
    let pair = pollster::block_on(instance.request_adapter(&Default::default()))
        .and_then(|a| pollster::block_on(a.request_device(&Default::default(), None)).ok());
    let Some((device, queue)) = pair else {
        return boot(None);
    };
    let (notify, events) = mpsc::channel();
    let wake = notify.clone();
    let (mut host, endpoint) = Host::open(
        Gpu::new(device, queue),
        config,
        move || {
            let _ = wake.send(());
        },
        false,
    )?;
    let (done, finished) = mpsc::channel();
    let thread = std::thread::Builder::new()
        .name("scarlet-bsp".into())
        .spawn(move || {
            let result =
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| boot(Some(endpoint))))
                    .unwrap_or_else(|_| Err("Headless BSP panicked".into()));
            let _ = done.send(result);
            let _ = notify.send(());
        })
        .map_err(|e| e.to_string())?;
    loop {
        events.recv().map_err(|e| e.to_string())?;
        if let Ok(result) = finished.try_recv() {
            thread.join().map_err(|_| "BSP panicked")?;
            return result;
        }
        while let Ok(request) = host.requests.as_ref().unwrap().try_recv() {
            host.handle(request, None);
        }
    }
}
