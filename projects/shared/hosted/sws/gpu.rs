//! Drawing the window with the outer Scarlet's GPU.
use super::{SharedFrames, Window, window_error};
use crate::sgfx::{
    Config, Endpoint, Host,
    display::{Display, TARGETS, union},
};
use scarlet::device::graphics::output::DisplayRegion;
use scarlet_ui_core::window_chrome::{ChromeRect, WindowChrome};
use std::io;
use sws_client::{Connection, Event, EventWaker, Handle, SgfxBufferIdentity, SgfxDamageRect};
use sws_protocol::{SWS_PROTOCOL_VERSION, capabilities, compositor_backends};

fn gpu_error(error: &'static str) -> io::Error {
    io::Error::other(format!("cannot draw the window: {error}"))
}

fn region(rect: &ChromeRect) -> DisplayRegion {
    DisplayRegion::new(rect.x, rect.y, rect.width, rect.height)
}

#[derive(Clone, Copy, Default)]
struct Slot {
    registered: bool,
    /// The commit whose release the slot waits for.
    commit: Option<u64>,
    /// What changed in the window since the slot was drawn.
    stale: Option<DisplayRegion>,
}

pub(super) struct Canvas {
    // Dropped first: it waits for the work that uses the display's images.
    host: Host,
    display: Display,
    slots: [Slot; TARGETS],
    generation: u32,
    epoch: u32,
    commits: u64,
    /// What changed since the last commit.
    damage: Option<DisplayRegion>,
}

/// The compositor's epoch, if it takes images from the GPU.
fn compositor_epoch(connection: &Connection) -> Option<u32> {
    let server = connection.get_capabilities().ok()?;
    (server.protocol_version == SWS_PROTOCOL_VERSION
        && server.capabilities & capabilities::SGFX_SHARED_IMAGE != 0
        && server.compositor_backend == compositor_backends::SGFX
        && server.compositor_epoch != 0)
        .then_some(server.compositor_epoch)
}

impl Canvas {
    /// `None` if the outer Scarlet draws without a GPU.
    pub(super) fn open(
        connection: &Connection,
        irq: u32,
        waker: EventWaker,
    ) -> Result<Option<(Self, Endpoint)>, String> {
        let Some(epoch) = compositor_epoch(connection) else {
            return Ok(None);
        };
        let config = Config { irq, trace: None };
        let Some((host, endpoint)) = Host::new(config, move || waker.wake())? else {
            return Ok(None);
        };
        let canvas = Self {
            display: Display::new(&host)?,
            host,
            slots: Default::default(),
            generation: 0,
            epoch,
            commits: 0,
            damage: None,
        };
        Ok(Some((canvas, endpoint)))
    }

    /// Do what the instance has asked its GPU for.
    pub(super) fn dispatch(&mut self) {
        self.host.dispatch(&self.display);
    }

    /// Take a new layout of the window, with its rendered frame.
    pub(super) fn resize(
        &mut self,
        size: (u32, u32),
        chrome: &WindowChrome,
        frame: &[u8],
    ) -> io::Result<()> {
        let content = region(&chrome.content());
        self.display
            .resize(&self.host, size, content, chrome.clip().iter().map(region))
            .and_then(|()| self.display.write_frame(frame, size.1))
            .map_err(gpu_error)?;
        self.renew()
    }

    /// Give the images new identities. The window server drops the old ones.
    fn renew(&mut self) -> io::Result<()> {
        self.generation = self
            .generation
            .checked_add(1)
            .ok_or_else(|| gpu_error("too many window sizes"))?;
        self.slots = Default::default();
        Ok(())
    }

    pub(super) fn write_frame(&self, frame: &[u8], height: u32) -> io::Result<()> {
        self.display.write_frame(frame, height).map_err(gpu_error)
    }

    /// Take what the instance drew with its CPU.
    pub(super) fn write_scanout(
        &self,
        frames: &SharedFrames,
        content: ChromeRect,
    ) -> io::Result<()> {
        let mut pixels = Vec::new();
        let damage =
            frames
                .lock()
                .unwrap()
                .take_rows(content.width, content.height, |_, _, row| {
                    pixels.extend_from_slice(row)
                });
        match damage {
            Some(damage) => self
                .display
                .write_content(damage, &pixels)
                .map_err(gpu_error),
            None => Ok(()),
        }
    }

    /// Handle an event about the window's images. False for any other event.
    /// `lost` is set if a requested frame callback may never come.
    pub(super) fn event(&mut self, event: &Event, lost: &mut bool) -> io::Result<bool> {
        let (id, generation, epoch, serial, rejected) = match *event {
            Event::SgfxBufferReleased {
                buffer_id,
                generation,
                compositor_epoch,
                commit_serial,
                ..
            } => (buffer_id, generation, compositor_epoch, commit_serial, None),
            Event::SgfxFrameRejected {
                buffer_id,
                generation,
                compositor_epoch,
                commit_serial,
                code,
                ..
            } => (
                buffer_id,
                generation,
                compositor_epoch,
                commit_serial,
                Some(code),
            ),
            Event::SgfxBackendLost { compositor_epoch } => {
                if compositor_epoch > self.epoch {
                    self.epoch = compositor_epoch;
                    self.renew()?;
                    self.damage = Some(self.whole()?);
                    *lost = true;
                }
                return Ok(true);
            }
            _ => return Ok(false),
        };
        if (generation, epoch) != (self.generation, self.epoch) {
            return Ok(true);
        }
        let slot = (id as usize)
            .checked_sub(1)
            .and_then(|index| self.slots.get_mut(index))
            .filter(|slot| slot.commit == Some(serial));
        if let Some(slot) = slot {
            slot.commit = None;
            if let Some(code) = rejected {
                eprintln!("scarlet: window: the window server refused a frame: {code}");
                self.damage = Some(self.whole()?);
                *lost = true;
            }
        }
        Ok(true)
    }

    fn whole(&self) -> io::Result<DisplayRegion> {
        let image = self.display.target(0).map_err(gpu_error)?;
        Ok(DisplayRegion::new(0, 0, image.width(), image.height()))
    }

    /// Draw what changed. The window server gets it when the GPU is done,
    /// followed by a request for frame callback `callback`. False without a
    /// change or a free image.
    pub(super) fn draw(&mut self, window: &Window, callback: u64) -> io::Result<bool> {
        if let Some(damage) = self.display.take_damage() {
            self.damage = Some(union(self.damage, damage));
        }
        let Some(damage) = self.damage else {
            return Ok(false);
        };
        let Some(index) = self.slots.iter().position(|slot| slot.commit.is_none()) else {
            return Ok(false);
        };
        let identity = SgfxBufferIdentity {
            window_id: window.surface,
            buffer_id: index as u32 + 1,
            generation: self.generation,
            compositor_epoch: self.epoch,
        };
        if !self.slots[index].registered {
            let image = self.display.target(index).map_err(gpu_error)?;
            let shared = image
                .duplicate_shared_handle()
                .map_err(|error| io::Error::other(format!("cannot share an image: {error}")))?;
            // SAFETY: the handle leaves its owner here.
            let handle = unsafe { Handle::from_raw(shared.as_raw()) }
                .map_err(|error| io::Error::other(format!("cannot share an image: {error:?}")))?;
            std::mem::forget(shared);
            window
                .connection
                .register_sgfx_buffer(identity, image.width(), image.height(), &handle)
                .map_err(window_error("cannot share an image"))?;
            self.slots[index].registered = true;
            self.slots[index].stale = Some(self.whole()?);
        }
        for slot in self.slots.iter_mut().filter(|slot| slot.registered) {
            slot.stale = Some(union(slot.stale, damage));
        }
        let stale = self.slots[index].stale.take().unwrap_or(damage);
        let fence = self.display.compose(index, stale).map_err(gpu_error)?;
        self.commits += 1;
        self.slots[index].commit = Some(self.commits);
        self.damage = None;

        let (connection, surface, serial) =
            (window.connection.clone(), window.surface, self.commits);
        let rect = SgfxDamageRect::new(
            damage.x as i32,
            damage.y as i32,
            damage.width,
            damage.height,
        );
        self.host.after(fence, move |complete| {
            let sent = complete
                && connection
                    .commit_sgfx_frame(identity, serial, &[rect])
                    .and_then(|()| connection.request_frame(surface, callback))
                    .is_ok();
            if !sent {
                eprintln!("scarlet: window: a frame was lost");
            }
        });
        Ok(true)
    }
}
