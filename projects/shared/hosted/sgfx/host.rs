//! The SGFX execution thread owns the device context, its images and its sessions.
use super::{
    Config, Endpoint,
    backend::{Fence, Gpu, Image, Scanout, Waiter},
    session::{ResourceRead, Session},
    transport::{Command, Inbox, Rect, Request, ResultBytes},
};
use std::{
    collections::BTreeMap,
    sync::{Arc, mpsc},
};

pub(super) type Images = BTreeMap<u64, Image>;

/// What follows the GPU work accepted before it.
pub(super) enum Retired {
    Reply(u64, ResultBytes),
    #[cfg(target_os = "scarlet")]
    Call(Box<dyn FnOnce(bool) + Send>),
}
pub(super) type Retirement = (Retired, Option<Fence>);

impl Retired {
    /// `complete` is false when the work's outcome is unknown.
    pub(super) fn finish(self, inbox: &Inbox, complete: bool) {
        match self {
            Self::Reply(id, result) if complete => inbox.done(id, result),
            Self::Reply(id, result) => {
                inbox.done(id, result.and(Err("SGFX host execution failed")));
            }
            #[cfg(target_os = "scarlet")]
            Self::Call(call) => call(complete),
        }
    }
}

pub struct Host {
    config: Config,
    gpu: Gpu,
    images: Images,
    sessions: BTreeMap<u64, Session>,
    pub(super) requests: Option<mpsc::Receiver<Request>>,
    // FIFO retirement preserves submission and lease ordering without waiting
    // for the GPU on the command dispatch thread.
    retirement: Option<mpsc::Sender<Retirement>>,
    retirement_thread: Option<std::thread::JoinHandle<()>>,
}
impl Host {
    pub(super) fn open(
        gpu: Gpu,
        config: Config,
        wake: impl Fn() + Send + Sync + 'static,
        presentation: bool,
    ) -> Result<(Self, Endpoint), String> {
        let (endpoint, requests, inbox) = Endpoint::pair(config.irq, presentation, wake);
        let (retirement, pending) = mpsc::channel();
        let waiter = gpu.waiter();
        let retirement_thread = std::thread::Builder::new()
            .name("scarlet-gpu-completion".into())
            .stack_size(super::DRIVER_STACK)
            .spawn(move || retire_submissions(waiter, inbox, pending))
            .map_err(|error| error.to_string())?;
        Ok((
            Self {
                config,
                gpu,
                images: Images::new(),
                sessions: BTreeMap::new(),
                requests: Some(requests),
                retirement: Some(retirement),
                retirement_thread: Some(retirement_thread),
            },
            endpoint,
        ))
    }
    /// Process one event-loop turn. True means a present was submitted, not
    /// completed. Replies retire the source read after queue completion.
    #[cfg(not(target_os = "scarlet"))]
    pub fn dispatch(&mut self, scanout: &Scanout) -> bool {
        // Each request has one corresponding wake on the host's owning thread.
        self.requests
            .as_ref()
            .unwrap()
            .try_recv()
            .is_ok_and(|request| self.handle(request, Some(scanout)))
    }
    /// Process everything the guest has asked for. True means a present was
    /// submitted, not completed.
    #[cfg(target_os = "scarlet")]
    pub fn dispatch(&mut self, scanout: &Scanout) -> bool {
        let mut presented = false;
        while let Ok(request) = self.requests.as_ref().unwrap().try_recv() {
            presented |= self.handle(request, Some(scanout));
        }
        presented
    }
    #[cfg(target_os = "scarlet")]
    pub(super) fn gpu(&self) -> &Gpu {
        &self.gpu
    }
    /// Call `call` off this thread once `fence` and all work before it retired.
    #[cfg(target_os = "scarlet")]
    pub(crate) fn after(&self, fence: Fence, call: impl FnOnce(bool) + Send + 'static) {
        self.retire(Retired::Call(Box::new(call)), Some(fence));
    }
    fn retire(&self, retired: Retired, fence: Option<Fence>) {
        self.retirement
            .as_ref()
            .unwrap()
            .send((retired, fence))
            .expect("SGFX completion thread stopped before shutdown");
    }
    pub(super) fn handle(&mut self, request: Request, scanout: Option<&Scanout>) -> bool {
        if let Some(trace) = self.config.trace {
            let fields = (|| {
                let (event, w, h) = match &request.command {
                    Command::Execute { words, .. } => {
                        return Some((
                            "gpu_execute_receive",
                            words.first().copied().unwrap_or(0),
                            std::mem::size_of_val(words.as_slice()) as u64,
                        ));
                    }
                    Command::CreateImage(_, w, h) => ("gpu_create_receive", *w, *h),
                    Command::Present(_, r) => ("gpu_present_receive", r.width, r.height),
                    Command::Upload(_, r, _) => ("gpu_upload_receive", r.width, r.height),
                    Command::Readback(_, r) => ("gpu_readback_receive", r.width, r.height),
                    _ => return None,
                };
                Some((event, u64::from(w), u64::from(h)))
            })();
            trace(request.id, fields);
        }
        let present = matches!(request.command, Command::Present(..));
        let mut fence = None;
        let result = self.execute(request.command, scanout, &mut fence);
        let presented = present && result.is_ok();
        self.retire(Retired::Reply(request.id, result), fence);
        presented
    }
    fn execute(
        &mut self,
        command: Command,
        scanout: Option<&Scanout>,
        fence: &mut Option<Fence>,
    ) -> ResultBytes {
        match command {
            Command::CreateImage(id, w, h) => {
                self.images.insert(id, self.gpu.create_image(w, h)?);
            }
            Command::CreateQueue(id) => {
                self.sessions.insert(id, Session::new(&self.gpu)?);
            }
            Command::DropQueue(id) => {
                self.sessions.remove(&id);
            }
            Command::DropImage(id) => {
                if let Some(scanout) = scanout {
                    self.gpu.forget(id, scanout);
                }
                self.images.remove(&id);
            }
            Command::Execute {
                queue,
                words,
                attachments,
            } => {
                // These metadata and packet assembly opcodes cannot submit work.
                // Everything else keeps the backend's fence for recordings
                // (including partial failures) and for an empty ordered checkpoint.
                if !matches!(
                    words.first().copied(),
                    Some(
                        super::wire::START
                            | super::wire::APPEND
                            | super::wire::SNAPSHOT
                            | super::wire::MAP
                            | super::wire::UNMAP
                    )
                ) {
                    *fence = self.gpu.checkpoint();
                }
                let session = self.sessions.get_mut(&queue).ok_or("Unknown SGFX queue")?;
                if let [
                    kind @ (super::wire::READ_BUFFER | super::wire::READ_TEXTURE),
                    slot,
                    offset,
                    len,
                    destination,
                ] = words.as_slice()
                {
                    let len = usize::try_from(*len).map_err(|_| "Invalid readback length")?;
                    if len == 0 || len > super::wire::MAX_READBACK {
                        return Err("Invalid readback length");
                    }
                    let target = self
                        .images
                        .get(destination)
                        .ok_or("Unknown readback image")?;
                    let row = target.width() as usize * 4;
                    if len.div_ceil(row) != target.height() as usize {
                        return Err("Invalid readback extent");
                    }
                    let read = session.read_resource(
                        *kind,
                        u32::try_from(*slot).map_err(|_| "Invalid SGFX slot")?,
                        *offset,
                        len,
                        &attachments,
                        &self.images,
                        target,
                    )?;
                    *fence = match read {
                        ResourceRead::Image(src) => self.gpu.copy(src, target)?,
                        ResourceRead::Bytes(mut bytes) => {
                            bytes.resize(row * target.height() as usize, 0);
                            let area = Rect {
                                x: 0,
                                y: 0,
                                width: target.width(),
                                height: target.height(),
                            };
                            self.gpu.upload(target, area, &bytes)?
                        }
                    };
                } else if !words.is_empty()
                    && let Some(submitted) = session.receive(&self.images, &attachments, words)?
                {
                    *fence = Some(submitted);
                }
            }
            Command::Readback(id, rect) => {
                let image = self.image(id)?;
                rect.check(image)?;
                return self.gpu.readback(image, rect);
            }
            Command::Upload(id, rect, bytes) => {
                let image = self.image(id)?;
                rect.check(image)?;
                if bytes.len() != rect.width as usize * rect.height as usize * 4 {
                    return Err("Invalid SGFX upload length");
                }
                *fence = self.gpu.upload(image, rect, &bytes)?;
            }
            Command::Present(id, rect) => {
                let src = self.image(id)?;
                // Resize may race an accepted present. Validate source damage
                // before converting it to destination coordinates.
                rect.check(src)?;
                let dst = scanout.ok_or("No SGFX scanout")?;
                *fence = self.gpu.present(id, src, rect, dst)?;
            }
        }
        Ok(Vec::new())
    }
    fn image(&self, id: u64) -> Result<&Image, &'static str> {
        self.images.get(&id).ok_or("Unknown SGFX image")
    }
}
impl Rect {
    fn check(&self, image: &Image) -> Result<(), &'static str> {
        let inside = |start: u32, length: u32, limit: u32| {
            length != 0 && start.checked_add(length).is_some_and(|end| end <= limit)
        };
        if inside(self.x, self.width, image.width()) && inside(self.y, self.height, image.height())
        {
            Ok(())
        } else {
            Err("Invalid SGFX texture region")
        }
    }
}
fn retire_submissions(waiter: Waiter, inbox: Arc<Inbox>, pending: mpsc::Receiver<Retirement>) {
    let mut batch = Vec::new();
    while let Ok(first) = pending.recv() {
        batch.push(first);
        batch.extend(pending.try_iter().take(31));
        waiter.retire(&mut batch, &inbox);
    }
    waiter.idle();
    inbox.close();
}

impl Drop for Host {
    fn drop(&mut self) {
        drop(self.requests.take());
        drop(self.retirement.take());
        if let Some(thread) = self.retirement_thread.take() {
            let _ = thread.join();
        }
    }
}
