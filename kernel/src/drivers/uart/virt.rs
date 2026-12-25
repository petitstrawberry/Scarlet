// UART driver for QEMU virt machine

use crate::sync::{IrqRwSpinLock, IrqSpinLock};
use alloc::{boxed::Box, collections::VecDeque, sync::Arc};
use core::any::Any;

use crate::{
    device::{
        Device, DeviceInfo, DeviceType,
        char::CharDevice,
        events::{
            DeviceEventEmitter, DeviceEventListener, EventCapableDevice, InputEvent,
            InterruptCapableDevice,
        },
        manager::{DeviceManager, DriverPriority},
        platform::{
            PlatformDeviceDriver, PlatformDeviceInfo, resource::PlatformDeviceResourceType,
        },
    },
    driver_initcall,
    interrupt::{InterruptClaim, InterruptId},
    object::capability::{ControlOps, MemoryMappingOps, Selectable},
};

/// Where the registers are.
#[derive(Clone, Copy)]
enum Registers {
    Mmio(usize),
    #[cfg(target_arch = "x86_64")]
    Port(u16),
}

pub struct Uart {
    // inner: Arc<IrqSpinLock<UartInner>>,
    registers: Registers,
    interrupt_id: IrqRwSpinLock<Option<InterruptId>>,
    rx_buffer: IrqSpinLock<VecDeque<u8>>,
    event_emitter: IrqSpinLock<DeviceEventEmitter>,
    // Serializes TX access across all callers (kernel _print, TTY write, echo).
    tx_lock: IrqSpinLock<()>,
}

pub const RHR_OFFSET: usize = 0x00;
pub const THR_OFFSET: usize = 0x00;
pub const IER_OFFSET: usize = 0x01; // Interrupt Enable Register
pub const IIR_OFFSET: usize = 0x02; // Interrupt Identification Register
pub const FCR_OFFSET: usize = 0x02; // FIFO Control Register (write only)
pub const LCR_OFFSET: usize = 0x03; // Line Control Register
pub const LSR_OFFSET: usize = 0x05;

pub const LSR_THRE: u8 = 0x20;
pub const LSR_DR: u8 = 0x01;

// IER bits
pub const IER_RDA: u8 = 0x01; // Received Data Available
pub const IER_RLS: u8 = 0x04; // Receiver Line Status

// IIR bits
pub const IIR_PENDING: u8 = 0x01; // 0=interrupt pending, 1=no interrupt
pub const IIR_RDA: u8 = 0x04; // Received Data Available
pub const IIR_RX_TIMEOUT: u8 = 0x0C; // Receive FIFO has unread data after an idle interval

const fn receive_interrupt_pending(iir: u8) -> bool {
    iir & IIR_PENDING == 0 && matches!(iir & 0x0E, IIR_RDA | IIR_RX_TIMEOUT)
}

// FCR bits
pub const FCR_ENABLE: u8 = 0x01; // FIFO enable
pub const FCR_CLEAR_RX: u8 = 0x02; // Clear receive FIFO
pub const FCR_CLEAR_TX: u8 = 0x04; // Clear transmit FIFO

pub const LCR_BAUD_LATCH: u8 = 0x80; // Set baud rate divisor latch access bit

/// Initialize a statically located 16550-compatible UART for BSPs.
///
/// This performs only the register programming needed for polled serial
/// output/input; it does not allocate a device object, register a driver with
/// [`DeviceManager`], or require FDT discovery. The BSP selects this driver
/// directly and may then point the early console at the same base address.
pub fn init_static_ns16550(base_addr: usize) {
    fn write(base: usize, offset: usize, value: u8) {
        // SAFETY: The BSP supplies a valid statically mapped MMIO base.
        unsafe { crate::arch::mmio::write8(base + offset, value) };
    }
    write(base_addr, IER_OFFSET, 0x00);
    write(base_addr, LCR_OFFSET, LCR_BAUD_LATCH);
    write(base_addr, 0x00, 0x03);
    write(base_addr, 0x01, 0x00);
    write(base_addr, LCR_OFFSET, 0x03);
    write(
        base_addr,
        FCR_OFFSET,
        FCR_ENABLE | FCR_CLEAR_RX | FCR_CLEAR_TX,
    );
}

impl Uart {
    pub fn new(base: usize) -> Self {
        Self::with_registers(Registers::Mmio(base))
    }

    fn with_registers(registers: Registers) -> Self {
        Uart {
            registers,
            interrupt_id: IrqRwSpinLock::new(None),
            rx_buffer: IrqSpinLock::new(VecDeque::new()),
            event_emitter: IrqSpinLock::new(DeviceEventEmitter::new()),
            tx_lock: IrqSpinLock::new(()),
        }
    }

    pub fn init(&self) {
        // Disable all interrupts
        self.reg_write(IER_OFFSET, 0x00);

        // Set special mode to set baud rate
        self.reg_write(LCR_OFFSET, LCR_BAUD_LATCH);

        // LSB of baud rate divisor
        self.reg_write(0x00, 0x03);

        // MSB of baud rate divisor
        self.reg_write(0x01, 0x00);

        // Set line control register for 8 data bits, no parity, 1 stop bit
        self.reg_write(LCR_OFFSET, 0x03); // 8 bits, no

        // Enable FIFO
        self.reg_write(FCR_OFFSET, FCR_ENABLE | FCR_CLEAR_RX | FCR_CLEAR_TX);
    }

    /// Enable UART-side interrupts after the controller line has been registered.
    pub fn enable_interrupts(&self, interrupt_id: InterruptId) -> Result<(), &'static str> {
        self.interrupt_id.write().replace(interrupt_id);
        // Enable receive data available interrupt
        self.reg_write(IER_OFFSET, IER_RDA);

        Ok(())
    }

    fn reg_write(&self, offset: usize, value: u8) {
        match self.registers {
            Registers::Mmio(base) => unsafe { crate::arch::mmio::write8(base + offset, value) },
            // SAFETY: the probe got these ports as the resource of this device.
            #[cfg(target_arch = "x86_64")]
            Registers::Port(base) => unsafe {
                crate::arch::port::outb(base + offset as u16, value)
            },
        }
    }

    fn reg_read(&self, offset: usize) -> u8 {
        match self.registers {
            Registers::Mmio(base) => unsafe { crate::arch::mmio::read8(base + offset) },
            // SAFETY: as in `reg_write`.
            #[cfg(target_arch = "x86_64")]
            Registers::Port(base) => unsafe { crate::arch::port::inb(base + offset as u16) },
        }
    }

    fn write_byte_internal(&self, c: u8) {
        while self.reg_read(LSR_OFFSET) & LSR_THRE == 0 {
            core::hint::spin_loop();
        }
        self.reg_write(THR_OFFSET, c);
    }

    fn hardware_can_read(&self) -> bool {
        self.reg_read(LSR_OFFSET) & LSR_DR != 0
    }

    fn can_write(&self) -> bool {
        self.reg_read(LSR_OFFSET) & LSR_THRE != 0
    }

    fn drain_rx(&self) {
        // Drain all available RX bytes. Reading only one byte can leave the
        // FIFO non-empty without producing a new edge, which loses interactive
        // input such as "ls\n" after the first interrupt.
        while self.hardware_can_read() {
            let c = self.reg_read(RHR_OFFSET);
            self.emit_event(&InputEvent { data: c });
            self.rx_buffer.lock().push_back(c);
        }
    }
}

impl MemoryMappingOps for Uart {
    fn get_mapping_info(
        &self,
        _offset: usize,
        _length: usize,
    ) -> Result<crate::object::capability::MemoryMappingInfo, &'static str> {
        Err("Memory mapping not supported for UART")
    }

    fn on_mapped(&self, _vaddr: usize, _paddr: u64, _length: usize, _offset: usize) {
        // UART devices don't support memory mapping
    }

    fn on_unmapped(&self, _vaddr: usize, _length: usize) {
        // UART devices don't support memory mapping
    }

    fn supports_mmap(&self) -> bool {
        false
    }
}

// =============================================================================
// Emergency console registration
// =============================================================================

use core::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};

static EMERGENCY_UART_BASE: AtomicUsize = AtomicUsize::new(0);

fn emergency_putc(byte: u8) {
    let base = EMERGENCY_UART_BASE.load(AtomicOrdering::Acquire);
    if base == 0 {
        return;
    }
    for _ in 0..EMERGENCY_TX_RETRY_LIMIT {
        let lsr = unsafe { crate::arch::mmio::read8(base + LSR_OFFSET) };
        if lsr & LSR_THRE != 0 {
            unsafe { crate::arch::mmio::write8(base + THR_OFFSET, byte) };
            return;
        }
        core::hint::spin_loop();
    }
}

const EMERGENCY_TX_RETRY_LIMIT: usize = 256;

// =============================================================================
// Emergency console
// =============================================================================

static UART_CAPS: [crate::device::DeviceCapability; 1] = [crate::device::DeviceCapability::Serial];

impl Device for Uart {
    fn device_type(&self) -> DeviceType {
        DeviceType::Char
    }

    fn name(&self) -> &'static str {
        "virt-uart"
    }

    fn as_any(&self) -> &dyn Any {
        self
    }

    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }

    fn as_char_device(&self) -> Option<&dyn CharDevice> {
        Some(self)
    }

    fn capabilities(&self) -> &'static [crate::device::DeviceCapability] {
        &UART_CAPS
    }

    fn as_event_capable(&self) -> Option<&dyn EventCapableDevice> {
        Some(self)
    }
}

impl CharDevice for Uart {
    fn read_byte(&self) -> Option<u8> {
        let mut buffer = self.rx_buffer.lock();
        buffer.pop_front()
    }

    fn write_byte(&self, byte: u8) -> Result<(), &'static str> {
        let _lock = self.tx_lock.lock();

        self.write_byte_internal(byte);
        Ok(())
    }

    fn write(&self, buffer: &[u8]) -> Result<usize, &'static str> {
        if buffer.is_empty() {
            return Ok(0);
        }
        let _lock = self.tx_lock.lock();

        for &byte in buffer {
            self.write_byte_internal(byte);
        }

        Ok(buffer.len())
    }

    fn can_read(&self) -> bool {
        !self.rx_buffer.lock().is_empty()
    }

    fn can_write(&self) -> bool {
        self.can_write()
    }
}

impl ControlOps for Uart {
    // UART devices don't support control operations by default
    fn control(&self, _command: u32, _arg: usize) -> Result<i32, &'static str> {
        Err("Control operations not supported")
    }
}

impl EventCapableDevice for Uart {
    fn register_event_listener(&self, listener: alloc::sync::Weak<dyn DeviceEventListener>) {
        self.event_emitter.lock().register_listener(listener);
    }

    fn unregister_event_listener(&self, _listener_id: &str) {
        // Implementation later - normally WeakRef is automatically removed
    }

    fn emit_event(&self, event: &dyn crate::device::events::DeviceEvent) {
        self.event_emitter.lock().emit(event);
    }
}

impl InterruptCapableDevice for Uart {
    fn handle_interrupt(&self) -> crate::interrupt::InterruptResult<()> {
        let _ = self.claim_interrupt()?;
        Ok(())
    }

    fn interrupt_id(&self) -> Option<InterruptId> {
        self.interrupt_id.read().clone()
    }

    fn claim_interrupt(&self) -> crate::interrupt::InterruptResult<InterruptClaim> {
        let iir = self.reg_read(IIR_OFFSET);
        if iir & IIR_PENDING != 0 {
            return Ok(InterruptClaim::NotMine);
        }

        // A receive timeout also requires draining the FIFO. Acknowledging it
        // without reading leaves the UART line asserted, causing an IRQ storm
        // and preventing subsequent console input from making progress.
        if receive_interrupt_pending(iir) {
            self.drain_rx();
        }
        Ok(InterruptClaim::Handled)
    }
}

impl Selectable for Uart {
    fn wait_until_ready(
        &self,
        _interest: crate::object::capability::selectable::ReadyInterest,
        _trapframe: &mut crate::arch::Trapframe,
        _timeout_ticks: Option<u64>,
        _min_wait_ticks: u64,
    ) -> crate::object::capability::selectable::SelectWaitOutcome {
        crate::object::capability::selectable::SelectWaitOutcome::Ready
    }
}

pub(crate) fn register_uart() {
    use alloc::vec;

    // Create UART platform device driver
    let driver = Box::new(PlatformDeviceDriver::new(
        "virt-uart-driver",
        uart_probe,
        uart_remove,
        vec!["ns16550a", "ns16550", "uart16550", "serial"],
    ));

    // Register with Core priority since UART is essential for early console output
    DeviceManager::get_manager().register_driver(driver, DriverPriority::Core);
}

/// Probe function for UART devices
fn uart_probe(device_info: &PlatformDeviceInfo) -> Result<(), &'static str> {
    crate::println!("Probing UART device: {}", device_info.name());

    #[cfg(target_arch = "x86_64")]
    if let Some(ports) = device_info
        .get_resources()
        .iter()
        .find(|r| r.res_type == PlatformDeviceResourceType::IO)
    {
        let base = u16::try_from(ports.start).map_err(|_| "UART port out of range")?;
        // The early console has set up the line, and stays the emergency one.
        return register_device(device_info, Uart::with_registers(Registers::Port(base)));
    }

    // Get memory resource (base address)
    let memory_resource = device_info
        .get_resources()
        .iter()
        .find(|r| r.res_type == PlatformDeviceResourceType::MEM)
        .ok_or("No memory resource found for UART")?;

    let paddr = memory_resource.start;
    let size = memory_resource.size()?;
    crate::println!("UART paddr: {:#x}, size: {:#x}", paddr, size);

    // Map the UART's physical MMIO region into the kernel virtual address space.
    let base_addr = crate::vm::ioremap(paddr, size).map_err(|e| {
        crate::println!("UART ioremap({:#x}, {:#x}) failed: {}", paddr, size, e);
        e
    })?;
    crate::println!("UART base address (virt): {:#x}", base_addr);

    // Create UART instance
    let uart = Uart::new(base_addr);

    // Initialize UART
    uart.init();
    register_device(device_info, uart)?;

    // Publish the UART base address for the emergency console and register it.
    EMERGENCY_UART_BASE.store(base_addr, AtomicOrdering::Release);
    crate::log::register_emergency_putc(emergency_putc);
    #[cfg(target_arch = "aarch64")]
    crate::arch::earlycon::register_runtime_ns16550(paddr, base_addr);

    Ok(())
}

/// Connect the interrupt of an initialized UART and publish the device.
fn register_device(device_info: &PlatformDeviceInfo, uart: Uart) -> Result<(), &'static str> {
    let uart = Arc::new(uart);

    // Get interrupt resource if available
    if let Some(irq_resource) = device_info
        .get_resources()
        .iter()
        .find(|r| r.res_type == PlatformDeviceResourceType::IRQ)
    {
        let uart_interrupt_id = crate::interrupt::register_and_enable_platform_irq_device(
            irq_resource,
            uart.clone(),
            crate::arch::get_cpu().get_cpuid() as u32,
        )
        .map_err(|_| "Failed to register UART interrupt")?;
        crate::println!("UART interrupt ID: {}", uart_interrupt_id);

        // Enable UART interrupts
        if let Err(e) = uart.enable_interrupts(uart_interrupt_id) {
            crate::println!("Failed to enable UART interrupts: {}", e);
            // Continue without interrupts - polling mode will work
        } else {
            crate::println!("UART interrupts enabled (ID: {})", uart_interrupt_id);
            crate::println!("UART interrupt device registered");
        }
    } else {
        crate::println!("No interrupt resource found for UART, using polling mode");
    }

    // Register the UART device with the device manager
    let device_id = DeviceManager::get_manager().register_device(uart);
    crate::println!("UART device registered with ID: {}", device_id);
    Ok(())
}

/// Remove function for UART devices  
fn uart_remove(_device_info: &PlatformDeviceInfo) -> Result<(), &'static str> {
    // TODO: Implement device removal logic
    Ok(())
}

driver_initcall!(register_uart);

#[cfg(test)]
mod tests {
    use super::receive_interrupt_pending;

    #[test_case]
    fn receive_data_and_fifo_timeout_both_require_draining() {
        for iir in [0x04, 0xC4, 0x0C, 0xCC] {
            assert!(receive_interrupt_pending(iir), "IIR={iir:#x}");
        }
    }

    #[test_case]
    fn non_receive_interrupts_do_not_require_draining() {
        for iir in [0x01, 0xC1, 0x02, 0xC2, 0x06, 0xC6, 0x0E, 0xCE] {
            assert!(!receive_interrupt_pending(iir), "IIR={iir:#x}");
        }
    }
}
