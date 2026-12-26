//! GPU execution on the SGFX of the Scarlet that runs this instance.
use super::{
    Config, Endpoint, Host,
    host::Retirement,
    transport::{Inbox, Rect, ResultBytes},
};
use sgfx::{
    backend::{Completion, CompletionStatus, SubmitError},
    driver::{Device, Instance, PresentationImage, Queue, Resources, Submission},
};
use std::{
    cell::{OnceCell, RefCell},
    rc::Rc,
};

pub(super) use super::display::Display as Scanout;
pub(super) use sgfx::ir;
use sgfx::ir::TextureUsage;

pub(super) type Image = Rc<PresentationImage>;
pub(super) type Fence = Submission;

pub(super) struct Gpu {
    device: Device,
    /// The newest accepted work, for waiting until the queue has room.
    latest: Rc<RefCell<Option<Submission>>>,
    transfers: OnceCell<RefCell<Transfers>>,
}
impl Gpu {
    /// The first GPU of the outer Scarlet that can draw to shared images.
    fn open() -> Result<Option<Self>, String> {
        let instance = Instance::new().map_err(|error| error.to_string())?;
        let Some(adapter) = instance
            .adapters()
            .iter()
            .find(|adapter| adapter.capabilities().supports_graphics())
        else {
            return Ok(None);
        };
        Ok(Some(Self {
            device: adapter.create_device().map_err(|error| error.to_string())?,
            latest: Rc::default(),
            transfers: OnceCell::new(),
        }))
    }
    pub(super) fn waiter(&self) -> Waiter {
        Waiter
    }
    /// Every submission has its own receipt, and retirement keeps their order.
    pub(super) fn checkpoint(&self) -> Option<Fence> {
        None
    }
    pub(super) fn create_image(&self, w: u32, h: u32) -> Result<Image, &'static str> {
        self.device
            .create_presentation_image(w, h, ir::TextureFormat::Bgra8Unorm)
            .map(Rc::new)
            .map_err(|_| "Cannot create SGFX image")
    }
    pub(super) fn create_commands(
        &self,
        table: Rc<ir::ResourceTable>,
    ) -> Result<Commands, &'static str> {
        Ok(Commands {
            resources: self
                .device
                .create_resources(table)
                .map_err(|_| "Cannot create SGFX resources")?,
            queue: self
                .device
                .create_queue()
                .map_err(|_| "Cannot create SGFX queue")?,
            latest: self.latest.clone(),
        })
    }
    /// An image can stay on the GPU on its way to one of the same layout.
    pub(super) fn copyable(src: &Image, target: &Image) -> bool {
        src.width() == target.width() && src.height() == target.height() && !Rc::ptr_eq(src, target)
    }
    pub(super) fn copy(&self, src: &Image, target: &Image) -> Result<Option<Fence>, &'static str> {
        self.transfers()?.borrow_mut().copy(src, target)?;
        Ok(None)
    }
    pub(super) fn upload(
        &self,
        image: &Image,
        rect: Rect,
        bytes: &[u8],
    ) -> Result<Option<Fence>, &'static str> {
        self.transfers()?.borrow_mut().upload(image, rect, bytes)?;
        Ok(None)
    }
    pub(super) fn readback(&self, image: &Image, rect: Rect) -> ResultBytes {
        self.transfers()?.borrow_mut().readback(image, rect)
    }
    pub(super) fn present(
        &self,
        id: u64,
        src: &Image,
        rect: Rect,
        dst: &Scanout,
    ) -> Result<Option<Fence>, &'static str> {
        dst.present(id, src, rect)
    }
    pub(super) fn forget(&self, id: u64, scanout: &Scanout) {
        scanout.forget(id);
    }
    fn transfers(&self) -> Result<&RefCell<Transfers>, &'static str> {
        if self.transfers.get().is_none() {
            let table = Rc::new(ir::ResourceTable::new());
            let commands = self.create_commands(table.clone())?;
            let _ = self
                .transfers
                .set(RefCell::new(Transfers { table, commands }));
        }
        Ok(self.transfers.get().unwrap())
    }
}

/// Resources of one table and their ordered queue.
pub(super) struct Commands {
    pub(super) resources: Resources,
    queue: Queue,
    latest: Rc<RefCell<Option<Submission>>>,
}
impl Commands {
    pub(super) fn map(
        &mut self,
        texture: ir::TextureId,
        _: TextureUsage,
        image: &Image,
    ) -> Result<(), &'static str> {
        self.resources
            .map_presentation_image(texture, image)
            .map_err(|_| "SGFX image layout mismatch")
    }
    pub(super) fn unmap(&mut self, texture: ir::TextureId) {
        self.resources.unmap_presentation_image(texture);
    }
    pub(super) fn read_texture(&mut self, texture: ir::TextureId) -> ResultBytes {
        self.queue
            .read_texture(&mut self.resources, texture)
            .map_err(|_| "SGFX texture readback failed")
    }
    pub(super) fn submit(
        &mut self,
        commands: &ir::CommandBuffer<'_, '_>,
    ) -> Result<Option<Fence>, &'static str> {
        loop {
            match self.queue.submit(&mut self.resources, commands) {
                Ok(submission) => {
                    self.latest.replace(Some(submission.clone()));
                    return Ok(Some(submission));
                }
                Err(SubmitError::Busy) => {
                    // The oldest work makes room no later than the newest.
                    let latest = self.latest.take().ok_or("SGFX queue has no room")?;
                    wait(&latest)?;
                }
                Err(SubmitError::Rejected(error)) => {
                    eprintln!("scarlet: SGFX rejected a recording: {error}");
                    return Err("SGFX submission rejected");
                }
                Err(SubmitError::Failed { error, completion }) => {
                    eprintln!("scarlet: SGFX submission failed: {error}");
                    // The caller may reuse its images after this error.
                    let _ = wait(&completion);
                    return Err("SGFX submission failed");
                }
                Err(_) => return Err("SGFX submission failed"),
            }
        }
    }
    /// Submit and wait for the GPU.
    pub(super) fn run(&mut self, commands: &ir::CommandBuffer<'_, '_>) -> Result<(), &'static str> {
        match self.submit(commands)? {
            Some(submission) => wait(&submission),
            None => Ok(()),
        }
    }
}

fn wait(submission: &Submission) -> Result<(), &'static str> {
    match submission.wait(None) {
        Ok(CompletionStatus::Complete) => Ok(()),
        _ => Err("SGFX execution failed"),
    }
}

pub(super) const IR: fn(ir::Error) -> &'static str = |_| "Invalid SGFX recording";

pub(super) fn whole(width: u32, height: u32) -> Result<ir::PixelRect, &'static str> {
    ir::PixelRect::new(0, 0, width, height).map_err(IR)
}

pub(super) fn define_texture(
    table: &ir::ResourceTable,
    (width, height): (u32, u32),
    usage: TextureUsage,
) -> Result<ir::TextureId, &'static str> {
    let extent = ir::Extent2D::new(width, height).map_err(IR)?;
    ir::TextureDesc::new(ir::TextureFormat::Bgra8Unorm, extent, usage)
        .and_then(|desc| Ok(table.define_texture(desc)?.id()))
        .map_err(IR)
}

/// Copies between images and memory for the guest's kernel. Each one is over
/// when its call returns.
struct Transfers {
    table: Rc<ir::ResourceTable>,
    commands: Commands,
}
impl Transfers {
    /// Run `work` on `image` as a texture.
    fn with<T>(
        &mut self,
        image: &Image,
        work: impl FnOnce(&mut Self, ir::TextureId) -> Result<T, &'static str>,
    ) -> Result<T, &'static str> {
        let usage =
            TextureUsage::RENDER_ATTACHMENT | TextureUsage::COPY_SRC | TextureUsage::COPY_DST;
        let texture = define_texture(&self.table, (image.width(), image.height()), usage)?;
        let result = self.commands.map(texture, usage, image).and_then(|()| {
            let result = work(self, texture);
            self.commands.unmap(texture);
            result
        });
        self.release(texture);
        result
    }
    fn release(&mut self, texture: ir::TextureId) {
        let _ = self.commands.resources.release_texture(texture);
        let _ = self.table.release_texture(texture);
    }
    fn copy(&mut self, src: &Image, target: &Image) -> Result<(), &'static str> {
        let area = whole(src.width(), src.height())?;
        self.with(src, |transfers, from| {
            transfers.with(target, |transfers, to| {
                let table = transfers.table.clone();
                let mut encoder = ir::CommandEncoder::new(&table);
                encoder
                    .copy_texture_to_texture(
                        table.texture_ref(from).map_err(IR)?,
                        area,
                        table.texture_ref(to).map_err(IR)?,
                        area,
                    )
                    .map_err(IR)?;
                transfers.commands.run(&encoder.finish().map_err(IR)?)
            })
        })
    }
    fn upload(&mut self, image: &Image, rect: Rect, bytes: &[u8]) -> Result<(), &'static str> {
        let area = whole(rect.width, rect.height)?;
        let target = ir::PixelRect::new(rect.x, rect.y, rect.width, rect.height).map_err(IR)?;
        self.with(image, |transfers, to| {
            // A mapped image takes copies but no direct writes.
            let staging = define_texture(
                &transfers.table,
                (rect.width, rect.height),
                TextureUsage::SAMPLED | TextureUsage::COPY_SRC | TextureUsage::COPY_DST,
            )?;
            let table = transfers.table.clone();
            let mut record = || {
                let mut encoder = ir::CommandEncoder::new(&table);
                let from = table.texture_ref(staging).map_err(IR)?;
                let write = ir::TextureWrite::new(area, rect.width * 4, bytes).map_err(IR)?;
                encoder.write_texture(from, write).map_err(IR)?;
                encoder
                    .copy_texture_to_texture(from, area, table.texture_ref(to).map_err(IR)?, target)
                    .map_err(IR)?;
                transfers.commands.run(&encoder.finish().map_err(IR)?)
            };
            let result = record();
            transfers.release(staging);
            result
        })
    }
    fn readback(&mut self, image: &Image, rect: Rect) -> ResultBytes {
        let pixels = self.with(image, |transfers, texture| {
            transfers.commands.read_texture(texture)
        })?;
        if (rect.width, rect.height) == (image.width(), image.height()) {
            return Ok(pixels);
        }
        let stride = image.width() as usize * 4;
        let row = rect.width as usize * 4;
        let mut bytes = Vec::with_capacity(row * rect.height as usize);
        for y in rect.y..rect.y + rect.height {
            let start = y as usize * stride + rect.x as usize * 4;
            let row = pixels.get(start..start + row);
            bytes.extend_from_slice(row.ok_or("Short SGFX readback")?);
        }
        Ok(bytes)
    }
}

/// Waits for receipts away from the thread that submits.
pub(super) struct Waiter;
impl Waiter {
    pub(super) fn retire(&self, batch: &mut Vec<Retirement>, inbox: &Inbox) {
        for (retired, fence) in batch.drain(..) {
            let complete = fence.is_none_or(|fence| wait(&fence).is_ok());
            retired.finish(inbox, complete);
        }
    }
    pub(super) fn idle(&self) {}
}

impl Host {
    /// Open the outer Scarlet's GPU, which stays on this thread. `None` without
    /// one that SGFX can use.
    pub fn new(
        config: Config,
        wake: impl Fn() + Send + Sync + 'static,
    ) -> Result<Option<(Self, Endpoint)>, String> {
        let Some(gpu) = Gpu::open()? else {
            return Ok(None);
        };
        Self::open(gpu, config, wake, true).map(Some)
    }
}
