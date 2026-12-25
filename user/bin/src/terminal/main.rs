//! Terminal - GUI terminal emulator backed by a PTY.

#![no_std]
#![no_main]

extern crate alloc;
extern crate scarlet_std as std;

mod keyboard;
mod typography;
mod viewport;
mod vt;

use alloc::boxed::Box;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;
use core::any::Any;
use core::f32;
use core::sync::atomic::{AtomicBool, Ordering};
use core::time::Duration;

use scarlet_ui::{
    Application, ApplicationRunExt, Color, ComponentElement, Element, KeyCode, KeyEvent,
    PlatformWindow, Rect, SWSPlatformWindow, Scene, Size, State, StateId, TextGrid, TextGridBuffer,
    TextGridCell, TextGridCursor, View, ViewExt, Window, WindowContentLayout, WindowContext,
    WindowGroup, text_grid_cell_width, wake_application,
};
use std::fs::File;
use std::handle::Handle;
use std::io::Read;
use std::ipc::{ProcessControl, send_process_control};
use std::pty::{PtyMaster, PtyPair, PtySlave};
use std::sync::Mutex;
use std::task::{WAIT_NOHANG, create_session, execve, exit, fork, process_group_id, waitpid};
use std::{format, println, thread};
use vt::VtScreen;

const DEFAULT_WINDOW_WIDTH: u32 = 900;
const DEFAULT_WINDOW_HEIGHT: u32 = 620;
const DEFAULT_FONT_SIZE: f32 = 16.0;
const MIN_FONT_SIZE: f32 = 10.0;
const MAX_FONT_SIZE: f32 = 28.0;
const TERMINAL_WINDOW_DECORATED: bool = true;
const TERM_ENV: &str = "TERM=xterm-256color";

#[derive(Clone, Copy, Debug)]
struct TerminalTextInput {
    window_id: u32,
    context_id: u32,
    serial: u32,
    last_cursor_rect: Option<(i32, i32, u32, u32)>,
}

#[derive(Clone, Debug)]
struct TerminalPreedit {
    text: String,
    cursor_byte: u32,
    anchor_byte: u32,
    spans: Vec<u8>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct TerminalMetrics {
    cell_width: f32,
    cell_height: f32,
    font_size: f32,
}

impl TerminalMetrics {
    fn default() -> Self {
        Self::with_font_size(DEFAULT_FONT_SIZE)
    }

    fn with_font_size(font_size: f32) -> Self {
        let cell = typography::cell_size(font_size, typography::font_stack());
        Self {
            cell_width: cell.width,
            cell_height: cell.height,
            font_size,
        }
    }

    fn with_font_delta(self, delta: f32) -> Self {
        let font_size = (self.font_size + delta).clamp(MIN_FONT_SIZE, MAX_FONT_SIZE);
        Self::with_font_size(font_size)
    }
}

#[derive(Clone)]
struct TerminalApp {
    grid: State<TextGridBuffer>,
    cursor: State<TextGridCursor>,
    metrics: State<TerminalMetrics>,
    keyboard_pan: State<f32>,
    screen: Arc<Mutex<VtScreen>>,
    master_writer: Arc<Mutex<Option<File>>>,
    window_size: Arc<Mutex<(u32, u32)>>,
    text_input: Arc<Mutex<Option<TerminalTextInput>>>,
    show_input_panel: Arc<AtomicBool>,
    input_focused: State<bool>,
    preedit: Arc<Mutex<Option<TerminalPreedit>>>,
    child_task: Arc<OwnedChildTask>,
}

impl TerminalApp {
    fn new() -> Self {
        let foreground = Color::rgb(230, 232, 235);
        let background = Color::rgb(12, 14, 18);
        let metrics = TerminalMetrics::default();
        let (columns, rows) = grid_dimensions(DEFAULT_WINDOW_WIDTH, DEFAULT_WINDOW_HEIGHT, metrics);
        let screen = Arc::new(Mutex::new(VtScreen::new(columns, rows)));
        let mut grid = screen.lock().view_grid();
        grid.write_text(0, 0, "Starting Terminal...", foreground, background);
        Self {
            grid: State::new(StateId::new(0), grid),
            cursor: State::new(StateId::new(1), TextGridCursor::new(0, 1)),
            metrics: State::new(StateId::new(2), metrics),
            keyboard_pan: State::new(StateId::new(3), 0.0),
            screen,
            master_writer: Arc::new(Mutex::new(None)),
            window_size: Arc::new(Mutex::new((DEFAULT_WINDOW_WIDTH, DEFAULT_WINDOW_HEIGHT))),
            text_input: Arc::new(Mutex::new(None)),
            show_input_panel: Arc::new(AtomicBool::new(false)),
            input_focused: State::new(StateId::new(4), true),
            preedit: Arc::new(Mutex::new(None)),
            child_task: Arc::new(OwnedChildTask::new()),
        }
    }

    fn set_status(&self, message: &str) {
        let foreground = Color::rgb(230, 232, 235);
        let background = Color::rgb(12, 14, 18);
        self.grid.update(|grid| {
            grid.clear(TextGridCell::blank(foreground, background));
            grid.write_text(0, 0, message, foreground, background);
        });
        self.cursor.set(TextGridCursor::new(0, 1));
    }

    fn start_pty_session(&self) {
        let PtyPair {
            master,
            slave,
            slave_path,
        } = match PtyPair::open() {
            Ok(pair) => pair,
            Err(error) => {
                println!("[terminal] PtyPair::open failed: {}", error);
                self.set_status("PTY open failed");
                return;
            }
        };

        let metrics = self.metrics.get();
        let (width, height) = *self.window_size.lock();
        let (columns, rows) = grid_dimensions(width, height, metrics);
        if let Err(error) = master.set_winsize(columns as u16, rows as u16) {
            println!("[terminal] set_winsize failed: {}", error);
        }

        let master_handle = master.as_file().as_raw();
        let writer = match master.as_file().clone_handle().and_then(File::from_handle) {
            Ok(file) => file,
            Err(error) => {
                println!("[terminal] failed to duplicate PTY master: {:?}", error);
                self.set_status("PTY duplicate failed");
                return;
            }
        };
        let writer_handle = writer.as_raw();
        *self.master_writer.lock() = Some(writer);

        let shell_pid = spawn_shell(slave, master_handle, writer_handle);
        if shell_pid < 0 {
            self.set_status("Failed to start shell");
            return;
        }
        self.child_task.set(shell_pid as u32);
        println!(
            "[terminal] opened {} and started shell pid={}",
            slave_path, shell_pid
        );

        start_reader_thread(
            master,
            self.screen.clone(),
            self.grid.clone(),
            self.cursor.clone(),
            self.preedit.clone(),
        );
    }

    fn finish_child_task(&self) {
        self.child_task.finish();
    }

    fn refresh_text_input_state(&self, window: &mut SWSPlatformWindow) {
        let mut text_input = self.text_input.lock();
        let Some(state) = text_input.as_mut() else {
            return;
        };
        let cursor = if let Some(preedit) = self.preedit.lock().clone() {
            let columns = self.grid.get().columns();
            preedit_cursor_for_byte(
                self.screen.lock().cursor(),
                &preedit.text,
                preedit.anchor_byte,
                columns,
            )
        } else {
            self.cursor.get()
        };
        let metrics = self.metrics.get();
        let content_offset = WindowContentLayout::new(TERMINAL_WINDOW_DECORATED).offset();
        let x = (content_offset.x + cursor.column as f32 * metrics.cell_width) as i32;
        let y = (content_offset.y + cursor.row as f32 * metrics.cell_height
            - self.keyboard_pan.get()) as i32;
        let width = metrics.cell_width.max(1.0) as u32;
        let height = metrics.cell_height.max(1.0) as u32;
        let cursor_rect = (x, y, width, height);

        if state.last_cursor_rect == Some(cursor_rect) {
            return;
        }

        let _ = window.set_text_input_cursor_rect(state.context_id, x, y, width, height);
        let conn = window.connection_mut();
        let _ = conn.set_text_input_surrounding_text(state.context_id, 0, 0, "");
        let _ = conn.set_text_input_content_type(
            state.context_id,
            sws_protocol::text_input_content_hints::MULTILINE,
            sws_protocol::text_input_content_purpose::TERMINAL,
        );
        if conn
            .commit_text_input_state(state.context_id, state.serial)
            .is_ok()
        {
            state.serial = state.serial.saturating_add(1);
            state.last_cursor_rect = Some(cursor_rect);
        } else {
            // Repeat in the next cycle.
            wake_application();
        }
    }

    fn sync_managed_window_size(&self, window: &dyn PlatformWindow) {
        let managed = window.managed_size();
        let width = libm::floorf(managed.width.max(1.0)) as u32;
        let height = libm::floorf(managed.height.max(1.0)) as u32;
        let next_size = (width.max(1), height.max(1));

        let mut current_size = self.window_size.lock();
        if *current_size == next_size {
            return;
        }
        *current_size = next_size;
        drop(current_size);

        if let Some(state) = self.text_input.lock().as_mut() {
            state.last_cursor_rect = None;
        }
        resize_terminal(
            &self.screen,
            &self.grid,
            &self.cursor,
            &self.master_writer,
            &self.preedit,
            next_size.0,
            next_size.1,
            self.metrics.get(),
        );
    }
}

struct OwnedChildTask {
    pid: Mutex<Option<u32>>,
}

impl OwnedChildTask {
    fn new() -> Self {
        Self {
            pid: Mutex::new(None),
        }
    }

    fn set(&self, pid: u32) {
        *self.pid.lock() = Some(pid);
    }

    fn finish(&self) {
        let Some(pid) = self.pid.lock().take() else {
            return;
        };

        if reap_child_task(pid, 8) {
            return;
        }

        let _ = send_process_control(pid, ProcessControl::Terminate);
        if reap_child_task(pid, 16) {
            return;
        }

        let _ = send_process_control(pid, ProcessControl::Kill);
        let _ = reap_child_task(pid, 8);
    }
}

impl Drop for OwnedChildTask {
    fn drop(&mut self) {
        self.finish();
    }
}

impl View for TerminalApp {
    fn create_element(&self) -> Box<dyn Element> {
        Box::new(ComponentElement::new(self.clone()))
    }

    fn listenables(&self) -> alloc::vec::Vec<&dyn scarlet_ui::Listenable> {
        vec![
            &self.grid,
            &self.cursor,
            &self.metrics,
            &self.keyboard_pan,
            &self.input_focused,
        ]
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

impl Application for TerminalApp {
    fn scenes(&self) -> impl Scene {
        let writer = self.master_writer.clone();
        let screen = self.screen.clone();
        let grid = self.grid.clone();
        let cursor = self.cursor.clone();
        let metrics_state = self.metrics.clone();
        let window_size = self.window_size.clone();
        let preedit = self.preedit.clone();
        let show_input_panel = self.show_input_panel.clone();
        let input_focused = self.input_focused.clone();
        let click_focus = self.input_focused.clone();
        let mut terminal_cursor = self.cursor.get();
        terminal_cursor.visible &= self.input_focused.get();
        let metrics = self.metrics.get();
        let mut text_grid = TextGrid::new(self.grid.clone());
        if let Some(font) = typography::font_stack() {
            text_grid = text_grid.font_stack(font.clone());
        }
        WindowGroup::new(
            "main",
            Window::new(
                "Terminal",
                viewport::TerminalViewport {
                    caret: (self.input_focused.get() && self.cursor.get().visible).then(|| {
                        Rect::from_xywh(
                            self.cursor.get().column as f32 * metrics.cell_width,
                            self.cursor.get().row as f32 * metrics.cell_height,
                            metrics.cell_width,
                            metrics.cell_height,
                        )
                    }),
                    pan: self.keyboard_pan.clone(),
                    content: text_grid
                        .cell_size(metrics.cell_width, metrics.cell_height)
                        .font_size(metrics.font_size)
                        .background_color(Color::rgb(12, 14, 18))
                        .cursor(Some(terminal_cursor))
                        .cursor_color(Color::rgba_f32(0.85, 0.92, 1.0, 0.8))
                        .on_key(move |event| {
                            if !input_focused.get() {
                                return false;
                            }
                            write_key_event(
                                &writer,
                                &screen,
                                &grid,
                                &cursor,
                                &metrics_state,
                                &window_size,
                                &preedit,
                                event,
                            )
                        })
                        .on_click(move || {
                            // Setting the state wakes the runner, which reads the flag.
                            show_input_panel.store(true, Ordering::Release);
                            click_focus.set(true);
                        })
                        .frame(f32::INFINITY, f32::INFINITY),
                },
            )
            .app_id("org.scarlet-os.desktop.terminal")
            .decorated(TERMINAL_WINDOW_DECORATED)
            .size(Size::new(
                DEFAULT_WINDOW_WIDTH as f32,
                DEFAULT_WINDOW_HEIGHT as f32,
            )),
        )
    }

    fn init(&mut self) {
        self.start_pty_session();
    }

    fn on_window_created(&mut self, _ctx: &WindowContext, window: &mut dyn PlatformWindow) {
        let Some(window) = window.as_any_mut().downcast_mut::<SWSPlatformWindow>() else {
            return;
        };
        let window_id = window.surface_id();
        let Ok((context_id, serial)) = window
            .connection_mut()
            .create_text_input_context(window_id, 0)
        else {
            println!("[terminal] failed to create text-input context");
            return;
        };

        *self.text_input.lock() = Some(TerminalTextInput {
            window_id,
            context_id,
            serial,
            last_cursor_rect: None,
        });
        let _ = window
            .connection_mut()
            .accept_text_input_dismissal(context_id);

        self.refresh_text_input_state(window);

        if let Err(error) = window.connection_mut().enable_text_input(context_id) {
            println!("[terminal] failed to enable text-input: {:?}", error);
        } else {
            let _ = window.connection_mut().show_text_input_panel(context_id);
            println!(
                "[terminal] text-input enabled context={} window={}",
                context_id, window_id
            );
        }
    }

    fn on_focus_changed(&mut self, window_id: u32, _app_name: &str, _menu_titles: &str) {
        let Some(text_input) = *self.text_input.lock() else {
            return;
        };
        if text_input.window_id != window_id {
            return;
        }
        println!(
            "[terminal] focused text-input context={}",
            text_input.context_id
        );
        if let Some(state) = self.text_input.lock().as_mut() {
            state.last_cursor_rect = None;
        }
    }

    fn on_text_input_commit(
        &mut self,
        _ctx: &WindowContext,
        context_id: u32,
        _serial: u32,
        text: &str,
    ) {
        let Some(text_input) = *self.text_input.lock() else {
            return;
        };
        if text_input.context_id != context_id {
            return;
        }
        self.clear_preedit();
        println!("[terminal] text-input commit: {}", text);
        write_bytes(&self.master_writer, text.as_bytes());
    }

    fn on_text_input_dismissed(&mut self, _ctx: &WindowContext, context_id: u32, _serial: u32) {
        if self
            .text_input
            .lock()
            .is_some_and(|input| input.context_id == context_id)
        {
            self.input_focused.set(false);
            self.clear_preedit();
        }
    }

    fn on_text_input_preedit(
        &mut self,
        _ctx: &WindowContext,
        context_id: u32,
        _serial: u32,
        cursor_byte: u32,
        anchor_byte: u32,
        text: &str,
        spans: &[u8],
    ) {
        let Some(text_input) = *self.text_input.lock() else {
            return;
        };
        if text_input.context_id != context_id {
            return;
        }
        if text.is_empty() {
            self.clear_preedit();
        } else {
            *self.preedit.lock() = Some(TerminalPreedit {
                text: String::from(text),
                cursor_byte,
                anchor_byte,
                spans: spans.to_vec(),
            });
            refresh_terminal_view(&self.screen, &self.grid, &self.cursor, &self.preedit);
        }
    }

    fn on_text_input_delete_surrounding_text(
        &mut self,
        _ctx: &WindowContext,
        context_id: u32,
        _serial: u32,
        _before_bytes: u32,
        _after_bytes: u32,
    ) {
        let Some(text_input) = *self.text_input.lock() else {
            return;
        };
        if text_input.context_id == context_id {
            self.clear_preedit();
        }
    }

    fn on_window_resize(&mut self, _ctx: &WindowContext, _width: u32, _height: u32) {
        if let Some(state) = self.text_input.lock().as_mut() {
            state.last_cursor_rect = None;
        }
    }

    fn debug_logging(&self) -> bool {
        false
    }

    fn on_window_sync(&mut self, _ctx: &WindowContext, window: &mut dyn PlatformWindow) {
        self.sync_managed_window_size(window);
        let Some(window) = window.as_any_mut().downcast_mut::<SWSPlatformWindow>() else {
            return;
        };
        if self.show_input_panel.swap(false, Ordering::AcqRel)
            && let Some(text_input) = *self.text_input.lock()
        {
            let _ = window
                .connection_mut()
                .enable_text_input(text_input.context_id);
            let _ = window
                .connection_mut()
                .show_text_input_panel(text_input.context_id);
        }
        self.refresh_text_input_state(window);
    }
}

impl TerminalApp {
    fn clear_preedit(&self) {
        if self.preedit.lock().take().is_some() {
            refresh_terminal_view(&self.screen, &self.grid, &self.cursor, &self.preedit);
        }
    }
}

fn spawn_shell(slave: PtySlave, inherited_master_handle: i32, inherited_writer_handle: i32) -> i32 {
    match fork() {
        0 => {
            close_inherited_handle(inherited_master_handle);
            close_inherited_handle(inherited_writer_handle);
            let _ = create_session();
            setup_child_stdio(slave);
            let candidates = ["/bin/sh"];
            let env_strings = shell_environment();
            let env_refs: Vec<&str> = env_strings.iter().map(|s| s.as_str()).collect();
            for path in candidates {
                let argv = ["-sh"];
                let rc = execve(path, &argv, &env_refs);
                if rc == 0 {
                    break;
                }
            }
            println!("[terminal] failed to exec shell");
            exit(127);
        }
        pid => pid,
    }
}

fn shell_environment() -> Vec<String> {
    let mut env = Vec::new();
    let mut has_term = false;
    let mut has_prompt = false;

    for (key, value) in std::env::vars() {
        has_prompt |= key == "PS1";
        if key == "TERM" {
            has_term = true;
            env.push(String::from(TERM_ENV));
        } else {
            env.push(format!("{key}={value}"));
        }
    }

    if !has_term {
        env.push(String::from(TERM_ENV));
    }

    if !has_prompt && let Some(user) = std::env::var("USER") {
        let mark = if user == "root" { '#' } else { '$' };
        env.push(format!("PS1={user}{mark} "));
    }

    env
}

fn close_inherited_handle(raw_handle: i32) {
    if raw_handle >= 0
        && let Ok(handle) = unsafe { Handle::from_raw(raw_handle) }
    {
        drop(handle);
    }
}

fn setup_child_stdio(slave: PtySlave) {
    let slave_handle = slave.into_file().into_handle();
    let terminal = std::tty::Terminal::from_handle(&slave_handle);
    let _ = terminal.acquire_as_controlling(false);
    if let Ok(pgid) = process_group_id(None) {
        let _ = terminal.set_foreground_group(pgid as usize);
    }
    duplicate_to_stdio(&slave_handle, 0);
    duplicate_to_stdio(&slave_handle, 1);
    duplicate_to_stdio(&slave_handle, 2);
}

fn duplicate_to_stdio(source: &Handle, raw_handle: i32) {
    if let Ok(handle) = unsafe { Handle::from_raw(raw_handle) } {
        let _ = handle.close();
    }

    match source.duplicate() {
        Ok(handle) => {
            if handle.as_raw() != raw_handle {
                println!(
                    "[terminal] warning: duplicated handle {}, expected {}",
                    handle.as_raw(),
                    raw_handle
                );
            }
            core::mem::forget(handle);
        }
        Err(error) => {
            println!(
                "[terminal] failed to duplicate stdio handle {}: {:?}",
                raw_handle, error
            );
        }
    }
}

fn reap_child_task(pid: u32, attempts: usize) -> bool {
    for _ in 0..attempts {
        let (changed_pid, _) = waitpid(pid as i32, WAIT_NOHANG);
        if changed_pid == pid as i32 || changed_pid < 0 {
            return true;
        }
        thread::sleep(Duration::from_millis(10));
    }
    false
}

fn start_reader_thread(
    mut master: PtyMaster,
    screen: Arc<Mutex<VtScreen>>,
    grid: State<TextGridBuffer>,
    cursor: State<TextGridCursor>,
    preedit: Arc<Mutex<Option<TerminalPreedit>>>,
) {
    thread::spawn(move || {
        {
            refresh_terminal_view(&screen, &grid, &cursor, &preedit);
        }

        let mut buffer = [0u8; 512];
        loop {
            match master.read(&mut buffer) {
                Ok(0) => {
                    println!("[terminal] PTY closed; exiting");
                    exit(0);
                }
                Ok(count) => {
                    let mut screen = screen.lock();
                    screen.feed(&buffer[..count]);
                    publish_terminal_view(&screen, &grid, &cursor, &preedit);
                }
                Err(error) => {
                    println!("[terminal] PTY read failed: {}", error);
                    exit(1);
                }
            }
        }
    });
}

fn write_key_event(
    writer: &Arc<Mutex<Option<File>>>,
    screen: &Arc<Mutex<VtScreen>>,
    grid: &State<TextGridBuffer>,
    cursor: &State<TextGridCursor>,
    metrics: &State<TerminalMetrics>,
    window_size: &Arc<Mutex<(u32, u32)>>,
    preedit: &Arc<Mutex<Option<TerminalPreedit>>>,
    event: KeyEvent,
) -> bool {
    if let Some(delta) = keyboard::font_size_delta(event) {
        adjust_font_size(
            metrics,
            screen,
            grid,
            cursor,
            writer,
            window_size,
            preedit,
            delta,
        );
        return true;
    }
    if keyboard::write_key(event, |bytes| write_bytes(writer, bytes)) {
        return true;
    }
    match event {
        KeyEvent::Pressed { keycode, .. } => {
            match keycode {
                KeyCode::PageUp => scroll_view(screen, grid, cursor, preedit, 10),
                KeyCode::PageDown => scroll_view(screen, grid, cursor, preedit, -10),
                _ => {}
            }
            true
        }
        KeyEvent::Char { .. } | KeyEvent::Released { .. } => true,
    }
}

fn scroll_view(
    screen: &Arc<Mutex<VtScreen>>,
    grid: &State<TextGridBuffer>,
    cursor: &State<TextGridCursor>,
    preedit: &Arc<Mutex<Option<TerminalPreedit>>>,
    lines: isize,
) {
    let mut screen = screen.lock();
    screen.scroll_view(lines);
    publish_terminal_view(&screen, grid, cursor, preedit);
}

fn adjust_font_size(
    metrics: &State<TerminalMetrics>,
    screen: &Arc<Mutex<VtScreen>>,
    grid: &State<TextGridBuffer>,
    cursor: &State<TextGridCursor>,
    writer: &Arc<Mutex<Option<File>>>,
    window_size: &Arc<Mutex<(u32, u32)>>,
    preedit: &Arc<Mutex<Option<TerminalPreedit>>>,
    delta: f32,
) {
    let next = metrics.get().with_font_delta(delta);
    if next == metrics.get() {
        return;
    }
    metrics.set(next);
    let (width, height) = *window_size.lock();
    resize_terminal(screen, grid, cursor, writer, preedit, width, height, next);
}

fn resize_terminal(
    screen: &Arc<Mutex<VtScreen>>,
    grid: &State<TextGridBuffer>,
    cursor: &State<TextGridCursor>,
    writer: &Arc<Mutex<Option<File>>>,
    preedit: &Arc<Mutex<Option<TerminalPreedit>>>,
    width: u32,
    height: u32,
    metrics: TerminalMetrics,
) {
    let (columns, rows) = grid_dimensions(width, height, metrics);
    {
        let mut screen = screen.lock();
        screen.resize(columns, rows);
        publish_terminal_view(&screen, grid, cursor, preedit);
    }
    let mut guard = writer.lock();
    if let Some(master) = guard.as_mut() {
        let _ = std::tty::Terminal::from_file(master)
            .set_winsize(std::tty::WindowSize::new(columns as u16, rows as u16));
    }
}

fn refresh_terminal_view(
    screen: &Arc<Mutex<VtScreen>>,
    grid: &State<TextGridBuffer>,
    cursor: &State<TextGridCursor>,
    preedit: &Arc<Mutex<Option<TerminalPreedit>>>,
) {
    let screen = screen.lock();
    publish_terminal_view(&screen, grid, cursor, preedit);
}

fn publish_terminal_view(
    screen: &VtScreen,
    grid: &State<TextGridBuffer>,
    cursor: &State<TextGridCursor>,
    preedit: &Arc<Mutex<Option<TerminalPreedit>>>,
) {
    let base_cursor = screen.cursor();
    let mut view = screen.view_grid();
    let mut display_cursor = base_cursor;

    if let Some(preedit) = preedit.lock().clone() {
        display_cursor = draw_preedit(&mut view, base_cursor, &preedit);
    }

    grid.set(view);
    cursor.set(display_cursor);
}

fn draw_preedit(
    grid: &mut TextGridBuffer,
    base_cursor: TextGridCursor,
    preedit: &TerminalPreedit,
) -> TextGridCursor {
    let foreground = Color::rgb(245, 248, 255);
    let underline_color = Color::rgb(168, 183, 204);
    let active_underline_color = Color::rgb(88, 166, 255);
    let mut column = base_cursor.column;
    let mut row = base_cursor.row;
    let cursor_offset = preedit_cursor_offset(&preedit.text, preedit.cursor_byte);
    let mut display_cursor = base_cursor;

    for (offset, (byte_offset, ch)) in preedit.text.char_indices().enumerate() {
        if row >= grid.rows() {
            break;
        }
        let width = text_grid_cell_width(ch);
        if width == 2 && column + 1 >= grid.columns() {
            column = 0;
            row += 1;
            if row >= grid.rows() {
                break;
            }
        }
        if offset == cursor_offset {
            display_cursor = TextGridCursor {
                column,
                row,
                visible: true,
            };
        }

        let style = preedit_style_at_byte(&preedit.spans, byte_offset);
        let highlighted = style
            & (sws_protocol::preedit_style::HIGHLIGHT
                | sws_protocol::preedit_style::SELECTED
                | sws_protocol::preedit_style::TARGET_CONVERTING)
            != 0;
        let cell_background = grid
            .cell(column, row)
            .map(|cell| cell.background)
            .unwrap_or(Color::BLACK);

        let mut cell = TextGridCell::new(ch, foreground, cell_background);
        cell.underline = style
            & (sws_protocol::preedit_style::UNDERLINE
                | sws_protocol::preedit_style::THICK_UNDERLINE
                | sws_protocol::preedit_style::HIGHLIGHT
                | sws_protocol::preedit_style::SELECTED
                | sws_protocol::preedit_style::TARGET_CONVERTING)
            != 0;
        cell.underline_color = Some(if highlighted {
            active_underline_color
        } else {
            underline_color
        });
        cell.underline_thickness = if highlighted { 3 } else { 1 };
        let _ = grid.set_cell(column, row, cell);
        if width == 2 {
            let mut continuation = TextGridCell::new('\0', foreground, cell_background);
            continuation.underline = cell.underline;
            continuation.underline_color = cell.underline_color;
            continuation.underline_thickness = cell.underline_thickness;
            let _ = grid.set_cell(column + 1, row, continuation);
        }

        column += width;
        if column >= grid.columns() {
            column = 0;
            row += 1;
        }
    }

    if cursor_offset >= preedit.text.chars().count() {
        display_cursor = TextGridCursor {
            column: column.min(grid.columns().saturating_sub(1)),
            row: row.min(grid.rows().saturating_sub(1)),
            visible: true,
        };
    }

    display_cursor
}

fn preedit_cursor_for_byte(
    base_cursor: TextGridCursor,
    text: &str,
    cursor_byte: u32,
    columns: usize,
) -> TextGridCursor {
    let columns = columns.max(1);
    let mut column = base_cursor.column.min(columns - 1);
    let mut row = base_cursor.row;
    let cursor_byte = cursor_byte as usize;

    for (byte_offset, ch) in text.char_indices() {
        if byte_offset >= cursor_byte {
            break;
        }
        let width = text_grid_cell_width(ch);
        if width == 2 && column + 1 >= columns {
            column = 0;
            row += 1;
        }
        column += width;
        if column >= columns {
            column = 0;
            row += 1;
        }
    }

    TextGridCursor {
        column,
        row,
        visible: true,
    }
}

fn preedit_cursor_offset(text: &str, cursor_byte: u32) -> usize {
    let cursor_byte = cursor_byte as usize;
    text.char_indices()
        .take_while(|(byte_offset, _)| *byte_offset < cursor_byte)
        .count()
}

fn preedit_style_at_byte(spans: &[u8], byte_offset: usize) -> u32 {
    let mut style = 0;
    let mut offset = 0usize;

    while offset + 12 <= spans.len() {
        let start = u32::from_le_bytes([
            spans[offset],
            spans[offset + 1],
            spans[offset + 2],
            spans[offset + 3],
        ]) as usize;
        let length = u32::from_le_bytes([
            spans[offset + 4],
            spans[offset + 5],
            spans[offset + 6],
            spans[offset + 7],
        ]) as usize;
        let span_style = u32::from_le_bytes([
            spans[offset + 8],
            spans[offset + 9],
            spans[offset + 10],
            spans[offset + 11],
        ]);
        if byte_offset >= start && byte_offset < start.saturating_add(length) {
            style |= span_style;
        }
        offset += 12;
    }

    if style == 0 {
        sws_protocol::preedit_style::UNDERLINE
    } else {
        style
    }
}

fn grid_dimensions(width: u32, height: u32, metrics: TerminalMetrics) -> (usize, usize) {
    let decoration_size = WindowContentLayout::new(TERMINAL_WINDOW_DECORATED).decoration_size();
    let content_width = (width as f32 - decoration_size.width).max(metrics.cell_width);
    let content_height = (height as f32 - decoration_size.height).max(metrics.cell_height);
    (
        fully_fitting_cells(content_width, metrics.cell_width),
        fully_fitting_cells(content_height, metrics.cell_height),
    )
}

fn fully_fitting_cells(available: f32, cell_extent: f32) -> usize {
    if !available.is_finite() || !cell_extent.is_finite() || cell_extent <= 0.0 {
        return 1;
    }
    libm::floorf((available.max(0.0) / cell_extent).max(1.0)) as usize
}

fn write_bytes(writer: &Arc<Mutex<Option<File>>>, bytes: &[u8]) {
    let mut guard = writer.lock();
    if let Some(file) = guard.as_mut() {
        let _ = file.write_all(bytes);
    } else {
        println!("[terminal] pty writer is not ready");
    }
}

#[cfg(test)]
mod tests {
    use super::fully_fitting_cells;

    #[test]
    fn row_count_never_includes_a_partially_visible_cell() {
        assert_eq!(fully_fitting_cells(35.99, 18.0), 1);
        assert_eq!(fully_fitting_cells(36.0, 18.0), 2);
        assert_eq!(fully_fitting_cells(53.99, 18.0), 2);
        assert_eq!(fully_fitting_cells(54.0, 18.0), 3);
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn main() -> i32 {
    println!("[terminal] Starting");
    let mut app = TerminalApp::new();
    let result = app.run();
    app.finish_child_task();
    match result {
        Ok(()) => 0,
        Err(error) => {
            println!("[terminal] Application error: {}", error);
            1
        }
    }
}
