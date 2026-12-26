//! A window of the Scarlet window server as a hosted instance's display.
//!
//! The instance's screen is inside the standard ScarletUI frame, and it gets
//! the window's keyboard and pointer. If the window server draws with a GPU,
//! the instance has one too, and the window is drawn by it; otherwise the CPU
//! copies the instance's scanout. One thread owns the connection and the GPU.
mod gpu;

use crate::{
    input::{Input, InputSender, PointerButton},
    scanout::{Frames, GpuPresent, Output, Scanout, dimensions},
};
use gpu::Canvas;
use scarlet::{
    device::{
        graphics::{FramebufferConfig, PixelFormat},
        input::{
            abs_codes::{ABS_X, ABS_Y},
            event_types::{EV_ABS, EV_KEY, EV_REL, EV_SYN},
            key_codes::{BTN_LEFT, BTN_MIDDLE, BTN_RIGHT},
        },
        manager::DeviceManager,
    },
    interrupt::InterruptId,
};
use scarlet_ui_core::{
    event::{MouseButton, MouseEvent, WindowEvent},
    window_chrome::{ChromeRect, WindowChrome, chrome_insets},
};
use std::{
    io,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
        mpsc,
    },
    time::Duration,
};
use sws_client::{Connection, Event, InputEvent, SurfaceBuilder, WindowSizeLimits, window_state};

const APP_ID: &str = "org.scarlet-os.hosted";
const TITLE: &str = "Scarlet";
const DEVICE_NAME: &str = "sws-display";
const DISPLAY_NAME: &str = "Scarlet window";
/// Content size on a display with room for it, and the smallest, in logical
/// pixels.
const DEFAULT_SIZE: (u32, u32) = (1024, 640);
const MINIMUM_SIZE: (u32, u32) = (320, 200);
/// The display where the window server would place a new window.
const PREFERRED_OUTPUT: u32 = u32::MAX;
const POINTER_RANGE: u32 = 65536;
const REL_HWHEEL_HI_RES: u16 = 0x0c;
const REL_WHEEL_HI_RES: u16 = 0x0b;
const WHEEL_UNITS_PER_NOTCH: i32 = 120;
/// Everything the thread waits for wakes it.
const IDLE_WAIT: Duration = Duration::from_secs(3600);

type Stop = Box<dyn FnOnce() + Send>;
type SharedFrames = Arc<Mutex<Frames>>;

/// Replaced scanout, with its generation.
struct Mode {
    generation: u64,
    frames: SharedFrames,
}

/// A window whose instance has not registered its devices yet.
pub struct Window {
    connection: Connection,
    surface: u32,
    scale: u32,
    size: (u32, u32),
}

fn window_error(what: &str) -> impl FnOnce(sws_client::Error) -> io::Error {
    let what = what.to_owned();
    move |error| io::Error::other(format!("{what}: {error:?}"))
}

fn physical(logical: u32, scale: u32) -> u32 {
    (u64::from(logical) * u64::from(scale)).div_ceil(1000) as u32
}

impl Window {
    /// Open a window whose content has `size` physical pixels, by default a
    /// size that fits the display.
    pub fn open(size: Option<(u32, u32)>) -> io::Result<Self> {
        let connection = Connection::connect_default()
            .map_err(window_error("cannot reach the window server"))?;
        // Asking for the context also makes the display's own pixels the unit of
        // this connection's windows.
        let output = connection
            .output_context(PREFERRED_OUTPUT)
            .map_err(window_error("cannot get the display"))?;
        let scale = output.scale_milli;
        let screen = (output.mode.pixel_width, output.mode.pixel_height);
        let insets = chrome_insets(scale, true);
        let decoration = (insets.left + insets.right, insets.top + insets.bottom);
        let minimum = (
            physical(MINIMUM_SIZE.0, scale),
            physical(MINIMUM_SIZE.1, scale),
        );
        let (width, height) = size.unwrap_or_else(|| {
            let fit = |screen: u32, decoration: u32, size: u32, minimum: u32| {
                (screen / 5 * 4)
                    .saturating_sub(decoration)
                    .min(physical(size, scale))
                    .max(minimum)
            };
            (
                fit(screen.0, decoration.0, DEFAULT_SIZE.0, minimum.0),
                fit(screen.1, decoration.1, DEFAULT_SIZE.1, minimum.1),
            )
        });
        let size = (
            width.max(minimum.0) + decoration.0,
            height.max(minimum.1) + decoration.1,
        );
        let surface = SurfaceBuilder::new()
            .app_id(APP_ID)
            .app_name(TITLE)
            .size(size.0, size.1)
            .build(&connection)
            .map_err(window_error("cannot open a window"))?;
        connection
            .set_window_title(surface, TITLE)
            .and_then(|()| connection.set_window_has_alpha_content(surface, true))
            .and_then(|()| {
                connection.set_window_size_limits(
                    surface,
                    WindowSizeLimits {
                        min_width: minimum.0 + decoration.0,
                        min_height: minimum.1 + decoration.1,
                        ..Default::default()
                    },
                )
            })
            .map_err(window_error("cannot configure the window"))?;
        Ok(Self {
            connection,
            surface,
            scale,
            size,
        })
    }

    /// Register the window as the instance's display, GPU, keyboard and
    /// pointer. Closing the window calls `stop`.
    pub fn register(
        self,
        manager: &DeviceManager,
        input_irq: InterruptId,
        gpu_irq: InterruptId,
        stop: Stop,
    ) -> io::Result<()> {
        let insets = chrome_insets(self.scale, true);
        let content = insets
            .content(self.size.0, self.size.1)
            .ok_or_else(|| io::Error::other("the window has no content area"))?;
        let config = FramebufferConfig::new(content.width, content.height, PixelFormat::BGRA8888);
        let frames = Arc::new(Mutex::new(Frames::new(&config)));
        let requested = Arc::new(AtomicU64::new(dimensions(content.width, content.height)));
        let mode = Arc::new(Mutex::new(None));
        let waker = self.connection.event_waker();
        let damaged = waker.clone();
        let scanout = Scanout::new(
            DEVICE_NAME,
            DISPLAY_NAME,
            config,
            frames.clone(),
            Arc::new(move || damaged.wake()),
        )
        .map_err(io::Error::other)?;
        let input = InputSender::new(input_irq);
        input
            .register(POINTER_RANGE, POINTER_RANGE)
            .map_err(io::Error::other)?;
        let changed = Changes {
            frames,
            mode: mode.clone(),
            requested: requested.clone(),
        };
        let gpu_waker = waker.clone();
        let (opened, gpu) = mpsc::sync_channel(1);
        std::thread::Builder::new()
            .name("scarlet-window".into())
            .stack_size(crate::sgfx::DRIVER_STACK)
            .spawn(move || {
                let canvas = match Canvas::open(&self.connection, gpu_irq, gpu_waker) {
                    Ok(Some((canvas, endpoint))) => {
                        let _ = opened.send(Some(endpoint));
                        Some(canvas)
                    }
                    Ok(None) => {
                        let _ = opened.send(None);
                        None
                    }
                    Err(error) => {
                        eprintln!("scarlet: window: no GPU: {error}");
                        let _ = opened.send(None);
                        None
                    }
                };
                let result = View::new(self, canvas, changed, input).and_then(View::run);
                if let Err(error) = result {
                    eprintln!("scarlet: window: {error}");
                }
                stop();
            })?;
        let endpoint = gpu.recv().map_err(io::Error::other)?;
        let present = match endpoint {
            Some(endpoint) => {
                endpoint.register().map_err(io::Error::other)?;
                Some(Box::new(move |resource, region, owners| {
                    endpoint.begin_present(resource, region, owners)
                }) as GpuPresent)
            }
            None => None,
        };
        manager.register_device(Arc::new(Output::new(
            scanout,
            present,
            requested,
            Box::new(move |generation, _, frames| {
                let mut next = mode.lock().unwrap();
                if next
                    .as_ref()
                    .is_none_or(|mode: &Mode| mode.generation < generation)
                {
                    *next = Some(Mode { generation, frames });
                }
                drop(next);
                waker.wake();
            }),
        )));
        Ok(())
    }
}

/// What the instance's display and its window tell each other.
struct Changes {
    frames: SharedFrames,
    mode: Arc<Mutex<Option<Mode>>>,
    requested: Arc<AtomicU64>,
}

/// The window's thread.
struct View {
    window: Window,
    state: u32,
    configured: Option<(u32, u32)>,
    closed: bool,
    /// The GPU that draws the window, if there is one.
    canvas: Option<Canvas>,

    chrome: WindowChrome,
    /// The rendered frame, transparent where the content shows.
    frame: Vec<u8>,
    frame_changed: bool,

    frames: SharedFrames,
    generation: u64,
    mode: Arc<Mutex<Option<Mode>>>,
    requested: Arc<AtomicU64>,
    /// The frame callback the next commit waits for.
    pending_callback: Option<u64>,
    callbacks: u64,

    input: InputSender,
    pointer: (i32, i32),
    guest_buttons: u32,
    frame_pressed: bool,
    wheel: (i32, i32),
}

fn frame(window: &Window, state: u32) -> io::Result<WindowChrome> {
    let decorated = state & (window_state::FULLSCREEN | window_state::TABLET_MANAGED) == 0;
    let (width, height) = window.size;
    WindowChrome::new(TITLE, width, height, window.scale, decorated, true).map_err(io::Error::other)
}

impl View {
    fn new(
        window: Window,
        canvas: Option<Canvas>,
        changes: Changes,
        input: InputSender,
    ) -> io::Result<Self> {
        Ok(Self {
            chrome: frame(&window, 0)?,
            window,
            state: 0,
            configured: None,
            closed: false,
            canvas,
            frame: Vec::new(),
            frame_changed: true,
            frames: changes.frames,
            generation: 0,
            mode: changes.mode,
            requested: changes.requested,
            pending_callback: None,
            callbacks: 0,
            input,
            pointer: (0, 0),
            guest_buttons: 0,
            frame_pressed: false,
            wheel: (0, 0),
        })
    }

    fn run(mut self) -> io::Result<()> {
        self.draw_all()?;
        loop {
            let connection = self.window.connection.clone();
            connection
                .dispatch()
                .map_err(window_error("lost the window server"))?;
            while let Some(event) = connection.poll_event() {
                self.event(event)?;
            }
            if self.closed {
                return Ok(());
            }
            self.configure()?;
            self.replace_scanout();
            if let Some(canvas) = &mut self.canvas {
                canvas.dispatch();
            }
            self.draw()?;
            connection
                .wait_for_window_events(IDLE_WAIT)
                .map_err(window_error("lost the window server"))?;
        }
    }

    fn event(&mut self, event: Event) -> io::Result<()> {
        let surface = self.window.surface;
        if let Some(canvas) = &mut self.canvas {
            let mut lost = false;
            let handled = canvas.event(&event, &mut lost)?;
            if lost {
                self.pending_callback = None;
            }
            if handled {
                return Ok(());
            }
        }
        match event {
            Event::Input(event) if event.surface_id == surface => self.input(event)?,
            Event::FocusChanged { window_id, .. } if window_id != surface => {
                self.input.send(Input::ReleaseAll);
                self.guest_buttons = 0;
                self.wheel = (0, 0);
            }
            Event::FrameDone {
                surface_id,
                callback_id,
                ..
            } if surface_id == surface && self.pending_callback == Some(callback_id) => {
                self.pending_callback = None;
            }
            Event::SurfaceConfigure {
                surface_id,
                width,
                height,
            } if surface_id == surface => self.configured = Some((width, height)),
            Event::SurfaceStateChanged {
                surface_id,
                state_flags,
            } if surface_id == surface => {
                self.state = state_flags;
                self.configured.get_or_insert(self.window.size);
            }
            Event::OutputScaleChanged { scale_milli } if scale_milli != self.window.scale => {
                self.window.scale = scale_milli;
                self.configured.get_or_insert(self.window.size);
            }
            Event::WindowCloseRequested { window_id } if window_id == surface => {
                self.closed = true;
            }
            Event::SurfaceDestroyed { surface_id } if surface_id == surface => self.closed = true,
            _ => {}
        }
        Ok(())
    }

    fn input(&mut self, event: InputEvent) -> io::Result<()> {
        match (event.type_, event.code) {
            (EV_ABS, ABS_X) => self.pointer.0 = event.value,
            (EV_ABS, ABS_Y) => {
                self.pointer.1 = event.value;
                self.motion()?;
            }
            (EV_KEY, code @ (BTN_LEFT | BTN_MIDDLE | BTN_RIGHT)) => {
                self.button(code, event.value != 0)?;
            }
            (EV_KEY, code) => {
                let (down, repeat) = (event.value != 0, event.value == 2);
                self.input.send(Input::Key(code, down, repeat));
            }
            (EV_REL, REL_WHEEL_HI_RES) => self.wheel.1 += event.value,
            (EV_REL, REL_HWHEEL_HI_RES) => self.wheel.0 += event.value,
            (EV_SYN, _) => self.scroll(),
            _ => {}
        }
        Ok(())
    }

    fn over_content(&self) -> bool {
        let content = self.chrome.content();
        let inside = |at: i32, start: u32, length: u32| {
            u32::try_from(at).is_ok_and(|at| at >= start && at - start < length)
        };
        inside(self.pointer.0, content.x, content.width)
            && inside(self.pointer.1, content.y, content.height)
    }

    fn motion(&mut self) -> io::Result<()> {
        let content = self.chrome.content();
        if self.guest_buttons != 0 || (self.over_content() && !self.frame_pressed) {
            let scale = |at: i32, start: u32, length: u32| {
                let at = i64::from(at) - i64::from(start);
                let last = i64::from(length) - 1;
                (at.clamp(0, last) * i64::from(POINTER_RANGE) / i64::from(length)) as i32
            };
            self.input.send(Input::Motion(
                scale(self.pointer.0, content.x, content.width),
                scale(self.pointer.1, content.y, content.height),
            ));
        }
        let (x, y) = self.pointer;
        self.frame_mouse(MouseEvent::Moved { x, y })
    }

    fn button(&mut self, code: u16, down: bool) -> io::Result<()> {
        let button = match code {
            BTN_LEFT => PointerButton::Left,
            BTN_MIDDLE => PointerButton::Middle,
            _ => PointerButton::Right,
        };
        let mask = 1 << (code - BTN_LEFT);
        // A press keeps its receiver until the release.
        if self.guest_buttons & mask != 0
            || (down && !self.frame_pressed && (self.guest_buttons != 0 || self.over_content()))
        {
            if down {
                self.guest_buttons |= mask;
            } else {
                self.guest_buttons &= !mask;
            }
            self.input.send(Input::Button(button, down));
            return Ok(());
        }
        if code != BTN_LEFT || (!down && !self.frame_pressed) {
            return Ok(());
        }
        self.frame_pressed = down;
        let (x, y) = self.pointer;
        let (button, click_count) = (MouseButton::Left, 1);
        self.frame_mouse(if down {
            MouseEvent::ButtonPressed {
                button,
                x,
                y,
                click_count,
            }
        } else {
            MouseEvent::ButtonReleased {
                button,
                x,
                y,
                click_count,
            }
        })
    }

    fn scroll(&mut self) {
        let (x, y) = (
            self.wheel.0 / WHEEL_UNITS_PER_NOTCH,
            self.wheel.1 / WHEEL_UNITS_PER_NOTCH,
        );
        self.wheel.0 -= x * WHEEL_UNITS_PER_NOTCH;
        self.wheel.1 -= y * WHEEL_UNITS_PER_NOTCH;
        if (x != 0 || y != 0) && self.over_content() {
            self.input.send(Input::Wheel(x, y));
        }
    }

    fn frame_mouse(&mut self, event: MouseEvent) -> io::Result<()> {
        let (connection, surface) = (&self.window.connection, self.window.surface);
        for action in self.chrome.mouse(event) {
            match action {
                WindowEvent::CloseRequested => {
                    self.closed = true;
                    Ok(())
                }
                WindowEvent::MoveRequested => {
                    // The window server keeps the rest of this press.
                    self.frame_pressed = false;
                    connection.request_move_window(surface)
                }
                WindowEvent::MinimizeRequested => connection.minimize_window(surface),
                WindowEvent::MaximizeRequested | WindowEvent::RestoreRequested => {
                    if self.state & window_state::MAXIMIZED == 0 {
                        connection.maximize_window(surface)
                    } else {
                        connection.restore_window(surface)
                    }
                }
            }
            .map_err(window_error("cannot control the window"))?;
        }
        self.frame_changed |= self.chrome.has_dirty();
        Ok(())
    }

    /// Take a size or state from the window server.
    fn configure(&mut self) -> io::Result<()> {
        let Some(size) = self.configured.take() else {
            return Ok(());
        };
        if size != self.window.size {
            self.window
                .connection
                .resize_window(self.window.surface, size.0, size.1)
                .map_err(window_error("cannot resize the window"))?;
            self.window.size = self
                .window
                .connection
                .with_surface(self.window.surface, |surface| {
                    (surface.width(), surface.height())
                })
                .unwrap_or(size);
        }
        self.chrome = frame(&self.window, self.state)?;
        let content = self.chrome.content();
        self.requested
            .store(dimensions(content.width, content.height), Ordering::Release);
        self.draw_all()
    }

    fn replace_scanout(&mut self) {
        if let Some(mode) = self.mode.lock().unwrap().take()
            && mode.generation > self.generation
        {
            self.generation = mode.generation;
            self.frames = mode.frames;
        }
    }

    /// Draw the frame and an empty content area, and the scanout after them.
    fn draw_all(&mut self) -> io::Result<()> {
        self.render_frame()?;
        if let Some(canvas) = &mut self.canvas {
            self.pending_callback = None;
            return canvas.resize(self.window.size, &self.chrome, &self.frame);
        }
        let content = self.chrome.content();
        let blank = vec![0; content.width as usize * 4];
        let painter = Painter::new(&self.chrome, &self.frame, self.window.size.0);
        self.window
            .connection
            .with_surface_mut(self.window.surface, |surface| {
                surface.with_buffer(|pixels, _, _| {
                    pixels.copy_from_slice(&self.frame);
                    for y in 0..content.height {
                        painter.row(pixels, 0, y, &blank);
                    }
                })
            });
        self.frames.lock().unwrap().damage_all();
        self.pending_callback = None;
        self.commit(ChromeRect {
            x: 0,
            y: 0,
            width: self.window.size.0,
            height: self.window.size.1,
        })
    }

    /// Draw what changed, once for each time the window server presents.
    fn draw(&mut self) -> io::Result<()> {
        if self.canvas.is_some() {
            return self.draw_with_gpu();
        }
        if self.frame_changed {
            self.render_frame()?;
            // Only the controls in the title bar change by themselves.
            let height = self.chrome.content().y;
            let bytes = self.window.size.0 as usize * 4 * height as usize;
            self.window
                .connection
                .with_surface_mut(self.window.surface, |surface| {
                    surface.with_buffer(|pixels, _, _| {
                        pixels[..bytes].copy_from_slice(&self.frame[..bytes]);
                    })
                });
            self.commit(ChromeRect {
                x: 0,
                y: 0,
                width: self.window.size.0,
                height,
            })?;
        }
        if self.pending_callback.is_some() {
            return Ok(());
        }
        let content = self.chrome.content();
        let painter = Painter::new(&self.chrome, &self.frame, self.window.size.0);
        let damage = self
            .window
            .connection
            .with_surface_mut(self.window.surface, |surface| {
                surface.with_buffer(|pixels, _, _| {
                    self.frames.lock().unwrap().take_rows(
                        content.width,
                        content.height,
                        |x, y, row| painter.row(pixels, x, y, row),
                    )
                })
            })
            .flatten();
        let Some(damage) = damage else {
            return Ok(());
        };
        self.commit(ChromeRect {
            x: content.x + damage.x,
            y: content.y + damage.y,
            width: damage.width,
            height: damage.height,
        })?;
        self.callbacks += 1;
        self.pending_callback = Some(self.callbacks);
        self.window
            .connection
            .request_frame(self.window.surface, self.callbacks)
            .map_err(window_error("cannot follow the display"))
    }

    fn draw_with_gpu(&mut self) -> io::Result<()> {
        let content = self.chrome.content();
        if self.frame_changed {
            self.render_frame()?;
            let bytes = self.window.size.0 as usize * 4 * content.y as usize;
            if let Some(canvas) = &self.canvas {
                canvas.write_frame(&self.frame[..bytes], content.y)?;
            }
        }
        let Some(canvas) = &mut self.canvas else {
            return Ok(());
        };
        if self.pending_callback.is_some() {
            return Ok(());
        }
        canvas.write_scanout(&self.frames, content)?;
        if canvas.draw(&self.window, self.callbacks + 1)? {
            self.callbacks += 1;
            self.pending_callback = Some(self.callbacks);
        }
        Ok(())
    }

    fn render_frame(&mut self) -> io::Result<()> {
        self.frame_changed = false;
        if let Some(buffer) = self.chrome.render() {
            self.frame.clear();
            self.frame.extend_from_slice(buffer.data());
        }
        let bytes = self.window.size.0 as usize * self.window.size.1 as usize * 4;
        if self.frame.len() != bytes {
            return Err(io::Error::other("cannot render the window frame"));
        }
        Ok(())
    }

    fn commit(&self, region: ChromeRect) -> io::Result<()> {
        self.window
            .connection
            .commit_region(
                self.window.surface,
                region.x,
                region.y,
                region.width,
                region.height,
            )
            .map_err(window_error("cannot present the window"))
    }
}

/// Puts content under the frame.
struct Painter<'a> {
    content: ChromeRect,
    /// The part of the window inside its rounded corners.
    clip: &'a [ChromeRect],
    frame: &'a [u8],
    stride: usize,
    /// The first window row where a corner can cover the content.
    corners: u32,
}

impl<'a> Painter<'a> {
    fn new(chrome: &'a WindowChrome, frame: &'a [u8], width: u32) -> Self {
        let content = chrome.content();
        Self {
            content,
            clip: chrome.clip(),
            frame,
            stride: width as usize * 4,
            corners: (content.y + content.height).saturating_sub(chrome.margin()),
        }
    }

    fn row(&self, window: &mut [u8], x: u32, y: u32, content: &[u8]) {
        let (x, y) = (self.content.x + x, self.content.y + y);
        let start = y as usize * self.stride + x as usize * 4;
        let range = start..start + content.len();
        let target = window[range.clone()].chunks_exact_mut(4);
        let content = content.chunks_exact(4);
        if y < self.corners {
            for (target, pixel) in target.zip(content) {
                target.copy_from_slice(&[pixel[0], pixel[1], pixel[2], 0xff]);
            }
            return;
        }
        let Some(clip) = self
            .clip
            .iter()
            .find(|band| (band.y..band.y + band.height).contains(&y))
        else {
            return;
        };
        let visible = clip.x..clip.x + clip.width;
        let frame = self.frame[range].chunks_exact(4);
        for (x, ((target, pixel), frame)) in (x..).zip(target.zip(content).zip(frame)) {
            if visible.contains(&x) {
                let under = 255 - u32::from(frame[3]);
                for channel in 0..3 {
                    let content = u32::from(pixel[channel]) * under / 255;
                    target[channel] = (u32::from(frame[channel]) + content).min(255) as u8;
                }
                target[3] = 0xff;
            }
        }
    }
}
