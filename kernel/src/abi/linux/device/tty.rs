//! Linux-specific ioctl translation for TTY-like devices.
//!
//! This module maps Linux ioctls (e.g., termios/keyboard subset) onto Scarlet
//! TTY control ops exposed via ControlOps on Device-backed file objects.

use crate::library::std::usercopy::{copy_from_user, copy_to_user};
use alloc::sync::Arc;

use crate::device::char::tty::{
    TerminalControlChars, TtyDevice,
    tty_ctl::{
        SCTL_TTY_GET_KBMODE, SCTL_TTY_GET_WINSIZE, SCTL_TTY_SET_KBMODE, SCTL_TTY_SET_WINSIZE,
    },
};
use crate::{
    device::{DeviceCapability, manager::DeviceManager},
    fs::vfs_v2::drivers::devpts::DevPtsFileObject,
    fs::{FileType, vfs_v2::VfsFileObject},
    object::KernelObject,
    task::mytask,
};
// errno module isn't public here; use literal -EFAULT encoding where needed.

/// Linux keyboard ioctl command constants (subset)
pub const KDGKBMODE: u32 = 0x4B44; // Get keyboard mode
pub const KDGKBTYPE: u32 = 0x4B33; // Get keyboard type
pub const KB_101: u32 = 0x02; // English 101/102-key keyboard
pub const KDSKBMODE: u32 = 0x4B45; // Set keyboard mode
/// Linux VT (virtual terminal) ioctl command constants (subset)
pub const VT_OPENQRY: u32 = 0x5600; // Find available VT number
pub const VT_GETMODE: u32 = 0x5601; // Get VT mode
pub const VT_SETMODE: u32 = 0x5602; // Set VT mode
pub const VT_GETSTATE: u32 = 0x5603; // Get VT state
pub const VT_ACTIVATE: u32 = 0x5606; // Make VT active
pub const VT_WAITACTIVE: u32 = 0x560C; // Wait until VT is active

/// Termios/winsize ioctl constants (subset)
pub const TIOCGWINSZ: u32 = 0x5413; // Get window size
pub const TIOCSWINSZ: u32 = 0x5414; // Set window size
pub const TCGETS: u32 = 0x5401; // Get termios
pub const TCSETS: u32 = 0x5402; // Set termios (no wait)
pub const TCSETSW: u32 = 0x5403; // Set termios (drain output)
pub const TCSETSF: u32 = 0x5404; // Set termios (drain and flush)
pub const TCSBRK: u32 = 0x5409; // Send break (accepted as no-op)
pub const TCXONC: u32 = 0x540A; // Software flow control (accepted as no-op)
pub const TCFLSH: u32 = 0x540B; // Flush queued input/output
pub const TIOCEXCL: u32 = 0x540C; // Set exclusive mode
pub const TIOCNXCL: u32 = 0x540D; // Clear exclusive mode
pub const TIOCSCTTY: u32 = 0x540E; // Set controlling terminal
pub const TIOCGPGRP: u32 = 0x540F; // Get foreground process group
pub const TIOCSPGRP: u32 = 0x5410; // Set foreground process group
pub const TIOCOUTQ: u32 = 0x5411; // Get output queue length
pub const TIOCSTI: u32 = 0x5412; // Simulate terminal input
pub const TIOCNOTTY: u32 = 0x5422; // Detach from controlling terminal
pub const FIONREAD: u32 = 0x541B; // Get input queue length
pub const TIOCINQ: u32 = FIONREAD; // Alias for FIONREAD
pub const TIOCGSID: u32 = 0x5429; // Get session ID owning this terminal
pub const TIOCGPTN: u32 = 0x8004_5430; // Get PTY slave number
pub const TIOCSPTLCK: u32 = 0x4004_5431; // Lock/unlock PTY slave
pub const TIOCGPTLCK: u32 = 0x8004_5439; // Get PTY slave lock state

/// Linux keyboard mode values (subset)
pub const K_RAW: u32 = 0x00;
pub const K_XLATE: u32 = 0x01;
// Additional keyboard modes sometimes requested by SDL (for example,
// SDL 1.2 when running on fbcon). Treat these permissively as
// raw-equivalent modes for compatibility.
pub const K_MEDIUMRAW: u32 = 0x02;
pub const K_UNICODE: u32 = 0x03;
pub const K_OFF: u32 = 0x04;

/// KD text/graphics mode (subset)
pub const KDSETMODE: u32 = 0x4B3A; // Set text/graphics mode
pub const KDGETMODE: u32 = 0x4B3B; // Get text/graphics mode
pub const KD_TEXT: u32 = 0x00;
pub const KD_GRAPHICS: u32 = 0x01;

#[repr(C)]
struct Winsize {
    ws_row: u16,
    ws_col: u16,
    ws_xpixel: u16,
    ws_ypixel: u16,
}

/// Minimal Linux termios (asm-generic) layout for TCGETS.
/// This mirrors asm-generic: 4x tcflag_t (u32), 1x cc line (u8),
/// `c_cc: [u8; 19]`. Speed fields belong to termios2, not TCGETS/TCSETS.
#[repr(C)]
struct LinuxTermios {
    c_iflag: u32,
    c_oflag: u32,
    c_cflag: u32,
    c_lflag: u32,
    c_line: u8,
    c_cc: [u8; 19],
}

// Common termios cc index constants (asm-generic)
const VINTR: usize = 0;
const VQUIT: usize = 1;
const VERASE: usize = 2;
const VEOF: usize = 4;
const VTIME: usize = 5;
const VMIN: usize = 6;
const VSUSP: usize = 10;
const VLNEXT: usize = 15;
const IFLAG_ICRNL: u32 = 0x0000_0100;
const OFLAG_OPOST: u32 = 0x0000_0001;
const LFLAG_ISIG: u32 = 0x0000_0001;
const LFLAG_ICANON: u32 = 0x0000_0002;
const LFLAG_ECHO: u32 = 0x0000_0008;
const LFLAG_TOSTOP: u32 = 0x0000_0100;
const LFLAG_IEXTEN: u32 = 0x0000_8000;

/// Handle Linux TTY-related ioctls for a given kernel object representing an
/// open file descriptor. Returns Ok(Some(ret)) if handled, Ok(None) if not
/// applicable, and Err(()) on error (mapped to -1 by caller).
pub fn handle_ioctl(
    request: u32,
    arg: usize,
    kernel_object: &KernelObject,
) -> Result<Option<usize>, ()> {
    use crate::device::char::tty::tty_ctl::{
        SCTL_TTY_FLUSH_INPUT, SCTL_TTY_GET_CANONICAL, SCTL_TTY_GET_CRNL_INPUT, SCTL_TTY_GET_ECHO,
        SCTL_TTY_GET_EXTENDED_INPUT, SCTL_TTY_GET_FOREGROUND_GROUP,
        SCTL_TTY_GET_OUTPUT_POSTPROCESS, SCTL_TTY_GET_READ_POLICY, SCTL_TTY_GET_SIGNAL_CHARS,
        SCTL_TTY_SET_CANONICAL, SCTL_TTY_SET_CRNL_INPUT, SCTL_TTY_SET_ECHO,
        SCTL_TTY_SET_EXTENDED_INPUT, SCTL_TTY_SET_OUTPUT_POSTPROCESS, SCTL_TTY_SET_READ_POLICY,
        SCTL_TTY_SET_SIGNAL_CHARS,
    };

    const LOG_TTY_IOCTL: bool = false;
    match request {
        TIOCGPTN => {
            let devpts = devpts_file_object(kernel_object).ok_or(())?;
            let number = devpts.pty_number().ok_or(())?;
            write_user_i32(arg, number as i32)?;
            Ok(Some(0))
        }
        TIOCSPTLCK => {
            let devpts = devpts_file_object(kernel_object).ok_or(())?;
            let locked = read_user_i32(arg)? != 0;
            if !devpts.set_pty_slave_locked(locked) {
                return Err(());
            }
            Ok(Some(0))
        }
        TIOCGPTLCK => {
            let devpts = devpts_file_object(kernel_object).ok_or(())?;
            let locked = devpts.pty_slave_locked().ok_or(())?;
            write_user_i32(arg, if locked { 1 } else { 0 })?;
            Ok(Some(0))
        }
        KDGKBTYPE => {
            // Always return KB_101
            let task = mytask().ok_or(())?;
            let vaddr = arg as usize;
            if let Some(paddr) = task.vm_manager.translate_to_kva(vaddr) {
                unsafe { *(paddr as *mut u32) = KB_101; }
                Ok(Some(0))
            } else {
                Ok(Some((-14_isize) as usize))
            }
        }
        // Minimal termios support with Scarlet TTY mapping (canonical + read policy)
        TCGETS | TCSETS | TCSETSW | TCSETSF => {
            if LOG_TTY_IOCTL { crate::println!("[tty_ioctl] termios op {:#06x}", request); }
            if !is_tty_or_pty_kernel_object(kernel_object) {
                return Err(());
            }

            match request {
                TCGETS => {
                    let mut t = LinuxTermios {
                        c_iflag: 0,
                        c_oflag: 0,
                        c_cflag: 0,
                        c_lflag: 0,
                        c_line: 0,
                        c_cc: [0; 19],
                    };
                    let mut canonical = false;
                    let mut echo = true;
                    let mut isig = true;
                    let mut icrnl = true;
                    let mut opost = true;
                    let mut iexten = true;
                    let mut tostop = false;
                    let mut min_ready: u16 = 1;
                    let mut timeout_ms: u16 = 0;
                    if let Some(control_ops) = kernel_object.as_control() {
                        if let Ok(val) = control_ops.control(SCTL_TTY_GET_CANONICAL, 0) { canonical = val != 0; }
                        if let Ok(val) = control_ops.control(SCTL_TTY_GET_ECHO, 0) { echo = val != 0; }
                        if let Ok(val) = control_ops.control(SCTL_TTY_GET_SIGNAL_CHARS, 0) { isig = val != 0; }
                        if let Ok(val) = control_ops.control(SCTL_TTY_GET_CRNL_INPUT, 0) { icrnl = val != 0; }
                        if let Ok(val) = control_ops.control(SCTL_TTY_GET_OUTPUT_POSTPROCESS, 0) { opost = val != 0; }
                        if let Ok(val) = control_ops.control(SCTL_TTY_GET_EXTENDED_INPUT, 0) { iexten = val != 0; }
                        if let Ok(packed) = control_ops.control(SCTL_TTY_GET_READ_POLICY, 0) {
                            let packed_u = packed as u32;
                            min_ready = (packed_u & 0xFFFF) as u16;
                            timeout_ms = ((packed_u >> 16) & 0xFFFF) as u16;
                        }
                    }
                    if let Some(value) = with_tty_device(kernel_object, |tty| tty.is_tostop_enabled()) {
                        tostop = value;
                    }
                    let control_chars =
                        with_tty_device(kernel_object, |tty| tty.get_control_chars()).unwrap_or(
                            TerminalControlChars {
                                interrupt: 0x03,
                                quit: 0x1C,
                                erase: 0x7F,
                                eof: 0x04,
                                suspend: 0x1A,
                                literal_next: 0x16,
                            },
                        );
                    if icrnl { t.c_iflag |= IFLAG_ICRNL; }
                    if opost { t.c_oflag |= OFLAG_OPOST; }
                    if isig { t.c_lflag |= LFLAG_ISIG; }
                    if canonical { t.c_lflag |= LFLAG_ICANON; }
                    if echo { t.c_lflag |= LFLAG_ECHO; }
                    if tostop { t.c_lflag |= LFLAG_TOSTOP; }
                    if iexten { t.c_lflag |= LFLAG_IEXTEN; }
                    t.c_cc[VINTR] = control_chars.interrupt;
                    t.c_cc[VQUIT] = control_chars.quit;
                    t.c_cc[VERASE] = control_chars.erase;
                    t.c_cc[VEOF] = control_chars.eof;
                    t.c_cc[VSUSP] = control_chars.suspend;
                    t.c_cc[VLNEXT] = control_chars.literal_next;
                    t.c_cc[VMIN] = core::cmp::min(min_ready as usize, 255) as u8;
                    let vtime_tenths = core::cmp::min(((timeout_ms as u32 + 99) / 100) as usize, 255) as u8;
                    t.c_cc[VTIME] = vtime_tenths;
                    let task = mytask().ok_or(())?;
                    // LinuxTermios has no padding (four u32s and twenty bytes).
                    // Use usercopy so a child's ioctl cannot overwrite a COW
                    // page still shared with bash after fork.
                    let bytes = unsafe {
                        core::slice::from_raw_parts(
                            (&t as *const LinuxTermios).cast::<u8>(),
                            core::mem::size_of::<LinuxTermios>(),
                        )
                    };
                    copy_to_user(&task, arg, bytes).map_err(|_| ())?;
                    Ok(Some(0))
                }
                _ => {
                    let task = mytask().ok_or(())?;
                    let mut bytes = [0u8; core::mem::size_of::<LinuxTermios>()];
                    if copy_from_user(&task, arg, &mut bytes).is_ok() {
                        let t = unsafe { core::ptr::read_unaligned(bytes.as_ptr().cast::<LinuxTermios>()) };
                        let icrnl_new = (t.c_iflag & IFLAG_ICRNL) != 0;
                        let opost_new = (t.c_oflag & OFLAG_OPOST) != 0;
                        let isig_new = (t.c_lflag & LFLAG_ISIG) != 0;
                        let canonical_new = (t.c_lflag & LFLAG_ICANON) != 0;
                        let echo_new = (t.c_lflag & LFLAG_ECHO) != 0;
                        let tostop_new = (t.c_lflag & LFLAG_TOSTOP) != 0;
                        let iexten_new = (t.c_lflag & LFLAG_IEXTEN) != 0;
                        let vmin = t.c_cc[VMIN] as u16;
                        let vtime_tenths = t.c_cc[VTIME] as u16;
                        let timeout_ms: u16 = vtime_tenths.saturating_mul(100);
                        let control_chars = TerminalControlChars {
                            interrupt: t.c_cc[VINTR],
                            quit: t.c_cc[VQUIT],
                            erase: t.c_cc[VERASE],
                            eof: t.c_cc[VEOF],
                            suspend: t.c_cc[VSUSP],
                            literal_next: t.c_cc[VLNEXT],
                        };
                        if let Some(control_ops) = kernel_object.as_control() {
                            let prev_canonical = control_ops.control(SCTL_TTY_GET_CANONICAL, 0).unwrap_or(-1) != 0;
                            let prev_echo = control_ops.control(SCTL_TTY_GET_ECHO, 0).unwrap_or(-1) != 0;
                            let _ = control_ops.control(SCTL_TTY_SET_SIGNAL_CHARS, if isig_new { 1 } else { 0 });
                            let _ = control_ops.control(SCTL_TTY_SET_CANONICAL, if canonical_new { 1 } else { 0 });
                            let _ = control_ops.control(SCTL_TTY_SET_ECHO, if echo_new { 1 } else { 0 });
                            let _ = control_ops.control(SCTL_TTY_SET_CRNL_INPUT, if icrnl_new { 1 } else { 0 });
                            let _ = control_ops.control(SCTL_TTY_SET_OUTPUT_POSTPROCESS, if opost_new { 1 } else { 0 });
                            let _ = control_ops.control(SCTL_TTY_SET_EXTENDED_INPUT, if iexten_new { 1 } else { 0 });
                            let packed = ((timeout_ms as u32) << 16) | (vmin as u32);
                            let _ = control_ops.control(SCTL_TTY_SET_READ_POLICY, packed as usize);
                            if LOG_TTY_IOCTL && (prev_canonical != canonical_new || prev_echo != echo_new) {
                                crate::println!("[linux TTY] termios change: canonical={} echo={} vmin={} timeout_ms={}",
                                    canonical_new, echo_new, vmin, timeout_ms);
                            }
                        }
                        let _ = with_tty_device(kernel_object, |tty| tty.set_tostop(tostop_new));
                        let _ =
                            with_tty_device(kernel_object, |tty| tty.set_control_chars(control_chars));
                        if request == TCSETSF {
                            if let Some(control_ops) = kernel_object.as_control() {
                                let _ = control_ops.control(SCTL_TTY_FLUSH_INPUT, 0);
                            }
                        }
                        Ok(Some(0))
                    } else { Err(()) }
                }
            }
        }
        TCFLSH => {
            let Some(control_ops) = kernel_object.as_control() else {
                return Err(());
            };
            match arg {
                0 | 2 => {
                    control_ops
                        .control(SCTL_TTY_FLUSH_INPUT, 0)
                        .map_err(|_| ())?;
                    Ok(Some(0))
                }
                1 => Ok(Some(0)),
                _ => Err(()),
            }
        }
        TCSBRK => {
            // Scarlet TTY currently has no queued output drain or hardware break
            // operation. Accept the ioctl so portable terminal setup code can
            // continue.
            if !is_tty_object(kernel_object) {
                return Err(());
            }
            Ok(Some(0))
        }
        TCXONC => {
            if !is_tty_object(kernel_object) {
                return Err(());
            }
            match arg {
                0..=3 => Ok(Some(0)),
                _ => Err(()),
            }
        }
        TIOCINQ => {
            let queued = if let Some(devpts) = devpts_file_object(kernel_object) {
                devpts.input_len()
            } else {
                with_tty_device(kernel_object, |tty| tty.input_len()).ok_or(())?
            };
            write_user_i32(arg, queued as i32)?;
            Ok(Some(0))
        }
        TIOCOUTQ => {
            if !is_tty_or_pty_kernel_object(kernel_object) {
                return Err(());
            }
            write_user_i32(arg, 0)?;
            Ok(Some(0))
        }
        TIOCGPGRP => {
            let task = mytask().ok_or(())?;
            if !may_read_foreground_group(&task, kernel_object) {
                return Err(());
            }
            let Some(control_ops) = kernel_object.as_control() else {
                return Err(());
            };
            let foreground_pgid = control_ops
                .control(SCTL_TTY_GET_FOREGROUND_GROUP, 0)
                .map_err(|_| ())?;

            write_user_i32(arg, foreground_pgid)?;
            Ok(Some(0))
        }
        TIOCSPGRP => {
            let task = mytask().ok_or(())?;
            if let Ok(pgid) = read_user_i32(arg) {
                if pgid <= 0 {
                    return Err(());
                }
                set_foreground_pgid_for_task(&task, kernel_object, pgid as usize)?;
                Ok(Some(0))
            } else {
                Ok(Some((-14_isize) as usize))
            }
        }
        TIOCEXCL => {
            with_tty_device(kernel_object, |tty| tty.set_exclusive(true)).ok_or(())?;
            Ok(Some(0))
        }
        TIOCNXCL => {
            with_tty_device(kernel_object, |tty| tty.set_exclusive(false)).ok_or(())?;
            Ok(Some(0))
        }
        TIOCSCTTY => {
            let force = arg != 0;
            acquire_controlling_tty(kernel_object, force)?;
            Ok(Some(0))
        }
        TIOCSTI => {
            let task = mytask().ok_or(())?;
            let vaddr = arg as usize;
            let byte = if let Some(paddr) = task.vm_manager.translate_to_kva(vaddr) {
                unsafe { *(paddr as *const u8) }
            } else {
                return Ok(Some((-14_isize) as usize));
            };
            with_tty_device(kernel_object, |tty| tty.inject_input_byte(byte)).ok_or(())?;
            Ok(Some(0))
        }
        TIOCNOTTY => {
            let task = mytask().ok_or(())?;
            with_tty_device(kernel_object, |tty| {
                let Some(current_tty) = task.get_controlling_tty() else {
                    return Err(());
                };

                let this_tty = tty.weak_self().and_then(|weak| weak.upgrade()).ok_or(())?;
                if !Arc::ptr_eq(&current_tty, &this_tty) {
                    return Err(());
                }

                task.clear_controlling_tty();
                if task.is_session_leader() {
                    tty.clear_controlling_session_id(task.get_session_id());
                }
                Ok(())
            })
            .ok_or(())??;
            Ok(Some(0))
        }
        TIOCGSID => {
            let task = mytask().ok_or(())?;
            let session_id = with_tty_device(kernel_object, |tty| tty.get_controlling_session_id())
                .flatten()
                .ok_or(())?;
            let visible_session_id = task
                .get_namespace()
                .resolve_local_id(session_id)
                .unwrap_or(session_id);

            let vaddr = arg as usize;
            if let Some(paddr) = task.vm_manager.translate_to_kva(vaddr) {
                unsafe {
                    *(paddr as *mut i32) = visible_session_id as i32;
                }
                Ok(Some(0))
            } else {
                Ok(Some((-14_isize) as usize))
            }
        }
        // Virtual terminal: get current VT state
        VT_GETSTATE => {
            // Structure per linux/vt.h
            #[repr(C)]
            struct VtStat { v_active: u16, v_signal: u16, v_state: u16 }
            let task = mytask().ok_or(())?;
            let vaddr = arg as usize;
            if let Some(paddr) = task.vm_manager.translate_to_kva(vaddr) {
                let state = VtStat { v_active: 1, v_signal: 0, v_state: 1 << 1 };
                unsafe { core::ptr::write(paddr as *mut VtStat, state); }
                Ok(Some(0))
            } else {
                Ok(Some((-14_isize) as usize))
            }
        }
        // Virtual terminal: return a plausible available VT number (e.g., 1)
        VT_OPENQRY => {
            // Must be a TTY-capable device
            let is_tty = if let Some(file_obj) = kernel_object.as_file() {
                if let Ok(metadata) = file_obj.metadata() {
                    if let FileType::CharDevice(info) = metadata.file_type {
                        if let Some(dev) = DeviceManager::get_manager().get_device(info.device_id)
                        {
                            dev.capabilities()
                                .iter()
                                .any(|c| *c == DeviceCapability::Tty)
                        } else {
                            false
                        }
                    } else {
                        false
                    }
                } else {
                    false
                }
            } else {
                false
            };
            if !is_tty {
                return Err(());
            }

            // Write VT number into user pointer
            let task = mytask().ok_or(())?;
            let vaddr = arg as usize;
            if let Some(paddr) = task.vm_manager.translate_to_kva(vaddr) {
                unsafe { *(paddr as *mut i32) = 1; }
                Ok(Some(0))
            } else {
                Ok(Some((-14_isize) as usize))
            }
        }

        // Virtual terminal: get mode (stub values)
        VT_GETMODE => {
            // Validate TTY FD
            let is_tty = if let Some(file_obj) = kernel_object.as_file() {
                if let Ok(metadata) = file_obj.metadata() {
                    if let FileType::CharDevice(info) = metadata.file_type {
                        if let Some(dev) = DeviceManager::get_manager().get_device(info.device_id) {
                            dev.capabilities().iter().any(|c| *c == DeviceCapability::Tty)
                        } else { false }
                    } else { false }
                } else { false }
            } else { false };
            if !is_tty { return Err(()); }

            // Linux struct vt_mode has several fields; we write zeros as a benign default
            let task = mytask().ok_or(())?;
            let vaddr = arg as usize;
            if let Some(paddr) = task.vm_manager.translate_to_kva(vaddr) {
                // Write 8 bytes of zeros (enough for minimal fields on common ABIs)
                unsafe { core::ptr::write_bytes(paddr as *mut u8, 0, 8); }
                Ok(Some(0))
            } else {
                Ok(Some((-14_isize) as usize))
            }
        }

        // Virtual terminal: set mode (accept as no-op)
        VT_SETMODE => {
            // Validate TTY FD
            let is_tty = if let Some(file_obj) = kernel_object.as_file() {
                if let Ok(metadata) = file_obj.metadata() {
                    if let FileType::CharDevice(info) = metadata.file_type {
                        if let Some(dev) = DeviceManager::get_manager().get_device(info.device_id) {
                            dev.capabilities().iter().any(|c| *c == DeviceCapability::Tty)
                        } else { false }
                    } else { false }
                } else { false }
            } else { false };
            if !is_tty { return Err(()); }
            Ok(Some(0))
        }

        // Activate a VT number (stub: accept VT 1)
        VT_ACTIVATE => {
            // Validate TTY FD
            let is_tty = if let Some(file_obj) = kernel_object.as_file() {
                if let Ok(metadata) = file_obj.metadata() {
                    if let FileType::CharDevice(info) = metadata.file_type {
                        if let Some(dev) = DeviceManager::get_manager().get_device(info.device_id) {
                            dev.capabilities().iter().any(|c| *c == DeviceCapability::Tty)
                        } else { false }
                    } else { false }
                } else { false }
            } else { false };
            if !is_tty { return Err(()); }

            // Linux expects arg to be VT number; we accept 1..=1 for now
            let vtno = arg as u32;
            if vtno == 1 { Ok(Some(0)) } else { Ok(Some(0)) } // be permissive
        }

        // Wait until the specified VT becomes active (stub: succeed immediately)
        0x5607 => { // VT_WAITACTIVE
            // Validate TTY FD
            let is_tty = if let Some(file_obj) = kernel_object.as_file() {
                if let Ok(metadata) = file_obj.metadata() {
                    if let FileType::CharDevice(info) = metadata.file_type {
                        if let Some(dev) = DeviceManager::get_manager().get_device(info.device_id) {
                            dev.capabilities().iter().any(|c| *c == DeviceCapability::Tty)
                        } else { false }
                    } else { false }
                } else { false }
            } else { false };
            if !is_tty { return Err(()); }

            Ok(Some(0))
        }

        // Unlock VT switching (stub: succeed)
        0x560C => { // VT_UNLOCKSWITCH
            let is_tty = if let Some(file_obj) = kernel_object.as_file() {
                if let Ok(metadata) = file_obj.metadata() {
                    if let FileType::CharDevice(info) = metadata.file_type {
                        if let Some(dev) = DeviceManager::get_manager().get_device(info.device_id) {
                            dev.capabilities().iter().any(|c| *c == DeviceCapability::Tty)
                        } else { false }
                    } else { false }
                } else { false }
            } else { false };
            if !is_tty { return Err(()); }
            Ok(Some(0))
        }

        // Get window size (rows/cols). Fall back to 80x25 if unavailable.
        TIOCGWINSZ => {
            if LOG_TTY_IOCTL { crate::println!("[tty_ioctl] TIOCGWINSZ"); }
            if !is_tty_or_pty_kernel_object(kernel_object) { return Err(()); }

            let task = mytask().ok_or(())?;
            let vaddr = arg as usize;
            if let Some(paddr) = task.vm_manager.translate_to_kva(vaddr) {
                let (cols, rows) = if let Some(control_ops) = kernel_object.as_control() {
                    match control_ops.control(SCTL_TTY_GET_WINSIZE, 0) {
                        Ok(packed) => {
                            let packed_u = packed as u32;
                            let cols = (packed_u >> 16) as u16;
                            let rows = (packed_u & 0xFFFF) as u16;
                            (cols, rows)
                        }
                        Err(_) => (80, 25),
                    }
                } else {
                    (80, 25)
                };

                let ws = Winsize { ws_row: rows, ws_col: cols, ws_xpixel: 0, ws_ypixel: 0 };
                unsafe { core::ptr::write(paddr as *mut Winsize, ws); }
                Ok(Some(0))
            } else {
                Ok(Some((-14_isize) as usize))
            }
        }

        // Set window size from Linux winsize structure.
        TIOCSWINSZ => {
            if LOG_TTY_IOCTL { crate::println!("[tty_ioctl] TIOCSWINSZ"); }
            if !is_tty_or_pty_kernel_object(kernel_object) { return Err(()); }

            let task = mytask().ok_or(())?;
            let vaddr = arg as usize;
            if let Some(paddr) = task.vm_manager.translate_to_kva(vaddr) {
                let ws = unsafe { core::ptr::read(paddr as *const Winsize) };
                if let Some(control_ops) = kernel_object.as_control() {
                    let packed = ((ws.ws_col as usize) << 16) | (ws.ws_row as usize);
                    control_ops.control(SCTL_TTY_SET_WINSIZE, packed).map_err(|_| ())?;
                } else {
                    return Err(());
                }
                Ok(Some(0))
            } else {
                Ok(Some((-14_isize) as usize))
            }
        }

        // Text/graphics mode stubs: accept and report KD_TEXT as default
        KDGETMODE => {
            if LOG_TTY_IOCTL { crate::println!("[tty_ioctl] KDGETMODE"); }
            let task = mytask().ok_or(())?;
            let vaddr = arg as usize;
            if let Some(paddr) = task.vm_manager.translate_to_kva(vaddr) {
                unsafe { *(paddr as *mut u32) = KD_TEXT; }
                Ok(Some(0))
            } else {
                Ok(Some((-14_isize) as usize))
            }
        }
        KDSETMODE => {
            if LOG_TTY_IOCTL { crate::println!("[tty_ioctl] KDSETMODE mode={:#x}", arg as u32); }
            // Accept KD_TEXT/KD_GRAPHICS, no-op for now
            let mode = arg as u32;
            match mode {
                KD_TEXT | KD_GRAPHICS => Ok(Some(0)),
                _ => Err(()),
            }
        }

        KDGKBMODE | KDSKBMODE => {
            if LOG_TTY_IOCTL {
                if request == KDGKBMODE { crate::println!("[tty_ioctl] KDGKBMODE"); } else { crate::println!("[tty_ioctl] KDSKBMODE -> {:#x}", arg as u32); }
            }
            // Validate the FD is a char device with TTY capability
            let is_tty = if let Some(file_obj) = kernel_object.as_file() {
                if let Ok(metadata) = file_obj.metadata() {
                    if let FileType::CharDevice(info) = metadata.file_type {
                        if let Some(dev) = DeviceManager::get_manager().get_device(info.device_id)
                        {
                            dev.capabilities()
                                .iter()
                                .any(|c| *c == DeviceCapability::Tty)
                        } else {
                            false
                        }
                    } else {
                        false
                    }
                } else {
                    false
                }
            } else {
                false
            };
            if !is_tty {
                return Err(());
            }

            // Must have ControlOps capability to talk to device
            let control_ops = kernel_object.as_control().ok_or(())?;

            if request == KDGKBMODE {
                // Query Scarlet kb_mode and map to Linux value
                match control_ops.control(SCTL_TTY_GET_KBMODE, 0) {
                    Ok(v) => {
                        let task = mytask().ok_or(())?;
                        let mode: u32 = match v as u32 { 0 => K_XLATE, 1 => K_MEDIUMRAW, 2 => K_RAW, _ => K_RAW };
                        let vaddr = arg as usize;
                        if let Some(paddr) = task.vm_manager.translate_to_kva(vaddr) {
                            unsafe { *(paddr as *mut u32) = mode; }
                            Ok(Some(0))
                        } else { Ok(Some((-14_isize) as usize)) }
                    }
                    Err(_) => Err(()),
                }
            } else {
                // KDSKBMODE: arg holds the mode value directly
                let mode = arg as u32;
                // Be permissive: treat any non-XLATE mode as non-canonical ("raw-ish").
                // This covers K_RAW, K_MEDIUMRAW, K_UNICODE, K_OFF commonly used by SDL.
                let enable_canonical = match mode {
                    K_XLATE => true,
                    K_RAW | K_MEDIUMRAW | K_UNICODE | K_OFF => false,
                    _ => false, // Unknown modes: accept but consider non-canonical
                };
                let arg_bool = if enable_canonical { 1usize } else { 0usize };
                let prev_canonical = control_ops.control(SCTL_TTY_GET_CANONICAL, 0).unwrap_or(-1) != 0;
                match control_ops.control(SCTL_TTY_SET_CANONICAL, arg_bool) {
                    Ok(_) => {
                        let new_canonical = enable_canonical;
                        if LOG_TTY_IOCTL && prev_canonical != new_canonical {
                            crate::println!("[linux TTY] keyboard mode -> canonical={}", new_canonical);
                        }
                        // Also set Scarlet kb_mode for read() semantics
                        let kb = match mode { K_XLATE => 0usize, K_MEDIUMRAW => 1usize, K_RAW | K_UNICODE | K_OFF => 2usize, _ => 2usize };
                        let _ = control_ops.control(SCTL_TTY_SET_KBMODE, kb);
                        Ok(Some(0))
                    },
                    Err(_) => Err(()),
                }
            }
        }
        // Keyboard map entry get/set (subset)
        0x4B46 /* KDGKBENT */ => {
            #[repr(C)]
            struct KbEntry { kb_table: u8, kb_index: u8, kb_value: u16 }

            if !is_tty_kernel_object(kernel_object) { return Err(()); }

            fn us_kmap(norm: bool, idx: usize) -> u16 {
                // Linux console keymap encoding: K(t,v) = ((t<<8)|v)
                const KT_FN: u16 = 1;
                const KT_CUR: u16 = 6;
                // Cursor keys
                const K_DOWN: u16 = (KT_CUR << 8) | 0; // 0x0600
                const K_LEFT: u16 = (KT_CUR << 8) | 1; // 0x0601
                const K_RIGHT: u16 = (KT_CUR << 8) | 2; // 0x0602
                const K_UP: u16 = (KT_CUR << 8) | 3; // 0x0603
                // Function-like navigation
                const K_FIND: u16 = (KT_FN << 8) | 20;   // Home
                const K_INSERT: u16 = (KT_FN << 8) | 21; // Insert
                const K_REMOVE: u16 = (KT_FN << 8) | 22; // Delete
                const K_SELECT: u16 = (KT_FN << 8) | 23; // End
                const K_PGUP: u16 = (KT_FN << 8) | 24;   // PageUp
                const K_PGDN: u16 = (KT_FN << 8) | 25;   // PageDown
                let ascii_passthrough = |i: usize| -> u16 {
                    if (b'a' as usize..=b'z' as usize).contains(&i)
                        || (b'0' as usize..=b'9' as usize).contains(&i)
                        || i == b' ' as usize || i == b'\t' as usize || i == b'\n' as usize
                        || [b'-', b'=', b'[', b']', b'\\', b';', b'\'', b'`', b',', b'.', b'/'].iter().any(|c| *c as usize == i)
                    { i as u16 } else { 0 }
                };
                let ascii_shift = |i: usize| -> u16 {
                    match i as u8 {
                        b'a'..=b'z' => (i as u8).to_ascii_uppercase() as u16,
                        b'1' => b'!' as u16, b'2' => b'@' as u16, b'3' => b'#' as u16,
                        b'4' => b'$' as u16, b'5' => b'%' as u16, b'6' => b'^' as u16,
                        b'7' => b'&' as u16, b'8' => b'*' as u16, b'9' => b'(' as u16,
                        b'0' => b')' as u16,
                        b'-' => b'_' as u16, b'=' => b'+' as u16,
                        b'[' => b'{' as u16, b']' => b'}' as u16, b'\\' => b'|' as u16,
                        b';' => b':' as u16, b'\'' => b'"' as u16, b'`' => b'~' as u16,
                        b',' => b'<' as u16, b'.' => b'>' as u16, b'/' => b'?' as u16,
                        other => other as u16,
                    }
                };
                match (norm, idx) {
                    // Special keys by Linux keycode index (from input-event-codes):
                    // 102=HOME, 103=UP, 104=PGUP, 105=LEFT, 106=RIGHT, 107=END, 108=DOWN, 109=PGDN, 110=INSERT, 111=DELETE
                    // Map to Linux console keysyms so SDL can resolve keysym.
                    (_, 103) => K_UP,
                    (_, 108) => K_DOWN,
                    (_, 105) => K_LEFT,
                    (_, 106) => K_RIGHT,
                    (_, 102) => K_FIND,   // Home
                    (_, 107) => K_SELECT, // End
                    (_, 104) => K_PGUP,
                    (_, 109) => K_PGDN,
                    (_, 110) => K_INSERT,
                    (_, 111) => K_REMOVE,
                    (true, 2) => b'1' as u16, (true, 3) => b'2' as u16, (true, 4) => b'3' as u16,
                    (true, 5) => b'4' as u16, (true, 6) => b'5' as u16, (true, 7) => b'6' as u16,
                    (true, 8) => b'7' as u16, (true, 9) => b'8' as u16, (true, 10) => b'9' as u16,
                    (true, 11) => b'0' as u16, (true, 12) => b'-' as u16, (true, 13) => b'=' as u16,
                    (true, 15) => b'\t' as u16, (true, 28) => b'\n' as u16, (true, 57) => b' ' as u16,
                    (true, 16) => b'q' as u16, (true, 17) => b'w' as u16, (true, 18) => b'e' as u16,
                    (true, 19) => b'r' as u16, (true, 20) => b't' as u16, (true, 21) => b'y' as u16,
                    (true, 22) => b'u' as u16, (true, 23) => b'i' as u16, (true, 24) => b'o' as u16,
                    (true, 25) => b'p' as u16, (true, 26) => b'[' as u16, (true, 27) => b']' as u16,
                    (true, 30) => b'a' as u16, (true, 31) => b's' as u16, (true, 32) => b'd' as u16,
                    (true, 33) => b'f' as u16, (true, 34) => b'g' as u16, (true, 35) => b'h' as u16,
                    (true, 36) => b'j' as u16, (true, 37) => b'k' as u16, (true, 38) => b'l' as u16,
                    (true, 39) => b';' as u16, (true, 40) => b'\'' as u16, (true, 41) => b'`' as u16,
                    (true, 44) => b'z' as u16, (true, 45) => b'x' as u16, (true, 46) => b'c' as u16,
                    (true, 47) => b'v' as u16, (true, 48) => b'b' as u16, (true, 49) => b'n' as u16,
                    (true, 50) => b'm' as u16, (true, 51) => b',' as u16, (true, 52) => b'.' as u16,
                    (true, 53) => b'/' as u16,
                    (false, 2) => b'!' as u16, (false, 3) => b'@' as u16, (false, 4) => b'#' as u16,
                    (false, 5) => b'$' as u16, (false, 6) => b'%' as u16, (false, 7) => b'^' as u16,
                    (false, 8) => b'&' as u16, (false, 9) => b'*' as u16, (false, 10) => b'(' as u16,
                    (false, 11) => b')' as u16, (false, 12) => b'_' as u16, (false, 13) => b'+' as u16,
                    (false, 15) => b'\t' as u16, (false, 28) => b'\n' as u16, (false, 57) => b' ' as u16,
                    (false, 16) => b'Q' as u16, (false, 17) => b'W' as u16, (false, 18) => b'E' as u16,
                    (false, 19) => b'R' as u16, (false, 20) => b'T' as u16, (false, 21) => b'Y' as u16,
                    (false, 22) => b'U' as u16, (false, 23) => b'I' as u16, (false, 24) => b'O' as u16,
                    (false, 25) => b'P' as u16, (false, 26) => b'{' as u16, (false, 27) => b'}' as u16,
                    (false, 30) => b'A' as u16, (false, 31) => b'S' as u16, (false, 32) => b'D' as u16,
                    (false, 33) => b'F' as u16, (false, 34) => b'G' as u16, (false, 35) => b'H' as u16,
                    (false, 36) => b'J' as u16, (false, 37) => b'K' as u16, (false, 38) => b'L' as u16,
                    (false, 39) => b':' as u16, (false, 40) => b'"' as u16, (false, 41) => b'~' as u16,
                    (false, 44) => b'Z' as u16, (false, 45) => b'X' as u16, (false, 46) => b'C' as u16,
                    (false, 47) => b'V' as u16, (false, 48) => b'B' as u16, (false, 49) => b'N' as u16,
                    (false, 50) => b'M' as u16, (false, 51) => b'<' as u16, (false, 52) => b'>' as u16,
                    (false, 53) => b'?' as u16,
                    _ => {
                        // Fallback: if SDL is passing ASCII in scancode, map it directly
                        if norm { ascii_passthrough(idx) } else { ascii_shift(idx) }
                    },
                }
            }

            let task = mytask().ok_or(())?;
            let vaddr = arg as usize;
            if let Some(paddr) = task.vm_manager.translate_to_kva(vaddr) {
                unsafe {
                    let mut e = core::ptr::read(paddr as *const KbEntry);
                    let idx = e.kb_index as usize;
                    let val = match e.kb_table { 0 => us_kmap(true, idx), 1 => us_kmap(false, idx), _ => 0 };
                    e.kb_value = val;
                    core::ptr::write(paddr as *mut KbEntry, e);
                }
                Ok(Some(0))
            } else {
                Ok(Some((-14_isize) as usize))
            }
        }
        0x4B47 /* KDSKBENT */ => {
            crate::println!("[tty_ioctl] KDSKBENT");
            // Accept and ignore (no-op)
            let is_tty = if let Some(file_obj) = kernel_object.as_file() {
                if let Ok(metadata) = file_obj.metadata() {
                    if let FileType::CharDevice(info) = metadata.file_type {
                        if let Some(dev) = DeviceManager::get_manager().get_device(info.device_id) {
                            dev.capabilities().iter().any(|c| *c == DeviceCapability::Tty)
                        } else { false }
                    } else { false }
                } else { false }
            } else { false };
            if !is_tty { return Err(()); }
            Ok(Some(0))
        }
        _ => Ok(None),
    }
}

/// Return whether this object should be routed through Linux TTY ioctl
/// translation even when it is not registered in DeviceManager as a TTY.
///
/// # Arguments
///
/// * `request` - Linux ioctl request number.
/// * `kernel_object` - Open file object receiving the ioctl.
///
/// # Returns
///
/// `true` when the ioctl is a known TTY/PTTY operation for this object.
pub fn is_tty_ioctl_target(request: u32, kernel_object: &KernelObject) -> bool {
    match request {
        TIOCGPTN | TIOCSPTLCK | TIOCGPTLCK => devpts_file_object(kernel_object)
            .map(|devpts| devpts.is_master_endpoint())
            .unwrap_or(false),
        TIOCGWINSZ | TIOCSWINSZ | TIOCINQ | TIOCOUTQ => is_tty_or_pty_kernel_object(kernel_object),
        _ => is_tty_kernel_object(kernel_object),
    }
}

// The predicates only look at what the object is. Fetching the device would
// coerce `TtyDevice` to `dyn Device` and so link the whole terminal into any
// image that writes to a file, terminal or not.
fn is_tty_kernel_object(kernel_object: &KernelObject) -> bool {
    devpts_file_object(kernel_object).is_some_and(|devpts| !devpts.is_master_endpoint())
        || tty_char_device_from_object(kernel_object).is_some()
}

fn is_tty_or_pty_kernel_object(kernel_object: &KernelObject) -> bool {
    devpts_file_object(kernel_object).is_some()
        || tty_char_device_from_object(kernel_object).is_some()
}

fn tty_shared_device_from_object(
    kernel_object: &KernelObject,
) -> Option<Arc<dyn crate::device::Device>> {
    if let Some(tty) = devpts_file_object(kernel_object).and_then(|file| file.tty_device()) {
        let dev: Arc<dyn crate::device::Device> = tty;
        return Some(dev);
    }
    tty_char_device_from_object(kernel_object)
}

/// The terminal behind a character-device file.
fn tty_char_device_from_object(
    kernel_object: &KernelObject,
) -> Option<Arc<dyn crate::device::Device>> {
    let file_obj = kernel_object.as_file()?;
    let metadata = file_obj.metadata().ok()?;
    let FileType::CharDevice(info) = metadata.file_type else {
        return None;
    };
    let dev = DeviceManager::get_manager().get_device(info.device_id)?;
    if dev
        .capabilities()
        .iter()
        .any(|c| *c == DeviceCapability::Tty)
    {
        Some(dev)
    } else {
        None
    }
}

fn devpts_file_object(kernel_object: &KernelObject) -> Option<&DevPtsFileObject> {
    let file_obj = kernel_object.as_file()?;
    if let Some(devpts) = file_obj.as_any().downcast_ref::<DevPtsFileObject>() {
        return Some(devpts);
    }

    let vfs_file = file_obj.as_any().downcast_ref::<VfsFileObject>()?;
    vfs_file.inner().as_any().downcast_ref::<DevPtsFileObject>()
}

fn is_tty_object(kernel_object: &KernelObject) -> bool {
    tty_shared_device_from_object(kernel_object).is_some()
}

fn with_tty_device<R>(kernel_object: &KernelObject, f: impl FnOnce(&TtyDevice) -> R) -> Option<R> {
    let dev = tty_shared_device_from_object(kernel_object)?;
    let tty = dev.as_any().downcast_ref::<TtyDevice>()?;
    Some(f(tty))
}

fn write_user_i32(vaddr: usize, value: i32) -> Result<(), ()> {
    let task = mytask().ok_or(())?;
    copy_to_user(&task, vaddr, &value.to_ne_bytes()).map_err(|_| ())
}

fn read_user_i32(vaddr: usize) -> Result<i32, ()> {
    let task = mytask().ok_or(())?;
    let mut bytes = [0u8; 4];
    copy_from_user(&task, vaddr, &mut bytes).map_err(|_| ())?;
    Ok(i32::from_ne_bytes(bytes))
}

/// As on Linux, a terminal tells its foreground group only to the session it
/// controls, and to the holder of a pseudo-terminal's master side. A process
/// that merely received the terminal as stdio, such as a container started by
/// a daemon, gets ENOTTY, so its shell runs without job control instead of
/// stopping itself to wait for a foreground it can never have.
fn may_read_foreground_group(task: &crate::task::Task, object: &KernelObject) -> bool {
    devpts_file_object(object).is_some_and(|devpts| devpts.is_master_endpoint())
        || with_tty_device(object, |tty| task_controls_tty(task, tty)).unwrap_or(false)
}

fn task_controls_tty(task: &crate::task::Task, tty: &TtyDevice) -> bool {
    let Some(current_tty) = task.get_controlling_tty() else {
        return false;
    };
    let Some(this_tty) = tty.weak_self().and_then(|weak| weak.upgrade()) else {
        return false;
    };
    Arc::ptr_eq(&current_tty, &this_tty)
}

/// Resolve /dev/tty to the calling process's actual controlling terminal.
/// A PTY must not silently turn into the console at /dev/tty0.
pub fn controlling_tty_path(
    task: &crate::task::Task,
    vfs: &crate::fs::vfs_v2::manager::VfsManager,
) -> Option<alloc::string::String> {
    let tty = task.get_controlling_tty()?;
    let device: Arc<dyn crate::device::Device> = tty.clone();
    for (name, _, candidate) in DeviceManager::get_manager().get_named_devices_with_ids() {
        if Arc::ptr_eq(&device, &candidate) {
            return Some(alloc::format!("/dev/{}", name));
        }
    }
    let (entry, _) = vfs.resolve_path("/dev/pts").ok()?;
    let filesystem = entry.node().filesystem()?.upgrade()?;
    let devpts = filesystem
        .as_any()
        .downcast_ref::<crate::fs::vfs_v2::drivers::devpts::DevPtsFS>()?;
    let number = devpts.slave_number_for_tty(&tty)?;
    Some(alloc::format!("/dev/pts/{}", number))
}

/// Recheck identity after opening, including possible PTY number reuse.
pub fn is_controlling_tty_object(task: &crate::task::Task, object: &KernelObject) -> bool {
    with_tty_device(object, |tty| task_controls_tty(task, tty)).unwrap_or(false)
}

fn resolve_foreground_pgid_for_task(task: &crate::task::Task, user_pgid: usize) -> Option<usize> {
    let global_task_id = task.get_namespace().resolve_global_id(user_pgid)?;
    let group_leader = crate::sched::scheduler::get_task_by_id(global_task_id)?;
    if group_leader.get_process_group_id() != global_task_id {
        return None;
    }
    if group_leader.get_session_id() != task.get_session_id() {
        return None;
    }
    Some(global_task_id)
}

fn set_foreground_pgid_for_task(
    task: &crate::task::Task,
    object: &KernelObject,
    user_pgid: usize,
) -> Result<(), ()> {
    let global_pgid = resolve_foreground_pgid_for_task(task, user_pgid).ok_or(())?;
    with_tty_device(object, |tty| {
        if !task_controls_tty(task, tty)
            || tty.get_controlling_session_id() != Some(task.get_session_id())
        {
            return Err(());
        }
        tty.set_foreground_task_group_id(global_pgid);
        Ok(())
    })
    .ok_or(())?
}

pub fn try_auto_acquire_controlling_tty(kernel_object: &KernelObject) {
    let _ = acquire_controlling_tty(kernel_object, false);
}

pub fn check_open_allowed(kernel_object: &KernelObject) -> Result<(), ()> {
    with_tty_device(kernel_object, |tty| {
        if tty.is_exclusive() { Err(()) } else { Ok(()) }
    })
    .unwrap_or(Ok(()))
}

/// The terminal a handle is, for a new session to take as its controlling
/// terminal: one no session controls, and not a pseudo-terminal's master.
pub(crate) fn unclaimed_terminal(
    kernel_object: &KernelObject,
) -> Result<alloc::sync::Weak<TtyDevice>, &'static str> {
    if devpts_file_object(kernel_object).is_some_and(|file| file.is_master_endpoint()) {
        return Err("a pseudo-terminal master cannot be a controlling terminal");
    }
    with_tty_device(kernel_object, |tty| {
        if tty.get_controlling_session_id().is_some() {
            return Err("the terminal is another session's");
        }
        tty.weak_self().ok_or("terminal unavailable")
    })
    .ok_or("not a terminal")?
}

/// Make `terminal` the controlling terminal of `task`, a session leader with
/// none, and its group the terminal's foreground, as a session leader's own
/// TIOCSCTTY would.
pub(crate) fn attach_controlling_terminal(
    task: &crate::task::Task,
    terminal: &alloc::sync::Weak<TtyDevice>,
) -> Result<(), &'static str> {
    let tty = terminal.upgrade().ok_or("terminal closed")?;
    if !task.is_session_leader() || task.get_controlling_tty().is_some() {
        return Err("the task cannot take a controlling terminal");
    }
    if tty.get_controlling_session_id().is_some() {
        return Err("the terminal is another session's");
    }
    task.set_controlling_tty(Some(terminal.clone()));
    tty.set_controlling_session_id(task.get_session_id());
    tty.set_foreground_task_group_id(task.get_process_group_id());
    Ok(())
}

fn acquire_controlling_tty(kernel_object: &KernelObject, force: bool) -> Result<(), ()> {
    let task = mytask().ok_or(())?;
    with_tty_device(kernel_object, |tty| {
        if task_controls_tty(&task, tty) {
            return Ok(());
        }
        if task.get_controlling_tty().is_some() || !task.is_session_leader() {
            return Err(());
        }

        let session_id = task.get_session_id();
        if let Some(owner_session_id) = tty.get_controlling_session_id() {
            if owner_session_id != session_id && !force {
                return Err(());
            }
        }

        let weak = tty.weak_self().ok_or(())?;
        task.set_controlling_tty(Some(weak));
        tty.set_controlling_session_id(session_id);
        if tty.get_foreground_task_group_id().is_none() {
            tty.set_foreground_task_group_id(task.get_process_group_id());
        }
        Ok(())
    })
    .ok_or(())?
}

#[cfg(test)]
mod tests {
    use alloc::string::ToString;

    use crate::{
        fs::vfs_v2::{
            FileSystemOperations,
            drivers::devpts::{DevPtsFS, DevPtsFileObject},
        },
        object::KernelObject,
    };

    use super::*;

    fn devpts_master_slave_objects() -> (KernelObject, KernelObject) {
        let devpts = DevPtsFS::new();
        let root = devpts.root_node();
        let ptmx = devpts.lookup(&root, &"ptmx".to_string()).unwrap();
        let master = devpts.open(&ptmx, 0).unwrap();
        let master_devpts = master.as_any().downcast_ref::<DevPtsFileObject>().unwrap();
        let number = master_devpts.pty_number().unwrap();
        assert!(master_devpts.set_pty_slave_locked(false));

        let slave_node = devpts.lookup(&root, &number.to_string()).unwrap();
        let slave = devpts.open(&slave_node, 0).unwrap();

        (KernelObject::File(master), KernelObject::File(slave))
    }

    #[test_case]
    fn tcsetpgrp_requires_inherited_login_controlling_terminal() {
        use crate::sched::scheduler::{add_task, get_task_by_id, register_online_cpu, reset};
        use crate::task::{Task, TaskType};

        reset();
        let cpu = crate::arch::get_cpu().get_cpuid();
        register_online_cpu(cpu);
        let register = |name: &str| {
            let task = Task::new(name.into(), 1, TaskType::Kernel);
            task.init();
            let id = add_task(task, cpu);
            get_task_by_id(id).unwrap()
        };
        let login = register("login-session");
        let shell = register("bash-session");
        let job = register("foreground-job");
        shell.set_session_id(login.get_session_id());
        job.set_session_id(login.get_session_id());
        let (_master, slave) = devpts_master_slave_objects();
        let tty = devpts_file_object(&slave).unwrap().tty_device().unwrap();
        tty.set_foreground_task_group_id(shell.get_process_group_id());
        let job_pgid = shell
            .get_namespace()
            .resolve_local_id(job.get_id())
            .unwrap();

        // Merely passing a TTY as stdio leaves tcsetpgrp unable to transfer
        // foreground ownership; Ctrl-C continues targeting the parent shell.
        assert!(set_foreground_pgid_for_task(&shell, &slave, job_pgid).is_err());
        assert_eq!(tty.get_foreground_task_group_id(), Some(shell.get_id()));

        // Login acquires it first; fork inherits both SID and this association.
        login.set_controlling_tty(Some(Arc::downgrade(&tty)));
        tty.set_controlling_session_id(login.get_session_id());
        shell.set_controlling_tty(login.get_controlling_tty().as_ref().map(Arc::downgrade));
        assert!(set_foreground_pgid_for_task(&shell, &slave, job_pgid).is_ok());
        assert_eq!(tty.get_foreground_task_group_id(), Some(job.get_id()));

        // A foreground handoff must still reject a different session.
        job.set_session_id(login.get_session_id().wrapping_add(1));
        assert!(set_foreground_pgid_for_task(&shell, &slave, job_pgid).is_err());
        drop(job);
        drop(shell);
        drop(login);
        reset();
    }

    #[test_case]
    fn a_new_session_takes_only_an_unclaimed_terminal() {
        use crate::sched::scheduler::{add_task, get_task_by_id, register_online_cpu, reset};
        use crate::task::{Task, TaskType};

        reset();
        let cpu = crate::arch::get_cpu().get_cpuid();
        register_online_cpu(cpu);
        let register = |name: &str| {
            let task = Task::new(name.into(), 1, TaskType::Kernel);
            task.init();
            let id = add_task(task, cpu);
            get_task_by_id(id).unwrap()
        };
        let container = register("container-session");
        let other = register("other-session");
        assert!(container.is_session_leader() && other.is_session_leader());
        let (master, slave) = devpts_master_slave_objects();
        assert!(unclaimed_terminal(&master).is_err());
        let terminal = unclaimed_terminal(&slave).unwrap();

        attach_controlling_terminal(&container, &terminal).unwrap();
        let tty = devpts_file_object(&slave).unwrap().tty_device().unwrap();
        assert!(task_controls_tty(&container, &tty));
        assert_eq!(
            tty.get_controlling_session_id(),
            Some(container.get_session_id())
        );
        assert_eq!(
            tty.get_foreground_task_group_id(),
            Some(container.get_process_group_id())
        );
        assert!(may_read_foreground_group(&container, &slave));

        // Once claimed, it is no other session's to take.
        assert!(unclaimed_terminal(&slave).is_err());
        assert!(attach_controlling_terminal(&other, &terminal).is_err());
        assert!(!task_controls_tty(&other, &tty));
        drop(other);
        drop(container);
        reset();
    }

    #[test_case]
    fn foreground_group_is_reported_only_to_the_controlling_session() {
        let task = crate::task::new_user_task("tcgetpgrp-test".into(), 1);
        let (master, slave) = devpts_master_slave_objects();
        let tty = devpts_file_object(&slave).unwrap().tty_device().unwrap();
        assert!(may_read_foreground_group(&task, &master));
        assert!(!may_read_foreground_group(&task, &slave));
        task.set_controlling_tty(Some(Arc::downgrade(&tty)));
        assert!(may_read_foreground_group(&task, &slave));
    }

    #[test_case]
    fn dev_tty_resolves_controlling_pty_without_standard_fds() {
        let vfs = crate::fs::VfsManager::new();
        vfs.create_dir("/dev").unwrap();
        vfs.create_dir("/dev/pts").unwrap();
        let devpts = DevPtsFS::new();
        vfs.mount(devpts.clone(), "/dev/pts", 0).unwrap();
        let root = devpts.root_node();
        let ptmx = devpts.lookup(&root, &"ptmx".to_string()).unwrap();
        let first = devpts.open(&ptmx, 0).unwrap();
        let second = devpts.open(&ptmx, 0).unwrap();
        let first = first.as_any().downcast_ref::<DevPtsFileObject>().unwrap();
        let second = second.as_any().downcast_ref::<DevPtsFileObject>().unwrap();
        second.set_pty_slave_locked(false);
        let terminal = second.connected_tty_device();
        let task = crate::task::new_user_task("dev-tty-test".into(), 1);
        task.set_controlling_tty(Some(Arc::downgrade(&terminal)));
        assert!(task.handle_table.active_handles().is_empty());

        let path = controlling_tty_path(&task, &vfs).unwrap();
        assert_eq!(path, "/dev/pts/1");
        let opened = vfs.open(&path, 2).unwrap();
        assert!(is_controlling_tty_object(&task, &opened));
        first
            .connected_tty_device()
            .set_foreground_task_group_id(111);
        with_tty_device(&opened, |tty| tty.set_foreground_task_group_id(222)).unwrap();
        assert_eq!(terminal.get_foreground_task_group_id(), Some(222));
        assert_eq!(
            first.connected_tty_device().get_foreground_task_group_id(),
            Some(111)
        );

        // The same slave number in a different DevPTS mount is not this tty.
        let foreign = DevPtsFS::new();
        let foreign_root = foreign.root_node();
        let foreign_ptmx = foreign.lookup(&foreign_root, &"ptmx".to_string()).unwrap();
        let _foreign_first = foreign.open(&foreign_ptmx, 0).unwrap();
        let _foreign_second = foreign.open(&foreign_ptmx, 0).unwrap();
        assert_eq!(foreign.slave_number_for_tty(&terminal), None);
        task.clear_controlling_tty();
        assert!(controlling_tty_path(&task, &vfs).is_none());
    }

    #[test_case]
    fn tcgets_layout_matches_kernel_uapi_not_termios2() {
        assert_eq!(core::mem::size_of::<LinuxTermios>(), 36);
        assert_eq!(core::mem::offset_of!(LinuxTermios, c_cc), 17);
    }

    #[test_case]
    fn test_devpts_master_tty_ioctl_routing_is_limited() {
        let (master, _slave) = devpts_master_slave_objects();

        assert!(is_tty_ioctl_target(TIOCGPTN, &master));
        assert!(is_tty_ioctl_target(TIOCSPTLCK, &master));
        assert!(is_tty_ioctl_target(TIOCGPTLCK, &master));
        assert!(is_tty_ioctl_target(TIOCGWINSZ, &master));
        assert!(is_tty_ioctl_target(TIOCSWINSZ, &master));
        assert!(is_tty_ioctl_target(TIOCINQ, &master));
        assert!(is_tty_ioctl_target(TIOCOUTQ, &master));
        assert!(!is_tty_ioctl_target(TIOCSCTTY, &master));
        assert!(!is_tty_ioctl_target(TIOCSPGRP, &master));
    }

    #[test_case]
    fn test_devpts_slave_routes_as_tty_not_pty_master() {
        let (_master, slave) = devpts_master_slave_objects();

        assert!(!is_tty_ioctl_target(TIOCGPTN, &slave));
        assert!(!is_tty_ioctl_target(TIOCSPTLCK, &slave));
        assert!(!is_tty_ioctl_target(TIOCGPTLCK, &slave));
        assert!(is_tty_ioctl_target(TIOCSCTTY, &slave));
        assert!(is_tty_ioctl_target(TIOCSPGRP, &slave));
        assert!(is_tty_ioctl_target(TIOCGWINSZ, &slave));
    }
}
