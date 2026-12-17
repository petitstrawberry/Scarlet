use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

#[repr(usize)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum EarlyUartKind {
    None = 0,
    Pl011 = 1,
    QcomGeni = 2,
    Ns16550 = 3,
}

impl EarlyUartKind {
    fn from_raw(value: usize) -> Self {
        match value {
            1 => Self::Pl011,
            2 => Self::QcomGeni,
            3 => Self::Ns16550,
            _ => Self::None,
        }
    }
}

static EARLY_UART_KIND: AtomicUsize = AtomicUsize::new(EarlyUartKind::None as usize);
static EARLY_UART_VADDR: AtomicUsize = AtomicUsize::new(0);
static BOOT_SELECTED_UART: AtomicBool = AtomicBool::new(false);
#[cfg(feature = "limine")]
static PENDING_QCOM_GENI_PADDR: AtomicUsize = AtomicUsize::new(0);

fn publish_uart(kind: EarlyUartKind, vaddr: usize) {
    EARLY_UART_VADDR.store(vaddr, Ordering::Relaxed);
    EARLY_UART_KIND.store(kind as usize, Ordering::Release);
    crate::log::select_emergency_putc(emergency_uart_putc);
}

/// Return whether the boot contract selected an early UART.
///
/// Runtime console discovery uses this to avoid turning an unrelated serial
/// device into the kernel console merely because its driver was registered.
pub(crate) fn has_active_uart() -> bool {
    BOOT_SELECTED_UART.load(Ordering::Acquire)
}

fn try_uart_putc(c: u8) -> bool {
    let kind = EarlyUartKind::from_raw(EARLY_UART_KIND.load(Ordering::Acquire));
    let uart = EARLY_UART_VADDR.load(Ordering::Relaxed);
    if kind == EarlyUartKind::None || uart == 0 {
        return false;
    }

    match kind {
        EarlyUartKind::None => return false,
        EarlyUartKind::Pl011 => {
            const UART_DR: usize = 0x000;
            const UART_FR: usize = 0x018;
            const UART_FR_TXFF: u32 = 1 << 5;

            // SAFETY: registration publishes an FDT-validated PL011 MMIO page
            // only after its Device mapping is active in Scarlet's HHDM.
            unsafe {
                while ((uart + UART_FR) as *const u32).read_volatile() & UART_FR_TXFF != 0 {
                    core::hint::spin_loop();
                }
                ((uart + UART_DR) as *mut u32).write_volatile(c as u32);
            }
        }
        EarlyUartKind::Ns16550 => {
            // Only byte-wide, unshifted register layouts are registered below.
            // Bound emergency output even if the device stops accepting bytes.
            for _ in 0..256 {
                unsafe {
                    if ((uart + 5) as *const u8).read_volatile() & 0x20 != 0 {
                        (uart as *mut u8).write_volatile(c);
                        return true;
                    }
                }
                core::hint::spin_loop();
            }
            return false;
        }
        EarlyUartKind::QcomGeni => {
            return crate::drivers::uart::qcom_geni::early_write_byte(uart, c);
        }
    }

    true
}

/// Take one received byte from the early UART, if one is waiting.
///
/// This polls the receiver; it does not use the UART's interrupt.
pub fn early_getc() -> Option<u8> {
    let kind = EarlyUartKind::from_raw(EARLY_UART_KIND.load(Ordering::Acquire));
    let uart = EARLY_UART_VADDR.load(Ordering::Relaxed);
    if uart == 0 {
        return None;
    }
    match kind {
        EarlyUartKind::Pl011 => {
            const UART_DR: usize = 0x000;
            const UART_FR: usize = 0x018;
            const UART_FR_RXFE: u32 = 1 << 4;
            // SAFETY: as for output, the published address is a mapped PL011.
            unsafe {
                if ((uart + UART_FR) as *const u32).read_volatile() & UART_FR_RXFE != 0 {
                    return None;
                }
                Some(((uart + UART_DR) as *const u32).read_volatile() as u8)
            }
        }
        EarlyUartKind::Ns16550 => {
            // SAFETY: as for output, byte-wide unshifted registers.
            unsafe {
                if ((uart + 5) as *const u8).read_volatile() & 0x01 == 0 {
                    return None;
                }
                Some((uart as *const u8).read_volatile())
            }
        }
        EarlyUartKind::None | EarlyUartKind::QcomGeni => None,
    }
}

fn emergency_uart_putc(c: u8) {
    let kind = EarlyUartKind::from_raw(EARLY_UART_KIND.load(Ordering::Acquire));
    let uart = EARLY_UART_VADDR.load(Ordering::Relaxed);
    if kind == EarlyUartKind::None || uart == 0 {
        return;
    }

    match kind {
        EarlyUartKind::None => {}
        EarlyUartKind::Pl011 | EarlyUartKind::Ns16550 => {
            let _ = try_uart_putc(c);
        }
        EarlyUartKind::QcomGeni => {
            let _ = crate::drivers::uart::qcom_geni::try_emergency_write_byte(uart, c);
        }
    }
}

/// Write one byte to the active early UART or framebuffer fallback.
///
/// # Arguments
///
/// * `c` - Byte to emit.
#[cfg(not(feature = "hosted"))]
pub fn early_putc(c: u8) {
    if try_uart_putc(c) {
        #[cfg(feature = "linux-boot")]
        if crate::earlyfb::is_redirection_enabled() {
            crate::earlyfb::putc(c);
        }
        return;
    }

    crate::earlyfb::putc(c);
}

/// Registers an FDT-validated PL011 physical address for early output.
///
/// # Arguments
///
/// * `paddr` - Physical base of the PL011 register window.
#[cfg(feature = "linux-boot")]
pub(crate) fn register_linux_boot_pl011(
    paddr: usize,
    direct_map: crate::vm::direct_map::DirectMapWindow,
) {
    publish_uart(
        EarlyUartKind::Pl011,
        direct_map
            .phys_to_virt(crate::mem::address::PhysAddr::new(paddr as u64))
            .expect("early UART is outside the direct map")
            .as_usize(),
    );
    BOOT_SELECTED_UART.store(true, Ordering::Release);
}

/// Prepare an FDT-selected Qualcomm GENI UART for the Limine page-table handoff.
///
/// The UART remains inactive until [`activate_after_boot_page_table_switch`]
/// confirms that Scarlet's Device-typed HHDM mapping is live.
///
/// # Arguments
///
/// * `paddr` - Physical base of the GENI serial-engine register window.
#[cfg(feature = "limine")]
pub(crate) fn prepare_limine_qcom_geni(paddr: usize) {
    PENDING_QCOM_GENI_PADDR.store(paddr, Ordering::Release);
}

/// Activate a prepared early UART after Scarlet installs its boot page table.
///
/// # Returns
///
/// `true` when a pending Qualcomm GENI UART was activated.
pub(crate) fn activate_after_boot_page_table_switch(
    direct_map: crate::vm::direct_map::DirectMapWindow,
) -> bool {
    #[cfg(feature = "limine")]
    {
        let paddr = PENDING_QCOM_GENI_PADDR.load(Ordering::Acquire);
        if paddr != 0 {
            crate::earlyfb::deactivate();
            publish_uart(
                EarlyUartKind::QcomGeni,
                direct_map
                    .phys_to_virt(crate::mem::address::PhysAddr::new(paddr as u64))
                    .expect("early UART is outside the direct map")
                    .as_usize(),
            );
            BOOT_SELECTED_UART.store(true, Ordering::Release);
            for &byte in b"\x1b[2J\x1b[H" {
                emergency_uart_putc(byte);
            }
            return true;
        }
    }

    false
}

/// Move Qualcomm GENI early output to the runtime driver's ioremap address.
///
/// # Arguments
///
/// * `vaddr` - Device-typed virtual base returned by `ioremap`.
pub(crate) fn register_runtime_qcom_geni(vaddr: usize) {
    if !has_active_uart()
        || EarlyUartKind::from_raw(EARLY_UART_KIND.load(Ordering::Acquire))
            != EarlyUartKind::QcomGeni
    {
        return;
    }
    crate::earlyfb::deactivate();
    publish_uart(EarlyUartKind::QcomGeni, vaddr);
}

/// Activate a probed 16550 only when the boot contract selected that device.
/// The runtime mapping remains valid for normal and emergency console output.
pub(crate) fn register_runtime_ns16550(paddr: u64, vaddr: usize) {
    let selected = crate::device::fdt::FdtManager::get_manager()
        .get_fdt()
        .and_then(|fdt| fdt.chosen().stdout())
        .is_some_and(|node| {
            let supported = node
                .compatible()
                .is_some_and(|c| c.all().any(|s| matches!(s, "ns16550a" | "ns16550")));
            let shift = node.property("reg-shift").map_or(Some(0), |p| p.as_usize());
            let width = node
                .property("reg-io-width")
                .map_or(Some(1), |p| p.as_usize());
            let address = node
                .reg()
                .and_then(|mut r| r.next())
                .map(|r| r.starting_address as u64);
            supported && shift == Some(0) && width == Some(1) && address == Some(paddr)
        });
    if selected {
        publish_uart(EarlyUartKind::Ns16550, vaddr);
        BOOT_SELECTED_UART.store(true, Ordering::Release);
    }
}

/// Initialize the framebuffer fallback when no early UART is active.
pub fn early_console_init() {
    if EarlyUartKind::from_raw(EARLY_UART_KIND.load(Ordering::Acquire)) != EarlyUartKind::None {
        return;
    }
    if crate::earlyfb::is_initialized() {
        return;
    }

    #[cfg(feature = "limine")]
    {
        let Some(response) = crate::boot::limine::FRAMEBUFFER_REQUEST.response() else {
            return;
        };
        let Some(framebuffer) = response.framebuffers().iter().next() else {
            return;
        };

        crate::earlyfb::init(framebuffer);
    }
}

/// Write a string through the architecture early console.
///
/// # Arguments
///
/// * `s` - String to emit.
pub fn early_console_write(s: &str) {
    for byte in s.bytes() {
        early_putc(byte);
    }
}

#[cfg(test)]
mod tests {
    use super::EarlyUartKind;

    #[test_case]
    fn unknown_uart_kind_is_safely_disabled() {
        assert_eq!(EarlyUartKind::from_raw(0), EarlyUartKind::None);
        assert_eq!(EarlyUartKind::from_raw(usize::MAX), EarlyUartKind::None);
        assert_eq!(EarlyUartKind::from_raw(1), EarlyUartKind::Pl011);
        assert_eq!(EarlyUartKind::from_raw(2), EarlyUartKind::QcomGeni);
        assert_eq!(EarlyUartKind::from_raw(3), EarlyUartKind::Ns16550);
    }
}

#[cfg(feature = "hosted")]
pub fn early_putc(c: u8) {
    use std::io::Write;
    let _ = std::io::stderr().write_all(&[c]);
}
