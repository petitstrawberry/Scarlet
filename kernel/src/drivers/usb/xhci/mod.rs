//! xHCI (USB 3.0) Host Controller Driver
//!
//! This module implements the xHCI host controller driver for Scarlet kernel.
//! It supports PCI-based xHCI controllers and provides USB device enumeration
//! and HID boot protocol support.

pub mod context;
pub mod registers;
pub mod ring;
pub mod trb;

extern crate alloc;

use crate::device::Device;
use crate::device::block::{
    BlockDevice,
    request::{BlockIORequest, BlockIORequestType, BlockIOResult},
};
use crate::device::events::InterruptCapableDevice;
use crate::device::iommu::{DmaContext, DmaMapping, IommuMapFlags};
use crate::device::manager::{DeviceManager, DriverPriority};
#[cfg(feature = "network")]
use crate::device::network::DevicePacket;
#[cfg(feature = "network")]
use crate::device::network::MacAddress;
use crate::device::pci::config::{self, PciConfig};
use crate::device::pci::device::PciDeviceInfo;
use crate::device::pci::driver::{PciDeviceDriver, PciDeviceId};
use crate::device::pci::intx::PciIntxInterruptSource;
use crate::device::usb::{
    UsbDeviceIdentity, UsbDeviceLocation, UsbHostController, UsbInterruptInDriver,
    UsbInterruptInEndpointInfo, UsbInterruptInHandler,
};
use crate::driver_initcall;
#[cfg(feature = "network")]
use crate::drivers::usb::cdc_ncm::{
    CdcNcmDevice, CdcNcmInterfaceConfig, CdcNcmParameters, CdcNcmTransport, Ntb16TxBatch,
    ntb_input_size_payload, parse_configuration as parse_cdc_ncm_configuration, parse_mac_address,
    validate_mac_address,
};
use crate::drivers::usb::core::descriptor::{
    ConfigurationDescriptor, DescriptorHeader, DeviceDescriptor, EndpointDescriptor,
    InterfaceDescriptor,
};
use crate::drivers::usb::core::device::{UsbDevice, UsbDeviceState, UsbSpeed};
use crate::drivers::usb::hid::boot::{
    HidBootProtocol, HidKeyboardDevice, HidMouseDevice, KeyboardBootReport, MouseBootReport,
    boot_protocol_for_interface,
};
use crate::drivers::usb::xhci::context::{
    DeviceContextBuffer, InputContext, InputContextBuffer, address_input_context_bytes,
    device_context_bytes, full_input_context_bytes, speed as ctx_speed,
};
use crate::drivers::usb::xhci::registers::{RegisterSpace, capability, operational};
use crate::drivers::usb::xhci::ring::{DmaTrbRing, EventRing};
use crate::drivers::usb::xhci::trb::{Trb, TrbType};
use crate::interrupt::{
    DeferredInterruptCompletion, InterruptClaim, InterruptId, InterruptManager,
};
use crate::mem::address::PhysAddr;
use crate::mem::page::ContiguousPages;
#[cfg(feature = "network")]
use crate::network::profile as net_profile;
use crate::object::capability::{ControlOps, MemoryMappingInfo, MemoryMappingOps, Selectable};
use crate::sync::diagnostic::{DiagnosticCounter, ReportInterval};
use crate::sync::{IrqSpinLock, Mutex, Once};
use crate::timer::get_time_ns;
use crate::vm;
use crate::{print, println};
use alloc::boxed::Box;
use alloc::collections::VecDeque;
use alloc::string::{String, ToString};
use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;
use core::any::Any;
use core::mem::size_of;
use core::ptr::{read_unaligned, read_volatile, write_volatile};
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering, fence};

const COMMAND_RING_TRBS: usize = 256;
const EVENT_RING_TRBS: usize = 256;
const COMMAND_COMPLETION_SUCCESS: u8 = 1;
const TRANSFER_EVENT_DATA_BUFFER_ERROR: u8 = 2;
const TRANSFER_EVENT_BABBLE_DETECTED_ERROR: u8 = 3;
const TRANSFER_EVENT_USB_TRANSACTION_ERROR: u8 = 4;
const TRANSFER_EVENT_TRB_ERROR: u8 = 5;
const TRANSFER_EVENT_STALL_ERROR: u8 = 6;
const TRANSFER_EVENT_SHORT_PACKET: u8 = 13;
const EP0_RECOVERY_FAILED: &str = "xHCI EP0 recovery failed";
const TRANSFER_ENDPOINT_RECOVERY_FAILED: &str = "xHCI transfer endpoint recovery failed";
const USBSTS_EVENT_INTERRUPT: u32 = 1 << 3;
const USBSTS_HOST_SYSTEM_ERROR: u32 = 1 << 2;
const USBSTS_PORT_CHANGE_DETECT: u32 = 1 << 4;
const USBSTS_WRITE_1_TO_CLEAR: u32 =
    USBSTS_HOST_SYSTEM_ERROR | USBSTS_EVENT_INTERRUPT | USBSTS_PORT_CHANGE_DETECT;
const IMAN_INTERRUPT_PENDING: u32 = 1 << 0;
const IMAN_INTERRUPT_ENABLE: u32 = 1 << 1;
const ERDP_EVENT_HANDLER_BUSY: u64 = 1 << 3;
const USB_REQ_GET_DESCRIPTOR: u8 = 0x06;
const USB_REQ_GET_STATUS: u8 = 0x00;
const USB_REQ_CLEAR_FEATURE: u8 = 0x01;
const USB_REQ_SET_FEATURE: u8 = 0x03;
const USB_REQ_SET_CONFIGURATION: u8 = 0x09;
const USB_REQ_SET_INTERFACE: u8 = 0x0b;
const USB_REQ_SET_PROTOCOL: u8 = 0x0b;
const USB_CDC_GET_NTB_PARAMETERS: u8 = 0x80;
const USB_CDC_GET_NET_ADDRESS: u8 = 0x81;
const USB_CDC_SET_NTB_FORMAT: u8 = 0x84;
const USB_CDC_SET_NTB_INPUT_SIZE: u8 = 0x86;
const USB_CDC_SET_MAX_DATAGRAM_SIZE: u8 = 0x88;
const USB_CDC_SET_CRC_MODE: u8 = 0x8a;
const USB_CDC_SET_ETHERNET_PACKET_FILTER: u8 = 0x43;
const USB_REQ_BULK_ONLY_MASS_STORAGE_RESET: u8 = 0xff;
const USB_FEATURE_ENDPOINT_HALT: u16 = 0;
const USB_DT_DEVICE: u8 = 1;
const USB_DT_CONFIGURATION: u8 = 2;
const USB_DT_INTERFACE: u8 = 4;
const USB_DT_ENDPOINT: u8 = 5;
const USB_DT_STRING: u8 = 3;
const USB_DT_HUB: u8 = 0x29;
const USB_DT_SS_HUB: u8 = 0x2a;
const USB_DT_SS_HUB_SIZE: usize = 12;
const USB_CLASS_HUB: u8 = 0x09;
const USB_HUB_PROTOCOL_SUPERSPEED: u8 = 3;
const USB_CLASS_MASS_STORAGE: u8 = 0x08;
const USB_MSC_SUBCLASS_SCSI: u8 = 0x06;
const USB_MSC_PROTOCOL_BULK_ONLY: u8 = 0x50;
const USB_ENDPOINT_XFER_INT: u8 = 3;
const USB_ENDPOINT_XFER_BULK: u8 = 2;
const USB_CDC_NCM_NCAP_MAX_DATAGRAM_SIZE: u8 = 1 << 3;
const USB_CDC_NCM_NCAP_CRC_MODE: u8 = 1 << 4;
const USB_CDC_NCM_NCAP_NET_ADDRESS: u8 = 1 << 1;
const USB_CDC_NCM_NCAP_ETH_FILTER: u8 = 1 << 0;
const USB_CDC_NCM_NCAP_NTB_INPUT_SIZE: u8 = 1 << 5;
const USB_CDC_NCM_MAX_RX_DATAGRAMS: u16 = 64;
const USB_CDC_NCM_NTB32_SUPPORTED: u16 = 1 << 1;
const USB_CDC_NCM_NTB16_FORMAT: u16 = 0;
const USB_CDC_NCM_CRC_NOT_APPENDED: u16 = 0;
const EP0_DCI: u8 = 1;
const HCC_PARAMS1_AC64: u32 = 1 << 0;
const HCC_PARAMS1_CONTEXT_SIZE_64: u32 = 1 << 2;
const USB_BULK_MAX_TRANSFER: usize = 64 * 1024;
const XHCI_COMMAND_TIMEOUT_US: u64 = 5_000_000;
const XHCI_TRANSFER_TIMEOUT_US: u64 = 5_000_000;
const XHCI_COMPLETION_SPIN_US: u64 = 100;
const XHCI_COMPLETION_SLEEP_US: u64 = 1_000;
const USB_SET_ADDRESS_SETTLE_US: u64 = 10_000;
const XHCI_PENDING_EVENT_WORK_BUDGET: usize = 64;
const XHCI_CDC_NCM_TX_QUEUE_LIMIT: usize = 256;
const XHCI_CDC_NCM_TX_WORK_BUDGET: usize = 32;
const XHCI_CDC_NCM_RX_TRANSFER_DEPTH: usize = 8;
const XHCI_CDC_NCM_TX_TRANSFER_DEPTH: usize = 8;
const INTERRUPT_REPORT_REJECTION_DETAIL_LIMIT: u32 = 4;
const INTERRUPT_REPORT_REJECTION_SUMMARY_INTERVAL: u32 = 256;
const XHCI_VERBOSE_TRACE: bool = false;
const XHCI_TRACE_BUFFER_POISON_LEN: usize = 512;
const USB_STORAGE_CBW_SIGNATURE: u32 = 0x4342_5355;
const USB_STORAGE_CSW_SIGNATURE: u32 = 0x5342_5355;

const fn iman_write_value(interrupt_enabled: bool, clear_pending: bool) -> u32 {
    (if interrupt_enabled {
        IMAN_INTERRUPT_ENABLE
    } else {
        0
    }) | (if clear_pending {
        IMAN_INTERRUPT_PENDING
    } else {
        0
    })
}
const USB_STORAGE_CBW_LEN: usize = 31;
const USB_STORAGE_CSW_LEN: usize = 13;
const USB_STORAGE_RECOVERY_DELAY_US: u64 = 6_000_000;
const SCSI_TEST_UNIT_READY: u8 = 0x00;
const SCSI_REQUEST_SENSE: u8 = 0x03;
const SCSI_INQUIRY: u8 = 0x12;
const SCSI_READ_CAPACITY_10: u8 = 0x25;
const SCSI_READ_10: u8 = 0x28;
const SCSI_WRITE_10: u8 = 0x2a;
const PORTSC_CCS: u32 = 1 << 0;
const PORTSC_PED: u32 = 1 << 1;
const PORTSC_PR: u32 = 1 << 4;
const PORTSC_PLS_SHIFT: u32 = 5;
const PORTSC_PLS_MASK: u32 = 0xf << PORTSC_PLS_SHIFT;
const PORTSC_PP: u32 = 1 << 9;
const PORTSC_SPEED_SHIFT: u32 = 10;
const PORTSC_SPEED_MASK: u32 = 0xf << PORTSC_SPEED_SHIFT;
const PORTSC_CSC: u32 = 1 << 17;
const PORTSC_PEC: u32 = 1 << 18;
const PORTSC_WRC: u32 = 1 << 19;
const PORTSC_OCC: u32 = 1 << 20;
const PORTSC_PRC: u32 = 1 << 21;
const PORTSC_PLC: u32 = 1 << 22;
const PORTSC_CEC: u32 = 1 << 23;
const PORTSC_CAS: u32 = 1 << 24;
const PORTSC_CHANGE_BITS: u32 =
    PORTSC_CSC | PORTSC_PEC | PORTSC_WRC | PORTSC_OCC | PORTSC_PRC | PORTSC_PLC | PORTSC_CEC;
const PORTSC_WRITE_PRESERVE_BITS: u32 = PORTSC_PP;
const PORT_RESET_TIMEOUT_US: u64 = 500_000;
const PORT_RESET_RECOVERY_US: u64 = 10_000;
const USB_HUB_POWER_RECOVERY_US: u64 = 20_000;
const USB_HUB_PORT_RESET_TIMEOUT_US: u64 = 500_000;
const USB_HUB_REQ_SET_DEPTH: u8 = 12;
const USB_HUB_FEATURE_PORT_RESET: u16 = 4;
const USB_HUB_FEATURE_PORT_POWER: u16 = 8;
const USB_HUB_FEATURE_C_PORT_CONNECTION: u16 = 16;
const USB_HUB_FEATURE_C_PORT_ENABLE: u16 = 17;
const USB_HUB_FEATURE_C_PORT_RESET: u16 = 20;
const USB_HUB_FEATURE_C_PORT_LINK_STATE: u16 = 25;
const USB_HUB_FEATURE_C_BH_PORT_RESET: u16 = 29;
const USB_HUB_PORT_CONNECTION: u16 = 1 << 0;
const USB_HUB_PORT_ENABLE: u16 = 1 << 1;
const USB_HUB_PORT_LOW_SPEED: u16 = 1 << 9;
const USB_HUB_PORT_HIGH_SPEED: u16 = 1 << 10;
const USB_HUB_PORT_CHANGE_CONNECTION: u16 = 1 << 0;
const USB_HUB_PORT_CHANGE_ENABLE: u16 = 1 << 1;
const USB_HUB_PORT_CHANGE_RESET: u16 = 1 << 4;
const USB_HUB_PORT_CHANGE_BH_RESET: u16 = 1 << 5;
const USB_HUB_PORT_CHANGE_LINK_STATE: u16 = 1 << 6;
const USB_HUB_ROUTE_DEPTH_MAX: u8 = 5;

fn completion_wait_duration_us(
    started_us: u64,
    now_us: u64,
    deadline_us: Option<u64>,
    may_sleep: bool,
) -> Option<u64> {
    if !may_sleep || now_us.saturating_sub(started_us) < XHCI_COMPLETION_SPIN_US {
        return None;
    }
    let remaining_us = deadline_us.map_or(XHCI_COMPLETION_SLEEP_US, |deadline| {
        deadline.saturating_sub(now_us)
    });
    let duration_us = remaining_us.min(XHCI_COMPLETION_SLEEP_US);
    (duration_us != 0).then_some(duration_us)
}

/// Poll briefly for the common fast completion, then let other tasks run.
///
/// Call only after dropping ring/registry guards. The context checks retain
/// polling during early boot and when a caller cannot enter the scheduler.
/// The completion remains in the event ring/pending queue while asleep, so
/// this timed poll cannot lose an IRQ arriving between the check and sleep.
fn relax_completion_wait(started_us: u64, deadline_us: Option<u64>) {
    let now_us = crate::time::current_time();
    let may_sleep = crate::sync::preemptible() && crate::interrupt::are_interrupts_enabled();
    if let Some(duration_us) =
        completion_wait_duration_us(started_us, now_us, deadline_us, may_sleep)
        && let Some(task) = crate::task::mytask()
        && !crate::sched::scheduler::current_task_is_idle(crate::arch::get_cpu().get_cpuid())
        && task.get_state() == crate::task::TaskState::Running
    {
        task.sleep_with_precision(
            task.get_trapframe(),
            duration_us * 1_000,
            crate::timer::TimerPrecision::Exact,
        );
        return;
    }
    core::hint::spin_loop();
}

fn cooperative_delay_us(duration_us: u64) {
    let started_us = crate::time::current_time();
    let deadline_us = started_us.saturating_add(duration_us);
    while crate::time::current_time() < deadline_us {
        relax_completion_wait(started_us, Some(deadline_us));
    }
}

struct RingDiagnosticSnapshot {
    physical_address: u64,
    dma_address: u64,
    capacity: usize,
    producer: usize,
    cycle: bool,
    trbs: [Option<(usize, Trb)>; 8],
}

impl RingDiagnosticSnapshot {
    fn capture(ring: &DmaTrbRing) -> Self {
        let capacity = ring.capacity();
        let producer = ring.current_producer_index();
        let mut trbs = [None; 8];
        for (index, entry) in trbs.iter_mut().take(capacity.min(4)).enumerate() {
            *entry = ring.peek(index).map(|trb| (index, trb));
        }
        for (entry, index) in trbs[4..]
            .iter_mut()
            .zip(producer.saturating_sub(4)..producer)
        {
            if index >= 4 && index < capacity {
                *entry = ring.peek(index).map(|trb| (index, trb));
            }
        }
        Self {
            physical_address: ring.physical_address(),
            dma_address: ring.dma_address(),
            capacity,
            producer,
            cycle: ring.cycle_state(),
            trbs,
        }
    }

    fn log_trbs(&self, label: &str) {
        for &(index, trb) in self.trbs.iter().flatten() {
            XhciController::log_trb(label, index, trb);
        }
    }
}

#[inline]
fn read_mmio64_lo_hi(addr: usize) -> u64 {
    // SAFETY: All callers pass a mapped xHCI 64-bit MMIO register address.
    // xHCI address registers support dword access and are read low dword first.
    unsafe {
        let low = read_volatile(addr as *const u32);
        let high = read_volatile((addr + 4) as *const u32);
        ((high as u64) << 32) | low as u64
    }
}

fn scsi_rw10_command(opcode: u8, lba: usize, blocks: usize) -> Result<[u8; 10], &'static str> {
    if lba > u32::MAX as usize {
        return Err("USB storage LBA exceeds SCSI(10) range");
    }
    if blocks == 0 || blocks > u16::MAX as usize {
        return Err("USB storage invalid SCSI(10) block count");
    }

    let lba_be = (lba as u32).to_be_bytes();
    let blocks_be = (blocks as u16).to_be_bytes();
    Ok([
        opcode,
        0,
        lba_be[0],
        lba_be[1],
        lba_be[2],
        lba_be[3],
        0,
        blocks_be[0],
        blocks_be[1],
        0,
    ])
}

#[inline]
fn write_mmio64_lo_hi(addr: usize, value: u64) {
    // SAFETY: All callers pass a mapped xHCI 64-bit MMIO register address.
    // xHCI address registers are written low dword first, then high dword.
    unsafe {
        write_volatile(addr as *mut u32, value as u32);
        write_volatile((addr + 4) as *mut u32, (value >> 32) as u32);
    }
}

fn sync_pages_for_device(pages: &ContiguousPages) {
    crate::arch::clean_dcache_to_poc_range(
        pages.as_vaddr(),
        pages.len() * crate::environment::PAGE_SIZE,
    );
}

fn sync_pages_before_device_write(pages: &ContiguousPages) {
    crate::arch::clean_invalidate_dcache_to_poc_range(
        pages.as_vaddr(),
        pages.len() * crate::environment::PAGE_SIZE,
    );
}

fn sync_pages_after_device_write(pages: &ContiguousPages) {
    crate::arch::invalidate_dcache_to_poc_range(
        pages.as_vaddr(),
        pages.len() * crate::environment::PAGE_SIZE,
    );
}

fn dma_rw_flags() -> IommuMapFlags {
    IommuMapFlags::READ | IommuMapFlags::WRITE | IommuMapFlags::COHERENT
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PortStatus {
    connected: bool,
    enabled: bool,
    resetting: bool,
    link_state: u32,
    powered: bool,
    speed_raw: u32,
    change_bits: u32,
    config_error: bool,
}

impl PortStatus {
    const fn from_portsc(portsc: u32) -> Self {
        Self {
            connected: (portsc & PORTSC_CCS) != 0,
            enabled: (portsc & PORTSC_PED) != 0,
            resetting: (portsc & PORTSC_PR) != 0,
            link_state: (portsc & PORTSC_PLS_MASK) >> PORTSC_PLS_SHIFT,
            powered: (portsc & PORTSC_PP) != 0,
            speed_raw: (portsc & PORTSC_SPEED_MASK) >> PORTSC_SPEED_SHIFT,
            change_bits: portsc & PORTSC_CHANGE_BITS,
            config_error: (portsc & PORTSC_CAS) != 0,
        }
    }

    const fn speed(self) -> UsbSpeed {
        match self.speed_raw {
            1 => UsbSpeed::Full,
            2 => UsbSpeed::Low,
            3 => UsbSpeed::High,
            4 => UsbSpeed::Super,
            _ => UsbSpeed::Full,
        }
    }
}

#[derive(Clone, Copy)]
struct BootInterfaceConfig {
    protocol: HidBootProtocol,
    configuration_value: u8,
    interface_number: u8,
    endpoint_address: u8,
    max_packet_size: u16,
    interval: u8,
}

#[derive(Clone, Copy)]
struct MassStorageInterfaceConfig {
    configuration_value: u8,
    interface_number: u8,
    bulk_in_endpoint: u8,
    bulk_in_max_packet_size: u16,
    bulk_out_endpoint: u8,
    bulk_out_max_packet_size: u16,
}

#[derive(Clone, Copy)]
struct HubInterfaceConfig {
    configuration_value: u8,
    interface_number: u8,
    alternate_setting: u8,
    protocol: u8,
    endpoint_address: u8,
    max_packet_size: u16,
    interval: u8,
}

#[derive(Clone, Copy)]
struct HubPortStatus {
    status: u16,
    change: u16,
}

struct BulkEndpointRuntime {
    endpoint_address: u8,
    dci: u8,
    max_packet_size: u16,
    ring: DmaTrbRing,
}

struct MassStorageRuntime {
    input_context: ContiguousPages,
    bulk_in: BulkEndpointRuntime,
    bulk_out: BulkEndpointRuntime,
}

#[cfg(feature = "network")]
struct CdcNcmDmaBuffer {
    // Keep the DMA mapping before its backing pages so it is unmapped first.
    mapping: DmaMapping,
    pages: ContiguousPages,
}

#[cfg(feature = "network")]
struct InFlightCdcNcmRx {
    buffer: CdcNcmDmaBuffer,
    trb_dma: u64,
}

// Own the completed mapping and pages while preparing the next request outside
// the controller-wide slot registry. The device Arc pins the runtime generation.
#[cfg(feature = "network")]
struct CompletedCdcNcmRx {
    request: InFlightCdcNcmRx,
    device: Arc<CdcNcmDevice>,
    slot_id: u8,
    dci: u8,
    transfer_size: usize,
}

#[cfg(feature = "network")]
struct InFlightCdcNcmTx {
    buffer: CdcNcmDmaBuffer,
    transfer_len: usize,
    frame_len: usize,
    frame_count: usize,
    trb_dma: u64,
}

#[cfg(feature = "network")]
struct CdcNcmRuntime {
    _ring_mappings: [DmaMapping; 3],
    notification: InterruptEndpointRuntime,
    bulk_in: BulkEndpointRuntime,
    bulk_out: BulkEndpointRuntime,
    rx_available: Vec<CdcNcmDmaBuffer>,
    rx_in_flight: VecDeque<InFlightCdcNcmRx>,
    rx_transfer_size: usize,
    tx_available: Vec<CdcNcmDmaBuffer>,
    tx_transfer_size: usize,
    tx_queue: VecDeque<DevicePacket>,
    tx_preparing: usize,
    tx_in_flight: VecDeque<InFlightCdcNcmTx>,
    device: Arc<CdcNcmDevice>,
    device_id: Option<usize>,
}

struct InterruptEndpointRuntime {
    dci: u8,
    max_packet_size: u16,
    ring: DmaTrbRing,
    buffer: ContiguousPages,
    buffer_mapping: DmaMapping,
}

#[repr(C, packed)]
#[derive(Clone, Copy)]
struct HubDescriptor {
    length: u8,
    descriptor_type: u8,
    num_ports: u8,
    characteristics: u16,
    power_on_to_power_good: u8,
    controller_current: u8,
}

impl HubDescriptor {
    const fn encoded_size() -> usize {
        size_of::<Self>()
    }
}

#[derive(Clone, Copy)]
struct HubRuntime {
    route_string: u32,
    depth: u8,
    num_ports: u8,
    multi_tt: bool,
    is_superspeed: bool,
    power_good_time_us: u64,
}

impl HubPortStatus {
    const fn connected(self) -> bool {
        (self.status & USB_HUB_PORT_CONNECTION) != 0
    }

    const fn enabled(self) -> bool {
        (self.status & USB_HUB_PORT_ENABLE) != 0
    }

    const fn reset_complete_changed(self) -> bool {
        (self.change & USB_HUB_PORT_CHANGE_RESET) != 0
    }

    const fn connection_changed(self) -> bool {
        (self.change & USB_HUB_PORT_CHANGE_CONNECTION) != 0
    }

    const fn enable_changed(self) -> bool {
        (self.change & USB_HUB_PORT_CHANGE_ENABLE) != 0
    }

    const fn bh_reset_changed(self) -> bool {
        (self.change & USB_HUB_PORT_CHANGE_BH_RESET) != 0
    }

    const fn link_state_changed(self) -> bool {
        (self.change & USB_HUB_PORT_CHANGE_LINK_STATE) != 0
    }

    const fn speed(self, hub_is_superspeed: bool) -> UsbSpeed {
        if hub_is_superspeed {
            return UsbSpeed::Super;
        }

        if (self.status & USB_HUB_PORT_LOW_SPEED) != 0 {
            UsbSpeed::Low
        } else if (self.status & USB_HUB_PORT_HIGH_SPEED) != 0 {
            UsbSpeed::High
        } else {
            UsbSpeed::Full
        }
    }
}

/// PCI base class for serial bus controllers.
pub const PCI_CLASS_SERIAL_BUS: u8 = 0x0c;
/// PCI subclass for USB controllers.
pub const PCI_SUBCLASS_USB: u8 = 0x03;
/// PCI programming interface identifying xHCI.
pub const PCI_PROG_IF_XHCI: u8 = 0x30;
/// Combined PCI class code for xHCI controllers.
pub const XHCI_CLASS_CODE: u32 = ((PCI_CLASS_SERIAL_BUS as u32) << 16)
    | ((PCI_SUBCLASS_USB as u32) << 8)
    | PCI_PROG_IF_XHCI as u32;

/// Decoded PCI MMIO BAR information.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PciBar {
    /// Physical base address of the BAR
    pub base: u64,
    /// Size of the BAR region (determined by writing 0xFFFFFFFF)
    pub size: usize,
    /// True if this is a memory BAR (not I/O)
    pub is_memory: bool,
    /// True if this is a 64-bit BAR
    pub is_64bit: bool,
    /// True if the region is prefetchable
    pub prefetchable: bool,
}

/// xHCI capability registers (read-only during operation)
#[derive(Debug, Clone, Copy)]
pub struct XhciCapabilities {
    /// Capability registers length (offset to operational registers)
    pub cap_length: u8,
    /// xHCI version (BCD encoded, e.g., 0x0100 = 1.0)
    pub hci_version: u16,
    /// Structural parameters 1 (slots, intrs, ports)
    pub hcs_params1: u32,
    /// Structural parameters 2 (IST, ERST max, scratchpad)
    pub hcs_params2: u32,
    /// Structural parameters 3 (max U1/U2 exit latency)
    pub hcs_params3: u32,
    /// Capability parameters 1 (64-bit, BW negotiation, etc.)
    pub hcc_params1: u32,
    /// Doorbell array offset
    pub dboff: u32,
    /// Runtime registers offset
    pub rtsoff: u32,
}

/// xHCI operational register access
pub struct XhciOperational {
    base: usize,
}

impl XhciOperational {
    /// Create operational register accessor
    pub const fn new(base: usize) -> Self {
        Self { base }
    }

    /// Read USB Command Register
    pub fn read_usbcmd(&self) -> u32 {
        unsafe { core::ptr::read_volatile((self.base + operational::USBCMD) as *const u32) }
    }

    /// Write USB Command Register
    pub fn write_usbcmd(&self, value: u32) {
        unsafe {
            core::ptr::write_volatile((self.base + operational::USBCMD) as *mut u32, value);
        }
    }

    /// Read USB Status Register
    pub fn read_usbsts(&self) -> u32 {
        unsafe { core::ptr::read_volatile((self.base + operational::USBSTS) as *const u32) }
    }

    /// Write USB Status Register (to clear bits)
    pub fn write_usbsts(&self, value: u32) {
        unsafe {
            core::ptr::write_volatile((self.base + operational::USBSTS) as *mut u32, value);
        }
    }

    /// Read Page Size Register
    pub fn read_pagesize(&self) -> u32 {
        unsafe { core::ptr::read_volatile((self.base + operational::PAGESIZE) as *const u32) }
    }

    /// Read Device Notification Control Register
    pub fn read_dnctrl(&self) -> u32 {
        unsafe { core::ptr::read_volatile((self.base + operational::DNCTRL) as *const u32) }
    }

    /// Write Device Notification Control Register
    pub fn write_dnctrl(&self, value: u32) {
        unsafe {
            core::ptr::write_volatile((self.base + operational::DNCTRL) as *mut u32, value);
        }
    }

    /// Read Command Ring Control Register
    pub fn read_crcr(&self) -> u64 {
        read_mmio64_lo_hi(self.base + operational::CRCR)
    }

    /// Write Command Ring Control Register
    pub fn write_crcr(&self, value: u64) {
        write_mmio64_lo_hi(self.base + operational::CRCR, value);
    }

    /// Read Device Context Base Address Array Pointer Register
    pub fn read_dcbaap(&self) -> u64 {
        read_mmio64_lo_hi(self.base + operational::DCBAAP)
    }

    /// Write Device Context Base Address Array Pointer Register
    pub fn write_dcbaap(&self, value: u64) {
        write_mmio64_lo_hi(self.base + operational::DCBAAP, value);
    }

    /// Read Configure Register
    pub fn read_config(&self) -> u32 {
        unsafe { core::ptr::read_volatile((self.base + operational::CONFIG) as *const u32) }
    }

    /// Write Configure Register
    pub fn write_config(&self, value: u32) {
        unsafe {
            core::ptr::write_volatile((self.base + operational::CONFIG) as *mut u32, value);
        }
    }
}

/// xHCI controller state
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum XhciState {
    /// Controller not initialized
    Uninitialized,
    /// Controller halted
    Halted,
    /// Controller resetting
    Resetting,
    /// Controller running
    Running,
    /// Controller in error state
    Error,
}

enum HidDeviceState {
    Keyboard(HidKeyboardDevice),
    Mouse(HidMouseDevice),
}

struct UsbInterruptInRuntime {
    _input_context: ContiguousPages,
    ring: DmaTrbRing,
    buffer: Arc<ContiguousPages>,
    buffer_mapping: DmaMapping,
    dci: u8,
    endpoint_address: u8,
    max_packet_size: u16,
    trb_dma: Option<u64>,
    driver_name: &'static str,
    handler: Arc<dyn UsbInterruptInHandler>,
    rejection_diagnostics: Arc<IrqSpinLock<RejectedReportDiagnostics>>,
}

struct RetainedHidDevice {
    root_port_id: u8,
    route_string: u32,
    state: HidDeviceState,
    device_id: usize,
}

struct SlotRuntime {
    usb_device: UsbDevice,
    route_string: u32,
    route_depth: u8,
    ep0: Arc<Ep0Runtime>,
    interrupt_input_context: Option<ContiguousPages>,
    interrupt_ring: Option<DmaTrbRing>,
    interrupt_buffer: Option<ContiguousPages>,
    interrupt_buffer_mapping: Option<DmaMapping>,
    interrupt_dci: Option<u8>,
    interrupt_endpoint_address: Option<u8>,
    interrupt_max_packet_size: Option<u16>,
    interrupt_trb_dma: Option<u64>,
    storage: Option<MassStorageRuntime>,
    #[cfg(feature = "network")]
    cdc_ncm: Option<CdcNcmRuntime>,
    hid: Option<HidDeviceState>,
    hid_device_id: Option<usize>,
    usb_interrupt_in: Vec<UsbInterruptInRuntime>,
    hub: Option<HubRuntime>,
}

/// Stable EP0 resources which may outlive a short slot-registry lock scope.
///
/// Published slot entries retain one `Arc`, while synchronous control transfers
/// clone it before waiting. This keeps the transfer ring and DMA allocations
/// alive without holding an IRQ-disabling registry lock or manufacturing an
/// aliased reference into the mutable slot registry.
struct Ep0Runtime {
    slot_id: u8,
    speed: UsbSpeed,
    selected_configuration: Mutex<Option<u8>>,
    device_context: ContiguousPages,
    input_context: ContiguousPages,
    ring: DmaTrbRing,
    ep0_in_flight: AtomicBool,
    ep0_usable: AtomicBool,
    ep0_mps_negotiated: AtomicBool,
    ep0_max_packet_size: AtomicUsize,
}

struct Ep0TransferGuard<'a> {
    in_flight: &'a AtomicBool,
}

impl Drop for Ep0TransferGuard<'_> {
    fn drop(&mut self) {
        self.in_flight.store(false, Ordering::Release);
    }
}

struct ScratchpadBuffers {
    array: ContiguousPages,
    array_dma_addr: u64,
    buffers: Vec<ContiguousPages>,
}

impl ScratchpadBuffers {
    fn array_dma_addr(&self) -> u64 {
        self.array_dma_addr
    }

    fn buffer_count(&self) -> usize {
        self.buffers.len()
    }

    fn sync_for_device(&self) {
        sync_pages_for_device(&self.array);
        for buffer in &self.buffers {
            sync_pages_for_device(buffer);
        }
    }
}

/// xHCI Controller instance
pub struct XhciController {
    mmio_base: usize,
    host_id: AtomicU32,
    dma_context: DmaContext,
    regs: RegisterSpace,
    caps: XhciCapabilities,
    operational: XhciOperational,
    state: IrqSpinLock<XhciState>,
    max_slots: u8,
    max_ports: u8,
    max_intrs: u16,
    context_size: usize,
    dcbaa: IrqSpinLock<Option<ContiguousPages>>,
    scratchpads: IrqSpinLock<Option<ScratchpadBuffers>>,
    cmd_ring: IrqSpinLock<Option<DmaTrbRing>>,
    command_in_flight: AtomicBool,
    event_ring: IrqSpinLock<Option<EventRing>>,
    pending_events: IrqSpinLock<Vec<Trb>>,
    devices: IrqSpinLock<Vec<UsbDevice>>,
    slot_runtime: IrqSpinLock<Vec<SlotRuntime>>,
    retained_hid_devices: IrqSpinLock<Vec<RetainedHidDevice>>,
    interrupt_id: IrqSpinLock<Option<InterruptId>>,
    interrupt_work_pending: AtomicBool,
    port_change_pending: AtomicBool,
    deferred_interrupt_mode: AtomicBool,
    deferred_interrupt_completions: IrqSpinLock<VecDeque<DeferredInterruptCompletion>>,
    deferred_interrupt_cause_seen: AtomicBool,
    deferred_spurious_count: DiagnosticCounter,
    deferred_spurious_reports: ReportInterval,
    self_weak: Once<Weak<XhciController>>,
}

#[cfg(feature = "network")]
fn prefer_cdc_ncm_descriptor_mac<F>(
    descriptor_mac: Result<MacAddress, &'static str>,
    fallback: F,
) -> Result<MacAddress, &'static str>
where
    F: FnOnce() -> Result<MacAddress, &'static str>,
{
    match descriptor_mac {
        Ok(mac) => Ok(mac),
        Err(descriptor_error) => match fallback() {
            Ok(mac) => Ok(mac),
            Err(_) => Err(descriptor_error),
        },
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TransferTdEventDisposition {
    Unrelated,
    IntermediateShortPacket,
    Complete,
    Failed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FailedTransferEndpointState {
    Halted,
    Unknown,
}

fn failed_transfer_endpoint_state(completion_code: u8) -> FailedTransferEndpointState {
    match completion_code {
        TRANSFER_EVENT_DATA_BUFFER_ERROR
        | TRANSFER_EVENT_BABBLE_DETECTED_ERROR
        | TRANSFER_EVENT_USB_TRANSACTION_ERROR
        | TRANSFER_EVENT_TRB_ERROR
        | TRANSFER_EVENT_STALL_ERROR => FailedTransferEndpointState::Halted,
        _ => FailedTransferEndpointState::Unknown,
    }
}

#[derive(Debug, Clone, Copy)]
struct TransferTdCompletion {
    event: Trb,
    short_packet_event: Option<Trb>,
}

impl TransferTdCompletion {
    fn remaining_length(self) -> usize {
        self.short_packet_event
            .unwrap_or(self.event)
            .transfer_length() as usize
    }
}

fn transfer_event_trb_dma(event: Trb) -> u64 {
    event.trb_pointer() & !(size_of::<Trb>() as u64 - 1)
}

fn command_completion_matches(event: Trb, command_trb_dma: u64) -> bool {
    event.trb_type() == TrbType::CommandCompletionEvent as u8
        && transfer_event_trb_dma(event) == command_trb_dma
}

fn transfer_ring_dequeue_pointer(dma_addr: u64, producer_index: usize, cycle: bool) -> u64 {
    (dma_addr + (producer_index * size_of::<Trb>()) as u64) as u64 | u64::from(cycle)
}

fn configuration_request_needed(
    selected_configuration: Option<u8>,
    requested_configuration: u8,
) -> Result<bool, &'static str> {
    match selected_configuration {
        None => Ok(true),
        Some(selected) if selected == requested_configuration => Ok(false),
        Some(_) => Err("USB slot is already using a different configuration"),
    }
}

fn context_entries_after_endpoint_add(current: u8, added_dci: u8) -> u8 {
    current.max(added_dci)
}

fn interrupt_report_prefix(report: &[u8]) -> &[u8] {
    &report[..report.len().min(8)]
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RejectedReportLog {
    Detail,
    Suppress,
    Summary { suppressed: u32 },
}

#[derive(Default)]
struct RejectedReportDiagnostics {
    detailed: u32,
    suppressed: u32,
}

impl RejectedReportDiagnostics {
    fn record_rejection(&mut self) -> RejectedReportLog {
        if self.detailed < INTERRUPT_REPORT_REJECTION_DETAIL_LIMIT {
            self.detailed += 1;
            return RejectedReportLog::Detail;
        }

        self.suppressed = self.suppressed.saturating_add(1);
        if self.suppressed >= INTERRUPT_REPORT_REJECTION_SUMMARY_INTERVAL {
            let suppressed = self.suppressed;
            self.suppressed = 0;
            RejectedReportLog::Summary { suppressed }
        } else {
            RejectedReportLog::Suppress
        }
    }
}

fn transfer_event_points_into_td(
    event: Trb,
    slot_id: u8,
    endpoint_id: u8,
    td_start_dma: u64,
    td_completion_dma: u64,
) -> bool {
    if event.trb_type() != TrbType::TransferEvent as u8
        || event.slot_id() != slot_id
        || event.endpoint_id() != endpoint_id
        || td_start_dma > td_completion_dma
    {
        return false;
    }

    let event_dma = transfer_event_trb_dma(event);
    event_dma >= td_start_dma
        && event_dma <= td_completion_dma
        && (event_dma - td_start_dma).is_multiple_of(size_of::<Trb>() as u64)
}

fn classify_transfer_td_event(
    event: Trb,
    slot_id: u8,
    endpoint_id: u8,
    td_start_dma: u64,
    td_completion_dma: u64,
) -> TransferTdEventDisposition {
    if !transfer_event_points_into_td(event, slot_id, endpoint_id, td_start_dma, td_completion_dma)
    {
        return TransferTdEventDisposition::Unrelated;
    }

    let is_short_packet = event.completion_code() == TRANSFER_EVENT_SHORT_PACKET
        || (event.completion_code() == COMMAND_COMPLETION_SUCCESS && event.transfer_length() != 0);
    if transfer_event_trb_dma(event) == td_completion_dma {
        if event.completion_code() == COMMAND_COMPLETION_SUCCESS || is_short_packet {
            TransferTdEventDisposition::Complete
        } else {
            TransferTdEventDisposition::Failed
        }
    } else if is_short_packet {
        TransferTdEventDisposition::IntermediateShortPacket
    } else {
        TransferTdEventDisposition::Failed
    }
}

impl XhciController {
    /// Create a new xHCI controller instance
    ///
    /// # Arguments
    ///
    /// * `mmio_base` - Virtual address of the MMIO region
    ///
    /// # Returns
    ///
    /// A new XhciController instance or an error string
    pub fn new(mmio_base: usize) -> Result<Self, &'static str> {
        Self::new_with_dma_context(mmio_base, DmaContext::direct())
    }

    /// Create a new xHCI controller instance with an explicit DMA context.
    ///
    /// # Arguments
    ///
    /// * `mmio_base` - Virtual address of the MMIO region.
    /// * `dma_context` - DMA mapping context for the xHCI requester.
    ///
    /// # Returns
    ///
    /// A new XhciController instance or an error string.
    pub fn new_with_dma_context(
        mmio_base: usize,
        dma_context: DmaContext,
    ) -> Result<Self, &'static str> {
        // Read capability registers
        let caps = Self::read_capabilities(mmio_base)?;

        println!("[xHCI] Controller found:");
        println!(
            "  Version: {:x}.{:02x}",
            (caps.hci_version >> 8) & 0xFF,
            caps.hci_version & 0xFF
        );
        println!(
            "  Slots: {}, Ports: {}, Interrupters: {}",
            caps.hcs_params1 & 0xFF,
            (caps.hcs_params1 >> 24) & 0xFF,
            (caps.hcs_params1 >> 8) & 0x3FF
        );
        println!(
            "  HCCPARAMS1={:#x} AC64={} CSZ64={}",
            caps.hcc_params1,
            (caps.hcc_params1 & HCC_PARAMS1_AC64) != 0,
            (caps.hcc_params1 & HCC_PARAMS1_CONTEXT_SIZE_64) != 0
        );
        println!("  HCSPARAMS2={:#x}", caps.hcs_params2);

        let regs = RegisterSpace::new(mmio_base, caps.cap_length, caps.rtsoff, caps.dboff);

        let operational = XhciOperational::new(regs.operational_base);

        let max_slots = (caps.hcs_params1 & 0xFF) as u8;
        let max_ports = ((caps.hcs_params1 >> 24) & 0xFF) as u8;
        let max_intrs = ((caps.hcs_params1 >> 8) & 0x3FF) as u16;
        let context_size = if (caps.hcc_params1 & HCC_PARAMS1_CONTEXT_SIZE_64) != 0 {
            64
        } else {
            32
        };

        Ok(Self {
            mmio_base,
            host_id: AtomicU32::new(0),
            dma_context,
            regs,
            caps,
            operational,
            state: IrqSpinLock::new(XhciState::Uninitialized),
            max_slots,
            max_ports,
            max_intrs,
            context_size,
            dcbaa: IrqSpinLock::new(None),
            scratchpads: IrqSpinLock::new(None),
            cmd_ring: IrqSpinLock::new(None),
            command_in_flight: AtomicBool::new(false),
            event_ring: IrqSpinLock::new(None),
            pending_events: IrqSpinLock::new(Vec::new()),
            devices: IrqSpinLock::new(Vec::new()),
            slot_runtime: IrqSpinLock::new(Vec::new()),
            retained_hid_devices: IrqSpinLock::new(Vec::new()),
            interrupt_id: IrqSpinLock::new(None),
            interrupt_work_pending: AtomicBool::new(false),
            port_change_pending: AtomicBool::new(false),
            deferred_interrupt_mode: AtomicBool::new(false),
            // A deferred xHCI line remains controller-masked until its token
            // completes, so one slot is normally sufficient. Reserve for the
            // maximum possible cross-CPU delivery burst so the IRQ callback
            // never reallocates while queuing a completion after controller
            // EOI.
            deferred_interrupt_completions: IrqSpinLock::new(VecDeque::with_capacity(
                crate::environment::MAX_NUM_CPUS,
            )),
            deferred_interrupt_cause_seen: AtomicBool::new(false),
            deferred_spurious_count: DiagnosticCounter::new(),
            deferred_spurious_reports: ReportInterval::new(),
            self_weak: Once::new(),
        })
    }

    /// Read capability registers from MMIO base
    fn read_capabilities(mmio_base: usize) -> Result<XhciCapabilities, &'static str> {
        unsafe {
            let cap_length =
                core::ptr::read_volatile((mmio_base + capability::CAPLENGTH) as *const u8);
            let hci_version =
                core::ptr::read_volatile((mmio_base + capability::HCIVERSION) as *const u16);
            let hcs_params1 =
                core::ptr::read_volatile((mmio_base + capability::HCSPARAMS1) as *const u32);
            let hcs_params2 =
                core::ptr::read_volatile((mmio_base + capability::HCSPARAMS2) as *const u32);
            let hcs_params3 =
                core::ptr::read_volatile((mmio_base + capability::HCSPARAMS3) as *const u32);
            let hcc_params1 =
                core::ptr::read_volatile((mmio_base + capability::HCCPARAMS1) as *const u32);
            let dboff = core::ptr::read_volatile((mmio_base + capability::DBOFF) as *const u32);
            let rtsoff = core::ptr::read_volatile((mmio_base + capability::RTSOFF) as *const u32);

            Ok(XhciCapabilities {
                cap_length,
                hci_version,
                hcs_params1,
                hcs_params2,
                hcs_params3,
                hcc_params1,
                dboff,
                rtsoff,
            })
        }
    }

    /// Initialize the xHCI controller
    ///
    /// This performs the following steps:
    /// 1. Halt the controller
    /// 2. Reset the controller
    /// 3. Wait for reset to complete
    /// 4. Configure max device slots
    pub fn init(&self) -> Result<(), &'static str> {
        self.init_with_imod_interval(None)
    }

    fn init_with_imod_interval(&self, imod_interval: Option<u16>) -> Result<(), &'static str> {
        println!("[xHCI] Initializing controller...");
        println!(
            "[xHCI] DMA context: iommu={} additional_iommus={} mapping_granule={}",
            self.dma_context.iommu.is_some(),
            self.dma_context.additional_iommus.len(),
            self.dma_alignment()
        );

        // Step 1: Halt the controller
        self.halt()?;

        // Step 2: Reset the controller
        self.reset()?;

        // Step 3: Configure max device slots
        let config = self.operational.read_config();
        let max_slots_en = self.max_slots.min(255) as u32;
        self.operational
            .write_config((config & !0xFF) | max_slots_en);
        println!(
            "[xHCI] PAGESIZE={:#x} scratchpads={}",
            self.operational.read_pagesize(),
            self.scratchpad_buffer_count()
        );

        self.setup_dcbaa()?;
        self.setup_command_ring()?;
        self.setup_event_ring(imod_interval)?;

        println!("[xHCI] Configured for {} device slots", max_slots_en);

        *self.state.lock() = XhciState::Halted;
        println!("[xHCI] Controller initialized successfully");

        Ok(())
    }

    /// Halt the xHCI controller
    pub fn halt(&self) -> Result<(), &'static str> {
        let usbcmd = self.operational.read_usbcmd();
        self.operational.write_usbcmd(usbcmd & !0x1);

        let deadline = crate::time::current_time() + 500_000;
        while crate::time::current_time() < deadline {
            let usbsts = self.operational.read_usbsts();
            if (usbsts & 0x1) != 0 {
                println!("[xHCI] Controller halted");
                return Ok(());
            }
            core::hint::spin_loop();
        }
        Err("Timeout waiting for xHCI halt")
    }

    /// Reset the xHCI controller
    pub fn reset(&self) -> Result<(), &'static str> {
        let usbcmd = self.operational.read_usbcmd();
        let usbsts = self.operational.read_usbsts();
        println!(
            "[xHCI] Before reset: USBCMD={:#x} USBSTS={:#x}",
            usbcmd, usbsts
        );
        self.operational.write_usbcmd(usbcmd | 0x2);

        let deadline = crate::time::current_time() + 500_000;
        let mut hcrst_cleared = false;
        while crate::time::current_time() < deadline {
            let usbcmd = self.operational.read_usbcmd();
            if (usbcmd & 0x2) == 0 {
                hcrst_cleared = true;
                break;
            }
            core::hint::spin_loop();
        }

        if !hcrst_cleared {
            let usbcmd = self.operational.read_usbcmd();
            let usbsts = self.operational.read_usbsts();
            println!(
                "[xHCI] Reset timeout: USBCMD={:#x} USBSTS={:#x}",
                usbcmd, usbsts
            );
            return Err("Timeout waiting for xHCI reset");
        }

        let deadline = crate::time::current_time() + 500_000;
        while crate::time::current_time() < deadline {
            let usbsts = self.operational.read_usbsts();
            if (usbsts & (1 << 11)) == 0 {
                println!("[xHCI] Controller reset complete");
                return Ok(());
            }
            core::hint::spin_loop();
        }
        Err("Timeout waiting for xHCI ready after reset")
    }

    fn scratchpad_buffer_count(&self) -> usize {
        let low = (self.caps.hcs_params2 >> 21) & 0x1f;
        let high = (self.caps.hcs_params2 >> 27) & 0x1f;
        ((high << 5) | low) as usize
    }

    fn dma_map_phys(
        &self,
        paddr: u64,
        len: usize,
        flags: IommuMapFlags,
    ) -> Result<u64, &'static str> {
        let dma_addr = self
            .dma_context
            .map_phys(PhysAddr::new(paddr), len, flags)
            .map_err(|_| "xHCI: failed to map DMA buffer")?;
        Ok(dma_addr.as_u64())
    }

    fn dma_map_pages(
        &self,
        pages: &ContiguousPages,
        flags: IommuMapFlags,
    ) -> Result<u64, &'static str> {
        self.dma_map_phys(
            pages.as_paddr(),
            pages.len() * crate::environment::PAGE_SIZE,
            flags,
        )
    }

    fn dma_map_owned_pages(
        &self,
        pages: &ContiguousPages,
        flags: IommuMapFlags,
    ) -> Result<DmaMapping, &'static str> {
        let len = pages.len() * crate::environment::PAGE_SIZE;
        self.dma_context
            .map_phys_owned(PhysAddr::new(pages.as_paddr()), len, flags)
            .map_err(|_| "xHCI: failed to map DMA buffer")
    }

    fn dma_map_owned_phys(
        &self,
        paddr: u64,
        len: usize,
        flags: IommuMapFlags,
    ) -> Result<DmaMapping, &'static str> {
        self.dma_context
            .map_phys_owned(PhysAddr::new(paddr), len, flags)
            .map_err(|_| "xHCI: failed to map DMA buffer")
    }

    fn dma_alignment(&self) -> usize {
        self.dma_context
            .mapping_granule()
            .max(crate::environment::PAGE_SIZE)
    }

    fn dma_page_count(&self, pages: usize) -> usize {
        let granule_pages = self
            .dma_alignment()
            .div_ceil(crate::environment::PAGE_SIZE)
            .max(1);
        pages.next_multiple_of(granule_pages)
    }

    fn dma_alloc_pages(&self, pages: usize) -> Option<ContiguousPages> {
        let pages = self.dma_page_count(pages);
        ContiguousPages::new_aligned(pages, self.dma_alignment())
    }

    /// Start the xHCI controller
    pub fn start(&self) -> Result<(), &'static str> {
        let stale_status = self.operational.read_usbsts() & USBSTS_WRITE_1_TO_CLEAR;
        if stale_status != 0 {
            println!("[xHCI] Clearing stale USBSTS bits {:#x}", stale_status);
            self.operational.write_usbsts(stale_status);
        }

        let usbcmd = self.operational.read_usbcmd();
        // Set Run/Stop bit (bit 0)
        self.operational.write_usbcmd(usbcmd | 0x1);
        println!(
            "[xHCI] Start command issued: USBCMD={:#x} USBSTS={:#x} CRCR={:#x}",
            self.operational.read_usbcmd(),
            self.operational.read_usbsts(),
            self.operational.read_crcr()
        );

        let deadline = crate::time::current_time() + 500_000;
        while crate::time::current_time() < deadline {
            let usbsts = self.operational.read_usbsts();
            if (usbsts & 0x1) == 0 {
                *self.state.lock() = XhciState::Running;
                println!(
                    "[xHCI] Controller started: USBCMD={:#x} USBSTS={:#x} CRCR={:#x}",
                    self.operational.read_usbcmd(),
                    self.operational.read_usbsts(),
                    self.operational.read_crcr()
                );
                return Ok(());
            }
            core::hint::spin_loop();
        }

        let usbcmd = self.operational.read_usbcmd();
        let usbsts = self.operational.read_usbsts();
        println!(
            "[xHCI] Start timeout: USBCMD={:#x} USBSTS={:#x}",
            usbcmd, usbsts
        );
        Err("Timeout waiting for xHCI start")
    }

    fn setup_scratchpads(&self, count: usize) -> Result<ScratchpadBuffers, &'static str> {
        let array_pages = (count * size_of::<u64>()).div_ceil(crate::environment::PAGE_SIZE);
        let array = self
            .dma_alloc_pages(array_pages)
            .ok_or("Failed to allocate scratchpad array")?;
        let mut buffers = Vec::new();

        unsafe {
            core::ptr::write_bytes(
                array.as_vaddr() as *mut u8,
                0,
                array_pages * crate::environment::PAGE_SIZE,
            );
        }

        for index in 0..count {
            let buffer = self
                .dma_alloc_pages(1)
                .ok_or("Failed to allocate scratchpad buffer")?;
            let buffer_dma_addr = self.dma_map_pages(&buffer, dma_rw_flags())?;
            unsafe {
                let entry = (array.as_vaddr() as *mut u64).add(index);
                write_volatile(entry, buffer_dma_addr as u64);
            }
            buffers.push(buffer);
        }

        let array_dma_addr =
            self.dma_map_pages(&array, IommuMapFlags::READ | IommuMapFlags::COHERENT)?;
        let scratchpads = ScratchpadBuffers {
            array,
            array_dma_addr,
            buffers,
        };
        scratchpads.sync_for_device();
        println!(
            "[xHCI] Scratchpads: count={} array_paddr={:#x} array_dma={:#x} buffer_pages={}",
            count,
            scratchpads.array.as_paddr(),
            scratchpads.array_dma_addr(),
            scratchpads.buffer_count()
        );

        Ok(scratchpads)
    }

    fn setup_dcbaa(&self) -> Result<(), &'static str> {
        let entries = self.max_slots as usize + 1;
        let dcbaa_pages = (entries * size_of::<u64>()).div_ceil(crate::environment::PAGE_SIZE);
        let dcbaa = self
            .dma_alloc_pages(dcbaa_pages)
            .ok_or("Failed to allocate DCBAA")?;
        println!("[xHCI] DCBAA paddr={:#x}", dcbaa.as_paddr());
        unsafe {
            core::ptr::write_bytes(
                dcbaa.as_vaddr() as *mut u8,
                0,
                dcbaa_pages * crate::environment::PAGE_SIZE,
            );
        }

        let scratchpads = match self.scratchpad_buffer_count() {
            0 => None,
            count => {
                let scratchpads = self.setup_scratchpads(count)?;
                unsafe {
                    let entries = dcbaa.as_vaddr() as *mut u64;
                    write_volatile(entries, scratchpads.array_dma_addr() as u64);
                }
                Some(scratchpads)
            }
        };

        sync_pages_for_device(&dcbaa);
        let dcbaa_dma_addr =
            self.dma_map_pages(&dcbaa, IommuMapFlags::READ | IommuMapFlags::COHERENT)?;
        self.operational.write_dcbaap(dcbaa_dma_addr as u64);
        println!(
            "[xHCI] DCBAA dma={:#x} DCBAAP readback={:#x}",
            dcbaa_dma_addr,
            self.operational.read_dcbaap()
        );
        *self.scratchpads.lock() = scratchpads;
        *self.dcbaa.lock() = Some(dcbaa);
        Ok(())
    }

    fn setup_command_ring(&self) -> Result<(), &'static str> {
        let ring = DmaTrbRing::new_linked_aligned(COMMAND_RING_TRBS, self.dma_alignment())
            .ok_or("Failed to allocate command ring")?;
        let ring_dma_addr = self.dma_map_phys(
            ring.physical_address(),
            ring.dma_len(),
            IommuMapFlags::READ | IommuMapFlags::COHERENT,
        )?;
        ring.set_dma_address(ring_dma_addr)?;
        ring.sync_for_device();
        println!(
            "[xHCI] Command ring paddr={:#x} dma={:#x}",
            ring.physical_address(),
            ring.dma_address()
        );
        let crcr = (ring.dma_address() as u64) | u64::from(ring.cycle_state());
        self.operational.write_crcr(crcr);
        println!(
            "[xHCI] CRCR programmed={:#x} readback={:#x}",
            crcr,
            self.operational.read_crcr()
        );
        *self.cmd_ring.lock() = Some(ring);
        Ok(())
    }

    fn setup_event_ring(&self, imod_interval: Option<u16>) -> Result<(), &'static str> {
        let ring = EventRing::new_aligned(EVENT_RING_TRBS, self.dma_alignment())
            .ok_or("Failed to allocate event ring")?;
        let ring_dma_addr =
            self.dma_map_phys(ring.physical_address(), ring.dma_len(), dma_rw_flags())?;
        let erst_dma_addr = self.dma_map_phys(
            ring.erst_physical_address(),
            ring.erst_dma_len(),
            IommuMapFlags::READ | IommuMapFlags::COHERENT,
        )?;
        ring.set_dma_addresses(ring_dma_addr, erst_dma_addr)?;
        ring.sync_for_device();
        println!(
            "[xHCI] Event ring paddr={:#x} dma={:#x} erst_paddr={:#x} erst_dma={:#x}",
            ring.physical_address(),
            ring.dma_address(),
            ring.erst_physical_address(),
            ring.erst_dma_address()
        );
        unsafe {
            write_volatile(
                (self.regs.runtime_base + registers::runtime::IR0_ERSTSZ) as *mut u32,
                ring.erst_size(),
            );
            write_mmio64_lo_hi(
                self.regs.runtime_base + registers::runtime::IR0_ERSTBA,
                ring.erst_dma_address() as u64,
            );
            write_mmio64_lo_hi(
                self.regs.runtime_base + registers::runtime::IR0_ERDP,
                ring.event_ring_dequeue_pointer() as u64 | ERDP_EVENT_HANDLER_BUSY,
            );
            if let Some(interval) = imod_interval {
                // xHCI IMODI uses 250 ns ticks; preserve the upper hardware counter.
                let imod = self.read_runtime_u32(registers::runtime::IR0_IMOD);
                write_volatile(
                    (self.regs.runtime_base + registers::runtime::IR0_IMOD) as *mut u32,
                    (imod & !0xffff) | u32::from(interval),
                );
            }
            write_volatile(
                (self.regs.runtime_base + registers::runtime::IR0_IMAN) as *mut u32,
                iman_write_value(true, true),
            );
        }
        println!(
            "[xHCI] Event ring readback: ERSTSZ={:#x} ERSTBA={:#x} ERDP={:#x} IMAN={:#x} IMOD={:#x}",
            self.read_runtime_u32(registers::runtime::IR0_ERSTSZ),
            self.read_runtime_u64(registers::runtime::IR0_ERSTBA),
            self.read_runtime_u64(registers::runtime::IR0_ERDP),
            self.read_runtime_u32(registers::runtime::IR0_IMAN),
            self.read_runtime_u32(registers::runtime::IR0_IMOD)
        );
        *self.event_ring.lock() = Some(ring);
        Ok(())
    }

    pub fn enable_interrupts(&self, interrupt_id: InterruptId) -> Result<(), &'static str> {
        *self.interrupt_id.lock() = Some(interrupt_id);

        let usbcmd = self.operational.read_usbcmd();
        self.operational.write_usbcmd(usbcmd | (1 << 2)); // INTE = bit 2

        let pending =
            self.operational.read_usbsts() & (USBSTS_EVENT_INTERRUPT | USBSTS_PORT_CHANGE_DETECT);
        let interrupter_pending =
            self.read_runtime_u32(registers::runtime::IR0_IMAN) & IMAN_INTERRUPT_PENDING != 0;
        if pending != 0 {
            self.operational.write_usbsts(pending);
        }

        unsafe {
            write_volatile(
                (self.regs.runtime_base + registers::runtime::IR0_IMAN) as *mut u32,
                iman_write_value(true, true),
            );
        }

        // Transfers are submitted during device enumeration, before the IRQ
        // source is registered. If one completed in that window, clearing the
        // sampled W1C status above must be paired with an event-ring drain;
        // otherwise no later interrupt is guaranteed to wake the worker.
        if pending != 0 || interrupter_pending {
            self.queue_interrupt_work((pending & USBSTS_PORT_CHANGE_DETECT) != 0);
        }

        Ok(())
    }

    fn ring_command_doorbell(&self) {
        fence(Ordering::SeqCst);
        unsafe {
            write_volatile(self.regs.doorbell_base as *mut u32, 0);
        }
    }

    fn read_runtime_u32(&self, offset: usize) -> u32 {
        unsafe { read_volatile((self.regs.runtime_base + offset) as *const u32) }
    }

    fn read_runtime_u64(&self, offset: usize) -> u64 {
        read_mmio64_lo_hi(self.regs.runtime_base + offset)
    }

    fn write_event_ring_dequeue_pointer(&self, event_ring: &EventRing) {
        write_mmio64_lo_hi(
            self.regs.runtime_base + registers::runtime::IR0_ERDP,
            event_ring.event_ring_dequeue_pointer() as u64 | ERDP_EVENT_HANDLER_BUSY,
        );
    }

    fn log_trb(label: &str, index: usize, trb: Trb) {
        println!(
            "[xHCI] {}[{}]: type={} cycle={} param={:#x} status={:#x} control={:#x}",
            label,
            index,
            trb.trb_type(),
            (trb.control & 1) != 0,
            trb.parameter,
            trb.status,
            trb.control
        );
    }

    fn log_event(label: &str, event: Trb) {
        println!(
            "[xHCI] {}: type={} slot={} ep={} code={} control={:#x} status={:#x} ptr={:#x}",
            label,
            event.trb_type(),
            event.slot_id(),
            event.endpoint_id(),
            event.completion_code(),
            event.control,
            event.status,
            event.trb_pointer()
        );
    }

    fn print_hex_bytes(bytes: &[u8]) {
        for (index, byte) in bytes.iter().enumerate() {
            if index != 0 {
                print!(" ");
            }
            print!("{:02x}", byte);
        }
    }

    fn log_buffer_prefix(label: &str, buffer: &ContiguousPages, length: usize) {
        let available = buffer.len() * crate::environment::PAGE_SIZE;
        let sample_len = core::cmp::min(
            core::cmp::min(length, available),
            XHCI_TRACE_BUFFER_POISON_LEN,
        );
        if sample_len == 0 {
            println!("[xHCI] {} len={} sample=0", label, length);
            return;
        }

        // SAFETY: The buffer comes from ContiguousPages and sample_len is capped
        // to the allocated byte length.
        let bytes =
            unsafe { core::slice::from_raw_parts(buffer.as_vaddr() as *const u8, sample_len) };
        let poison_remaining = bytes.iter().filter(|byte| **byte == 0xa5).count();
        let first_len = core::cmp::min(sample_len, 32);
        let last_len = core::cmp::min(sample_len.saturating_sub(first_len), 32);

        print!(
            "[xHCI] {} len={} sample={} a5_remaining={} first{}=",
            label, length, sample_len, poison_remaining, first_len
        );
        Self::print_hex_bytes(&bytes[..first_len]);
        if last_len != 0 {
            let last_start = sample_len - last_len;
            print!(" last{}@{:#x}=", last_len, last_start);
            Self::print_hex_bytes(&bytes[last_start..]);
        }
        if sample_len >= 512 {
            print!(" mbr_sig={:02x} {:02x}", bytes[510], bytes[511]);
        }
        print!("\n");
    }

    fn poison_buffer_prefix_for_trace(buffer: &mut ContiguousPages, length: usize) {
        if !XHCI_VERBOSE_TRACE {
            return;
        }

        let available = buffer.len() * crate::environment::PAGE_SIZE;
        let bytes_to_poison = core::cmp::min(
            core::cmp::min(length, available),
            XHCI_TRACE_BUFFER_POISON_LEN,
        );
        if bytes_to_poison == 0 {
            return;
        }

        // SAFETY: The buffer comes from ContiguousPages and bytes_to_poison is
        // capped to the allocated byte length.
        unsafe {
            core::ptr::write_bytes(buffer.as_vaddr() as *mut u8, 0xa5, bytes_to_poison);
        }
        crate::arch::clean_dcache_to_poc_range(buffer.as_vaddr(), bytes_to_poison);
    }

    fn queue_pending_event(&self, event: Trb) {
        // A queued command or transfer completion is ownership evidence for a
        // DMA operation. Silently evicting an older entry can manufacture a
        // timeout and force recovery even though hardware completed normally.
        // Limit each drain pass instead of discarding completion events.
        self.pending_events.lock().push(event);
    }

    fn take_pending_event<F>(&self, mut predicate: F) -> Option<Trb>
    where
        F: FnMut(&Trb) -> bool,
    {
        let mut pending = self.pending_events.lock();
        let index = pending.iter().position(&mut predicate)?;
        Some(pending.remove(index))
    }

    fn take_pending_command_completion(&self, command_trb_dma: u64) -> Option<Trb> {
        self.take_pending_event(|event| command_completion_matches(*event, command_trb_dma))
    }

    fn take_pending_transfer_event_for_td(
        &self,
        slot_id: u8,
        endpoint_id: u8,
        td_start_dma: u64,
        td_completion_dma: u64,
    ) -> Option<Trb> {
        self.take_pending_event(|event| {
            transfer_event_points_into_td(
                *event,
                slot_id,
                endpoint_id,
                td_start_dma,
                td_completion_dma,
            )
        })
    }

    fn drain_pending_transfer_events(&self, slot_id: u8, endpoint_id: u8) {
        let mut pending = self.pending_events.lock();
        pending.retain(|event| {
            event.trb_type() != TrbType::TransferEvent as u8
                || event.slot_id() != slot_id
                || event.endpoint_id() != endpoint_id
        });
    }

    fn process_pending_async_transfer_events(&self) -> usize {
        let async_endpoints: Vec<(u8, u8)> = {
            let slots = self.slot_runtime.lock();
            let mut endpoints = Vec::new();
            for slot in slots.iter() {
                let slot_id = slot.usb_device.slot_id();
                if let Some(endpoint_id) = slot.interrupt_dci {
                    endpoints.push((slot_id, endpoint_id));
                }
                for runtime in &slot.usb_interrupt_in {
                    endpoints.push((slot_id, runtime.dci));
                }
                #[cfg(feature = "network")]
                {
                    if let Some(ncm) = slot.cdc_ncm.as_ref() {
                        endpoints.push((slot_id, ncm.bulk_in.dci));
                        endpoints.push((slot_id, ncm.bulk_out.dci));
                        endpoints.push((slot_id, ncm.notification.dci));
                    }
                }
            }
            endpoints
        };

        let mut processed = 0;
        while processed < XHCI_PENDING_EVENT_WORK_BUDGET {
            let Some(event) = self.take_pending_event(|event| {
                event.trb_type() == TrbType::TransferEvent as u8
                    && async_endpoints
                        .iter()
                        .any(|endpoint| *endpoint == (event.slot_id(), event.endpoint_id()))
            }) else {
                break;
            };
            self.handle_transfer_event(event);
            processed += 1;
        }
        processed
    }

    #[cfg(feature = "network")]
    fn enqueue_cdc_ncm_tx(
        &self,
        slot_id: u8,
        endpoint_address: u8,
        packet: DevicePacket,
    ) -> Result<(), &'static str> {
        {
            let mut slots = self.slot_runtime.lock();
            let slot = slots
                .iter_mut()
                .find(|slot| slot.usb_device.slot_id() == slot_id)
                .ok_or("Unknown slot for CDC-NCM transmit")?;
            let ncm = slot
                .cdc_ncm
                .as_mut()
                .ok_or("CDC-NCM runtime is not configured")?;
            if !ncm.device.is_attached() {
                return Err("CDC-NCM device is disconnected");
            }
            if ncm.bulk_out.endpoint_address != endpoint_address {
                return Err("CDC-NCM bulk OUT endpoint mismatch");
            }
            if !ncm.device.tx_batch().accepts(&packet) {
                return Err("Invalid CDC-NCM transmit frame");
            }
            // Queue limit counts owned frames. DMA batches are separately
            // bounded by the existing transfer depth and batch frame limit.
            let outstanding = ncm.tx_queue.len();
            if outstanding >= XHCI_CDC_NCM_TX_QUEUE_LIMIT {
                net_profile::event(net_profile::Stage::TxQueueFull, packet.len, 0);
                return Err("CDC-NCM transmit queue is full");
            }
            net_profile::event(net_profile::Stage::TxQueued, packet.len, 0);
            ncm.tx_queue.push_back(packet);
        }

        self.queue_interrupt_work(false);
        Ok(())
    }

    #[cfg(feature = "network")]
    fn take_pending_cdc_ncm_tx(
        &self,
    ) -> Option<(u8, u8, Arc<CdcNcmDevice>, Ntb16TxBatch, CdcNcmDmaBuffer)> {
        let mut slots = self.slot_runtime.lock();
        for slot in slots.iter_mut() {
            let Some(ncm) = slot.cdc_ncm.as_mut() else {
                continue;
            };
            if !ncm.device.is_attached()
                || ncm.tx_in_flight.len() + ncm.tx_preparing >= XHCI_CDC_NCM_TX_TRANSFER_DEPTH
                || ncm.tx_available.is_empty()
            {
                continue;
            }
            if ncm.tx_queue.is_empty() {
                continue;
            }
            let mut request = ncm.device.tx_batch();
            while let Some(packet) = ncm.tx_queue.front() {
                if !request.accepts(packet) {
                    break;
                }
                request.push(ncm.tx_queue.pop_front().expect("missing queued NCM frame"));
            }
            // Every queue entry was validated against this same device config.
            debug_assert!(request.count != 0);
            let buffer = ncm
                .tx_available
                .pop()
                .expect("CDC-NCM transmit buffer disappeared while preparing it");
            ncm.tx_preparing += 1;
            return Some((
                slot.usb_device.slot_id(),
                ncm.bulk_out.dci,
                ncm.device.clone(),
                request,
                buffer,
            ));
        }
        None
    }

    #[cfg(feature = "network")]
    fn restore_cdc_ncm_tx_buffer(
        &self,
        slot_id: u8,
        dci: u8,
        device: &Arc<CdcNcmDevice>,
        buffer: CdcNcmDmaBuffer,
    ) {
        let mut slots = self.slot_runtime.lock();
        if let Some(ncm) = slots
            .iter_mut()
            .find(|slot| slot.usb_device.slot_id() == slot_id)
            .and_then(|slot| slot.cdc_ncm.as_mut())
            && ncm.bulk_out.dci == dci
            && Arc::ptr_eq(&ncm.device, device)
        {
            ncm.tx_preparing = ncm.tx_preparing.saturating_sub(1);
            ncm.tx_available.push(buffer);
        }
    }

    #[cfg(feature = "network")]
    fn process_pending_cdc_ncm_tx(&self) -> usize {
        let mut processed = 0usize;
        let mut doorbells = [(0u8, 0u8); XHCI_CDC_NCM_TX_WORK_BUDGET];
        let mut doorbell_count = 0usize;
        while processed < XHCI_CDC_NCM_TX_WORK_BUDGET {
            let Some((slot_id, dci, device, request, buffer)) = self.take_pending_cdc_ncm_tx()
            else {
                break;
            };
            processed += 1;

            let transfer_len = request.transfer_len();
            let copy_profile = net_profile::begin(
                net_profile::Stage::NcmTxBuild,
                request.frame_bytes,
                transfer_len,
            );
            // SAFETY: this buffer is taken from the idle pool, exclusively owned
            // until publication below, and spans all allocated pages.
            let output = unsafe {
                core::slice::from_raw_parts_mut(
                    buffer.pages.as_vaddr() as *mut u8,
                    buffer.pages.len() * crate::environment::PAGE_SIZE,
                )
            };
            let encoded = device.encode_tx_batch(&request, output);
            drop(copy_profile);
            if let Err(error) = encoded {
                self.restore_cdc_ncm_tx_buffer(slot_id, dci, &device, buffer);
                device.handle_transmit_error(error, request.count);
                continue;
            }
            let clean_profile =
                net_profile::begin(net_profile::Stage::XhciTxClean, transfer_len, transfer_len);
            crate::arch::clean_dcache_to_poc_range(buffer.pages.as_vaddr(), transfer_len);
            drop(clean_profile);

            let submit_result = {
                let mut slots = self.slot_runtime.lock();
                let ncm = slots
                    .iter_mut()
                    .find(|slot| slot.usb_device.slot_id() == slot_id)
                    .and_then(|slot| slot.cdc_ncm.as_mut())
                    .filter(|ncm| Arc::ptr_eq(&ncm.device, &device))
                    .ok_or("CDC-NCM runtime disappeared before transmit submission");
                match ncm {
                    Ok(ncm) => {
                        ncm.tx_preparing = ncm.tx_preparing.saturating_sub(1);
                        if !ncm.device.is_attached() {
                            ncm.tx_available.push(buffer);
                            Err("CDC-NCM device disconnected before transmit submission")
                        } else if ncm.bulk_out.dci != dci {
                            ncm.tx_available.push(buffer);
                            Err("CDC-NCM bulk OUT DCI changed before transmit submission")
                        } else if transfer_len > ncm.tx_transfer_size {
                            ncm.tx_available.push(buffer);
                            Err("CDC-NCM transmit request exceeds the negotiated NTB size")
                        } else if ncm.tx_in_flight.len() >= XHCI_CDC_NCM_TX_TRANSFER_DEPTH {
                            ncm.tx_available.push(buffer);
                            Err("CDC-NCM transmit pipeline is full")
                        } else {
                            match ncm.bulk_out.ring.enqueue(Trb::normal_transfer(
                                buffer.mapping.dma_addr().as_u64(),
                                transfer_len as u32,
                            )) {
                                Ok(trb_index) => {
                                    let trb_dma = ncm.bulk_out.ring.dma_address()
                                        + (trb_index * size_of::<Trb>()) as u64;
                                    ncm.tx_in_flight.push_back(InFlightCdcNcmTx {
                                        buffer,
                                        transfer_len: transfer_len,
                                        frame_len: request.frame_bytes,
                                        frame_count: request.count,
                                        trb_dma,
                                    });
                                    Ok(())
                                }
                                Err(error) => {
                                    ncm.tx_available.push(buffer);
                                    Err(error)
                                }
                            }
                        }
                    }
                    Err(error) => Err(error),
                }
            };

            if let Err(error) = submit_result {
                device.handle_transmit_error(error, request.count);
                continue;
            }
            if !doorbells[..doorbell_count].contains(&(slot_id, dci)) {
                doorbells[doorbell_count] = (slot_id, dci);
                doorbell_count += 1;
            }
        }

        for &(slot_id, dci) in &doorbells[..doorbell_count] {
            self.ring_endpoint_doorbell(slot_id, dci);
        }

        if processed == XHCI_CDC_NCM_TX_WORK_BUDGET {
            self.queue_interrupt_work(false);
        }
        processed
    }

    #[cfg(feature = "network")]
    fn set_cdc_ncm_packet_filter(
        &self,
        slot_id: u8,
        control_interface: u8,
        filter: u16,
    ) -> Result<(), &'static str> {
        println!(
            "[xHCI] CDC-NCM packet filter: slot={} interface={} filter={:#x}",
            slot_id, control_interface, filter
        );
        let ep0 = self
            .ep0_runtime(slot_id)
            .ok_or("Unknown slot for CDC-NCM packet filter")?;
        self.control_transfer(
            &ep0,
            0x21,
            USB_CDC_SET_ETHERNET_PACKET_FILTER,
            filter,
            u16::from(control_interface),
            None,
            0,
        )?;
        Ok(())
    }

    fn log_command_timeout_state(&self) {
        println!(
            "[xHCI] Command timeout regs: USBCMD={:#x} USBSTS={:#x} CRCR={:#x} DCBAAP={:#x} CONFIG={:#x}",
            self.operational.read_usbcmd(),
            self.operational.read_usbsts(),
            self.operational.read_crcr(),
            self.operational.read_dcbaap(),
            self.operational.read_config()
        );
        println!(
            "[xHCI] Command timeout interrupter: MFINDEX={:#x} IMAN={:#x} IMOD={:#x} ERSTSZ={:#x} ERSTBA={:#x} ERDP={:#x}",
            self.read_runtime_u32(registers::runtime::MFINDEX),
            self.read_runtime_u32(registers::runtime::IR0_IMAN),
            self.read_runtime_u32(registers::runtime::IR0_IMOD),
            self.read_runtime_u32(registers::runtime::IR0_ERSTSZ),
            self.read_runtime_u64(registers::runtime::IR0_ERSTBA),
            self.read_runtime_u64(registers::runtime::IR0_ERDP)
        );

        let command_snapshot = self
            .cmd_ring
            .lock()
            .as_ref()
            .map(RingDiagnosticSnapshot::capture);
        if let Some(snapshot) = command_snapshot {
            println!(
                "[xHCI] Command ring state: paddr={:#x} capacity={} producer={} cycle={}",
                snapshot.physical_address, snapshot.capacity, snapshot.producer, snapshot.cycle
            );
            snapshot.log_trbs("cmd");
        } else {
            println!("[xHCI] Command ring state: uninitialized");
        }

        self.log_event_ring_state();

        for port_id in 1..=self.max_ports {
            self.log_port_status(port_id, self.read_portsc(port_id));
        }
    }

    fn log_event_ring_state(&self) {
        let snapshot = {
            let ring_guard = self.event_ring.lock();
            ring_guard.as_ref().map(|event_ring| {
                let capacity = event_ring.capacity();
                let dequeue = event_ring.current_dequeue_index();
                let mut trbs = [None; 4];
                for (offset, entry) in trbs.iter_mut().take(capacity.min(4)).enumerate() {
                    let index = (dequeue + offset) % capacity;
                    *entry = event_ring.peek(index).map(|trb| (index, trb));
                }
                (
                    event_ring.physical_address(),
                    capacity,
                    dequeue,
                    event_ring.current_cycle_state(),
                    event_ring.event_ring_dequeue_pointer(),
                    trbs,
                )
            })
        };
        if let Some((physical_address, capacity, dequeue, cycle, erdp, trbs)) = snapshot {
            println!(
                "[xHCI] Event ring state: paddr={:#x} capacity={} dequeue={} cycle={} erdp={:#x}",
                physical_address, capacity, dequeue, cycle, erdp
            );
            for (index, trb) in trbs.into_iter().flatten() {
                Self::log_trb("event", index, trb);
            }
        } else {
            println!("[xHCI] Event ring state: uninitialized");
        }
    }

    fn send_command(&self, trb: Trb) -> Result<Trb, &'static str> {
        let started_us = crate::time::current_time();
        while self
            .command_in_flight
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            relax_completion_wait(started_us, None);
        }
        let result = self.send_command_serialized(trb);
        self.command_in_flight.store(false, Ordering::Release);
        result
    }

    fn send_command_serialized(&self, trb: Trb) -> Result<Trb, &'static str> {
        if XHCI_VERBOSE_TRACE {
            println!(
                "[xHCI] Sending command type={} slot={} param={:#x} control={:#x}",
                trb.trb_type(),
                trb.slot_id(),
                trb.parameter,
                trb.control
            );
        }
        let command_trb_dma = {
            let cmd_ring_guard = self.cmd_ring.lock();
            let cmd_ring = cmd_ring_guard
                .as_ref()
                .ok_or("Command ring not initialized")?;
            let index = cmd_ring.enqueue(trb)?;
            cmd_ring.dma_address() + (index * size_of::<Trb>()) as u64
        };

        if XHCI_VERBOSE_TRACE {
            println!(
                "[xHCI] Before command doorbell: USBCMD={:#x} USBSTS={:#x} CRCR={:#x}",
                self.operational.read_usbcmd(),
                self.operational.read_usbsts(),
                self.operational.read_crcr()
            );
        }
        self.ring_command_doorbell();
        if XHCI_VERBOSE_TRACE {
            println!(
                "[xHCI] After command doorbell: USBCMD={:#x} USBSTS={:#x} CRCR={:#x}",
                self.operational.read_usbcmd(),
                self.operational.read_usbsts(),
                self.operational.read_crcr()
            );
        }
        self.poll_command_completion(command_trb_dma)
    }

    fn poll_command_completion(&self, command_trb_dma: u64) -> Result<Trb, &'static str> {
        let started_us = crate::time::current_time();
        let deadline = started_us + XHCI_COMMAND_TIMEOUT_US;
        while crate::time::current_time() < deadline {
            if let Some(event) = self.take_pending_command_completion(command_trb_dma) {
                if event.completion_code() == COMMAND_COMPLETION_SUCCESS {
                    if XHCI_VERBOSE_TRACE {
                        Self::log_event("Command completion event", event);
                    }
                    return Ok(event);
                }
                Self::log_event("Command completion event", event);
                return Err("xHCI command completion failed");
            }

            let event = {
                let event_ring_guard = self.event_ring.lock();
                let event_ring = event_ring_guard
                    .as_ref()
                    .ok_or("Event ring not initialized")?;
                let event = event_ring.dequeue();
                self.write_event_ring_dequeue_pointer(event_ring);
                event
            };
            if let Some(event) = event {
                if command_completion_matches(event, command_trb_dma) {
                    if event.completion_code() == COMMAND_COMPLETION_SUCCESS {
                        if XHCI_VERBOSE_TRACE {
                            Self::log_event("Command completion event", event);
                        }
                        return Ok(event);
                    }
                    Self::log_event("Command completion event", event);
                    return Err("xHCI command completion failed");
                } else if event.trb_type() == TrbType::CommandCompletionEvent as u8 {
                    self.queue_pending_event(event);
                } else {
                    if XHCI_VERBOSE_TRACE {
                        Self::log_event("Event while waiting command", event);
                    }
                    match event.trb_type() {
                        value if value == TrbType::TransferEvent as u8 => {
                            self.queue_pending_event(event);
                            self.queue_interrupt_work(false);
                        }
                        value if value == TrbType::PortStatusChangeEvent as u8 => {
                            self.queue_interrupt_work(true);
                        }
                        _ => {}
                    }
                }
            }
            relax_completion_wait(started_us, Some(deadline));
        }
        self.log_command_timeout_state();
        Err("Timeout waiting for xHCI command completion")
    }

    fn poll_event(&self) -> Option<Trb> {
        let event_ring_guard = self.event_ring.lock();
        let event_ring = event_ring_guard.as_ref()?;
        let event = event_ring.dequeue();
        self.write_event_ring_dequeue_pointer(event_ring);
        event
    }

    fn read_portsc(&self, port_id: u8) -> u32 {
        let offset =
            operational::PORTSC_BASE + ((port_id as usize - 1) * operational::PORT_REGISTER_STRIDE);
        unsafe { read_volatile((self.regs.operational_base + offset) as *const u32) }
    }

    fn write_portsc(&self, port_id: u8, value: u32) {
        let offset =
            operational::PORTSC_BASE + ((port_id as usize - 1) * operational::PORT_REGISTER_STRIDE);
        // SAFETY: Category 11 - provenance-sensitive MMIO access.
        // The controller maps `regs.operational_base` from a live xHCI MMIO region, and
        // `port_id` is only produced from 1..=max_ports. The computed address is inside
        // the operational port register space and must be accessed with volatile writes.
        unsafe {
            write_volatile((self.regs.operational_base + offset) as *mut u32, value);
        }
    }

    fn portsc_write_preserve_bits(portsc: u32) -> u32 {
        portsc & PORTSC_WRITE_PRESERVE_BITS
    }

    fn clear_port_change_bits(&self, port_id: u8, portsc: u32) {
        let status = PortStatus::from_portsc(portsc);
        if status.change_bits == 0 {
            return;
        }
        let clear_value = Self::portsc_write_preserve_bits(portsc) | status.change_bits;
        self.write_portsc(port_id, clear_value);
    }

    fn log_port_status(&self, port_id: u8, portsc: u32) {
        let status = PortStatus::from_portsc(portsc);
        println!(
            "[xHCI] Port {} PORTSC={:#x} ccs={} ped={} pr={} pls={} pp={} speed={} change={:#x} cas={}",
            port_id,
            portsc,
            status.connected,
            status.enabled,
            status.resetting,
            status.link_state,
            status.powered,
            status.speed_raw,
            status.change_bits,
            status.config_error
        );
    }

    fn reset_port(&self, port_id: u8) -> Result<PortStatus, &'static str> {
        let portsc = self.read_portsc(port_id);
        let status = PortStatus::from_portsc(portsc);
        if !status.connected {
            return Err("xHCI port disconnected before reset");
        }
        if status.enabled && !status.resetting {
            return Ok(status);
        }

        self.clear_port_change_bits(port_id, portsc);
        let reset_value = Self::portsc_write_preserve_bits(portsc) | PORTSC_PR;
        println!(
            "[xHCI] Port {} reset start: PORTSC={:#x} write={:#x}",
            port_id, portsc, reset_value
        );
        self.write_portsc(port_id, reset_value);

        let started_us = crate::time::current_time();
        let deadline = started_us + PORT_RESET_TIMEOUT_US;
        let mut last_portsc = portsc;
        while crate::time::current_time() < deadline {
            let current_portsc = self.read_portsc(port_id);
            last_portsc = current_portsc;
            let current = PortStatus::from_portsc(current_portsc);
            if !current.connected {
                self.log_port_status(port_id, current_portsc);
                return Err("xHCI port disconnected during reset");
            }
            if !current.resetting && current.enabled {
                self.log_port_status(port_id, current_portsc);
                self.clear_port_change_bits(port_id, current_portsc);
                cooperative_delay_us(PORT_RESET_RECOVERY_US);
                return Ok(current);
            }
            relax_completion_wait(started_us, Some(deadline));
        }

        self.log_port_status(port_id, last_portsc);
        Err("Timeout waiting for xHCI port reset")
    }

    fn context_speed(speed: UsbSpeed) -> u8 {
        match speed {
            UsbSpeed::Low => ctx_speed::LOW,
            UsbSpeed::Full => ctx_speed::FULL,
            UsbSpeed::High => ctx_speed::HIGH,
            UsbSpeed::Super | UsbSpeed::SuperPlus => ctx_speed::SUPER,
        }
    }

    fn assign_device_context(&self, slot_id: u8) -> Result<ContiguousPages, &'static str> {
        let pages = self
            .dma_alloc_pages(
                device_context_bytes(self.context_size).div_ceil(crate::environment::PAGE_SIZE),
            )
            .ok_or("Failed to allocate device context")?;
        let device_context_dma_addr = self.dma_map_pages(&pages, dma_rw_flags())?;
        unsafe {
            core::ptr::write_bytes(
                pages.as_vaddr() as *mut u8,
                0,
                pages.len() * crate::environment::PAGE_SIZE,
            );
            let dcbaa_guard = self.dcbaa.lock();
            let dcbaa = dcbaa_guard.as_ref().ok_or("DCBAA not initialized")?;
            let entries = dcbaa.as_vaddr() as *mut u64;
            write_volatile(
                entries.add(slot_id as usize),
                device_context_dma_addr as u64,
            );
            sync_pages_for_device(&pages);
            sync_pages_for_device(dcbaa);
        }
        Ok(pages)
    }

    fn clear_slot_context(&self, slot_id: u8) {
        if let Some(dcbaa) = self.dcbaa.lock().as_ref() {
            // Disable Slot has completed and the DCBAA contains max_slots + 1 entries.
            unsafe { write_volatile((dcbaa.as_vaddr() as *mut u64).add(slot_id as usize), 0) };
            sync_pages_for_device(dcbaa);
        }
    }

    fn allocate_ep0_ring(&self) -> Result<DmaTrbRing, &'static str> {
        let ring = DmaTrbRing::new_linked_aligned(64, self.dma_alignment())
            .ok_or("Failed to allocate EP0 transfer ring")?;
        let ring_dma_addr =
            self.dma_map_phys(ring.physical_address(), ring.dma_len(), dma_rw_flags())?;
        ring.set_dma_address(ring_dma_addr)?;
        Ok(ring)
    }

    fn address_device(
        &self,
        root_port_id: u8,
        speed: UsbSpeed,
        route_string: u32,
        route_depth: u8,
        tt_hub_slot_id: Option<u8>,
        tt_port: u8,
    ) -> Result<SlotRuntime, &'static str> {
        let input_pages = self
            .dma_alloc_pages(
                address_input_context_bytes(self.context_size)
                    .div_ceil(crate::environment::PAGE_SIZE),
            )
            .ok_or("Failed to allocate input context")?;
        let ep0_ring = self.allocate_ep0_ring()?;
        ep0_ring.clear();
        let input_dma_mapping =
            self.dma_map_owned_pages(&input_pages, IommuMapFlags::READ | IommuMapFlags::COHERENT)?;
        let slot_id = self.send_command(Trb::enable_slot_command())?.slot_id();
        if slot_id == 0 {
            return Err("Enable Slot returned slot 0");
        }
        let device_context = match self.assign_device_context(slot_id) {
            Ok(context) => context,
            Err(error) => {
                self.send_command(Trb::disable_slot_command(slot_id))?;
                return Err(error);
            }
        };
        let address = (|| -> Result<(), &'static str> {
            unsafe {
                core::ptr::write_bytes(
                    input_pages.as_vaddr() as *mut u8,
                    0,
                    input_pages.len() * crate::environment::PAGE_SIZE,
                );
                let input = InputContextBuffer::new(input_pages.as_vaddr(), self.context_size);
                let mut address_context = InputContext::new();
                address_context.configure_for_address(
                    slot_id,
                    root_port_id,
                    Self::context_speed(speed),
                    route_string,
                    tt_hub_slot_id,
                    tt_port,
                );
                address_context
                    .endpoint0
                    .set_dequeue_pointer(ep0_ring.dma_address() as u64);
                address_context.endpoint0.set_dequeue_cycle(true);
                core::ptr::write(input.control_mut(), address_context.control);
                core::ptr::write(input.slot_mut(), address_context.slot);
                core::ptr::write(input.endpoint_mut(EP0_DCI)?, address_context.endpoint0);
            }
            sync_pages_for_device(&input_pages);
            ep0_ring.sync_for_device();
            let event = self.send_command(Trb::address_device_command(
                input_dma_mapping.dma_addr().as_u64(),
                slot_id,
                false,
            ))?;
            if event.slot_id() != slot_id {
                return Err("Address Device completion slot mismatch");
            }
            Ok(())
        })();
        if let Err(error) = address {
            if let Err(disable_error) = self.send_command(Trb::disable_slot_command(slot_id)) {
                // A controller that failed to stop might still DMA to these pages.
                core::mem::forget((device_context, input_dma_mapping, input_pages, ep0_ring));
                return Err(disable_error);
            }
            self.clear_slot_context(slot_id);
            return Err(error);
        }
        // Address Device performs SET_ADDRESS. Like Linux, leave its 10 ms
        // recovery interval before the first descriptor control request.
        // Command/ring guards have been released before entering this delay.
        cooperative_delay_us(USB_SET_ADDRESS_SETTLE_US);
        sync_pages_after_device_write(&device_context);
        let mut usb_device = UsbDevice::new(slot_id, root_port_id, speed);
        usb_device.set_state(UsbDeviceState::Default);
        usb_device.assign_address(slot_id);
        Ok(SlotRuntime {
            usb_device,
            route_string,
            route_depth,
            ep0: Arc::new(Ep0Runtime {
                slot_id,
                speed,
                selected_configuration: Mutex::new(None),
                device_context,
                input_context: input_pages,
                ring: ep0_ring,
                ep0_in_flight: AtomicBool::new(false),
                ep0_usable: AtomicBool::new(true),
                ep0_mps_negotiated: AtomicBool::new(false),
                ep0_max_packet_size: AtomicUsize::new(match speed {
                    UsbSpeed::Low | UsbSpeed::Full => 8,
                    UsbSpeed::High => 64,
                    UsbSpeed::Super | UsbSpeed::SuperPlus => 512,
                }),
            }),
            interrupt_input_context: None,
            interrupt_ring: None,
            interrupt_buffer: None,
            interrupt_buffer_mapping: None,
            interrupt_dci: None,
            interrupt_endpoint_address: None,
            interrupt_max_packet_size: None,
            interrupt_trb_dma: None,
            storage: None,
            #[cfg(feature = "network")]
            cdc_ncm: None,
            hid: None,
            hid_device_id: None,
            usb_interrupt_in: Vec::new(),
            hub: None,
        })
    }

    fn ring_endpoint_doorbell(&self, slot_id: u8, endpoint_id: u8) {
        fence(Ordering::SeqCst);
        let offset = (slot_id as usize) * size_of::<u32>();
        let doorbell = (self.regs.doorbell_base + offset) as *mut u32;
        unsafe {
            write_volatile(doorbell, endpoint_id as u32);
            let _ = read_volatile(doorbell);
        }
    }

    fn ensure_slot_configuration(
        &self,
        slot_id: u8,
        configuration: u8,
    ) -> Result<(), &'static str> {
        let ep0 = self
            .ep0_runtime(slot_id)
            .ok_or("Unknown slot for USB configuration")?;
        let mut selected_configuration = ep0.selected_configuration.lock();
        let needs_request = configuration_request_needed(*selected_configuration, configuration)?;
        if !needs_request {
            return Ok(());
        }

        self.control_transfer(
            &ep0,
            0x00,
            USB_REQ_SET_CONFIGURATION,
            u16::from(configuration),
            0,
            None,
            0,
        )?;
        *selected_configuration = Some(configuration);
        Ok(())
    }

    fn recover_timed_out_endpoint(
        &self,
        slot_id: u8,
        endpoint_id: u8,
        dequeue_pointer: u64,
    ) -> Result<(), &'static str> {
        if let Err(stop_error) =
            self.send_command(Trb::stop_endpoint_command(slot_id, endpoint_id, false))
        {
            // Stop Endpoint is invalid once an unobserved transfer error has
            // already moved the endpoint to Halted. Reset Endpoint is the xHCI
            // recovery command for that state; if this also fails, the caller
            // must retain the DMA mapping and fail closed.
            println!(
                "[xHCI] Stop Endpoint failed during timeout recovery; trying Reset Endpoint: slot={} dci={} error={}",
                slot_id, endpoint_id, stop_error
            );
            self.send_command(Trb::reset_endpoint_command(slot_id, endpoint_id, false))?;
        }
        self.drain_pending_transfer_events(slot_id, endpoint_id);
        self.send_command(Trb::set_tr_dequeue_pointer_command(
            dequeue_pointer,
            slot_id,
            endpoint_id,
        ))?;
        println!(
            "[xHCI] Recovered timed-out endpoint: slot={} dci={} dequeue={:#x}",
            slot_id, endpoint_id, dequeue_pointer
        );
        if endpoint_id == EP0_DCI
            && let Some(ep0) = self.ep0_runtime(slot_id)
        {
            self.log_ep0_context_state(&ep0, "timeout recovery");
        }
        Ok(())
    }

    fn recover_failed_endpoint(
        &self,
        slot_id: u8,
        endpoint_id: u8,
        completion_code: u8,
        dequeue_pointer: u64,
    ) -> Result<(), &'static str> {
        let endpoint_state = failed_transfer_endpoint_state(completion_code);
        println!(
            "[xHCI] Recovering failed endpoint: slot={} dci={} completion_code={} state={:?} dequeue={:#x}",
            slot_id, endpoint_id, completion_code, endpoint_state, dequeue_pointer
        );
        // A matching failed Transfer Event is terminal for the TD, so its DMA
        // mapping may be released.  Reset Endpoint (TSP=0) is still required
        // before advancing the dequeue pointer because these failures halt the
        // xHC endpoint. Unknown EP0 failures are treated conservatively the
        // same way by the caller.
        self.send_command(Trb::reset_endpoint_command(slot_id, endpoint_id, false))?;
        self.drain_pending_transfer_events(slot_id, endpoint_id);
        self.send_command(Trb::set_tr_dequeue_pointer_command(
            dequeue_pointer,
            slot_id,
            endpoint_id,
        ))?;
        println!(
            "[xHCI] Recovered failed endpoint: slot={} dci={} completion_code={} dequeue={:#x}",
            slot_id, endpoint_id, completion_code, dequeue_pointer
        );
        if endpoint_id == EP0_DCI
            && let Some(ep0) = self.ep0_runtime(slot_id)
        {
            self.log_ep0_context_state(&ep0, "error recovery");
        }
        Ok(())
    }

    fn update_ep0_max_packet_size(
        &self,
        slot: &Ep0Runtime,
        max_packet_size: u16,
    ) -> Result<(), &'static str> {
        let input_dma_mapping = self.dma_map_owned_pages(
            &slot.input_context,
            IommuMapFlags::READ | IommuMapFlags::COHERENT,
        )?;
        unsafe {
            core::ptr::write_bytes(
                slot.input_context.as_vaddr() as *mut u8,
                0,
                slot.input_context.len() * crate::environment::PAGE_SIZE,
            );
            let input = InputContextBuffer::new(slot.input_context.as_vaddr(), self.context_size);
            // Evaluate Context for EP0 changes only uses Add Context flag A1.
            (*input.control_mut()).add_endpoint(EP0_DCI);

            sync_pages_after_device_write(&slot.device_context);
            let device =
                DeviceContextBuffer::new(slot.device_context.as_vaddr(), self.context_size);
            let mut endpoint0 = read_volatile(device.endpoint(EP0_DCI)?);
            endpoint0.set_max_packet_size(max_packet_size);
            write_volatile(input.endpoint_mut(EP0_DCI)?, endpoint0);
        }
        sync_pages_for_device(&slot.input_context);
        let event = self.send_command(Trb::evaluate_context_command(
            input_dma_mapping.dma_addr().as_u64(),
            slot.slot_id,
        ))?;
        if event.slot_id() != slot.slot_id {
            return Err("Evaluate Context completion slot mismatch");
        }
        slot.ep0_max_packet_size
            .store(max_packet_size as usize, Ordering::Release);
        println!(
            "[xHCI] Updated EP0 max packet size: slot={} max_packet={}",
            slot.slot_id, max_packet_size
        );
        Ok(())
    }

    fn transfer_successful(event: Trb) -> bool {
        matches!(
            event.completion_code(),
            COMMAND_COMPLETION_SUCCESS | TRANSFER_EVENT_SHORT_PACKET
        )
    }

    fn control_transfer(
        &self,
        slot: &Ep0Runtime,
        request_type: u8,
        request: u8,
        value: u16,
        index: u16,
        mut data: Option<&mut ContiguousPages>,
        length: u16,
    ) -> Result<usize, &'static str> {
        let started_us = crate::time::current_time();
        while slot
            .ep0_in_flight
            .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            while slot.ep0_in_flight.load(Ordering::Relaxed) {
                relax_completion_wait(started_us, None);
            }
        }
        let _ep0_guard = Ep0TransferGuard {
            in_flight: &slot.ep0_in_flight,
        };

        if !slot.ep0_usable.load(Ordering::Acquire) {
            return Err(EP0_RECOVERY_FAILED);
        }
        println!(
            "[xHCI] EP0 control transfer: slot={} req_type={:#x} req={:#x} value={:#x} index={:#x} length={} data={}",
            slot.slot_id,
            request_type,
            request,
            value,
            index,
            length,
            data.is_some()
        );
        let direction_in = (request_type & 0x80) != 0;
        let transfer_type = if data.is_some() {
            if direction_in { 3 } else { 2 }
        } else {
            0
        };
        let required_trbs = if data.is_some() { 3 } else { 2 };
        let mut td = [
            Trb::setup_stage(request_type, request, value, index, length, transfer_type),
            Trb::status_stage(true, true),
            Trb::default(),
        ];
        // Finish the fallible DMA mapping before any part of this TD becomes
        // visible to the endpoint. Keep it alive through completion/recovery.
        let _data_dma_mapping = if let Some(buffer) = data.as_mut() {
            let flags = if direction_in {
                IommuMapFlags::WRITE | IommuMapFlags::COHERENT
            } else {
                IommuMapFlags::READ | IommuMapFlags::COHERENT
            };
            if direction_in {
                sync_pages_before_device_write(buffer);
            } else {
                sync_pages_for_device(buffer);
            }
            let mapping = self.dma_map_owned_pages(buffer, flags)?;
            td[1] = Trb::data_stage(mapping.dma_addr().as_u64(), length as u32, direction_in);
            td[2] = Trb::status_stage(!direction_in, true);
            Some(mapping)
        } else {
            None
        };
        let (setup_trb_index, status_trb_index) = slot
            .ring
            .enqueue_td(&td[..required_trbs], Trb::no_op_transfer())?;

        let ring_dma = slot.ring.dma_address();
        let td_start_dma = ring_dma + (setup_trb_index * size_of::<Trb>()) as u64;
        let td_completion_dma = ring_dma + (status_trb_index * size_of::<Trb>()) as u64;
        let recovery_dequeue_pointer = transfer_ring_dequeue_pointer(
            ring_dma,
            slot.ring.current_producer_index(),
            slot.ring.cycle_state(),
        );
        self.ring_endpoint_doorbell(slot.slot_id, EP0_DCI);
        let deadline = crate::time::current_time() + XHCI_TRANSFER_TIMEOUT_US;
        let completion = self.wait_for_transfer_event_until(
            slot.slot_id,
            EP0_DCI,
            td_start_dma,
            td_completion_dma,
            recovery_dequeue_pointer,
            deadline,
        );
        let completion = match completion {
            Ok(completion) => completion,
            Err(error) if error == "Timeout waiting for transfer event" => {
                println!(
                    "[xHCI] EP0 transfer failed; stopping endpoint before releasing DMA: slot={} error={}",
                    slot.slot_id, error
                );
                if let Err(recovery_error) =
                    self.recover_timed_out_endpoint(slot.slot_id, EP0_DCI, recovery_dequeue_pointer)
                {
                    panic!(
                        "xHCI: cannot safely release timed-out EP0 DMA buffer: {}",
                        recovery_error
                    );
                }
                if direction_in {
                    if let Some(buffer) = data.as_mut() {
                        sync_pages_after_device_write(buffer);
                    }
                }
                return Err(error);
            }
            Err(error) => {
                if error == EP0_RECOVERY_FAILED {
                    slot.ep0_usable.store(false, Ordering::Release);
                }
                if direction_in {
                    if let Some(buffer) = data.as_mut() {
                        sync_pages_after_device_write(buffer);
                    }
                }
                return Err(error);
            }
        };
        if direction_in {
            if let Some(buffer) = data.as_mut() {
                sync_pages_after_device_write(buffer);
            }
        }
        Ok(usize::from(length).saturating_sub(completion.remaining_length()))
    }

    fn wait_for_transfer_event_until(
        &self,
        slot_id: u8,
        endpoint_id: u8,
        td_start_dma: u64,
        td_completion_dma: u64,
        recovery_dequeue_pointer: u64,
        deadline: u64,
    ) -> Result<TransferTdCompletion, &'static str> {
        if crate::time::current_time() >= deadline {
            self.log_transfer_timeout_state(slot_id, endpoint_id);
            return Err("Timeout waiting for transfer event");
        }

        let started_us = crate::time::current_time();
        let mut short_packet_event = None;
        while crate::time::current_time() < deadline {
            let event = if let Some(event) = self.take_pending_transfer_event_for_td(
                slot_id,
                endpoint_id,
                td_start_dma,
                td_completion_dma,
            ) {
                Some(event)
            } else if let Some(event) = self.poll_event() {
                match event.trb_type() {
                    value if value == TrbType::TransferEvent as u8 => {
                        if transfer_event_points_into_td(
                            event,
                            slot_id,
                            endpoint_id,
                            td_start_dma,
                            td_completion_dma,
                        ) {
                            Some(event)
                        } else {
                            if XHCI_VERBOSE_TRACE {
                                Self::log_event("Event while waiting", event);
                            }
                            self.queue_pending_event(event);
                            self.queue_interrupt_work(false);
                            None
                        }
                    }
                    value if value == TrbType::PortStatusChangeEvent as u8 => {
                        if XHCI_VERBOSE_TRACE {
                            Self::log_event("Event while waiting", event);
                        }
                        self.queue_interrupt_work(true);
                        None
                    }
                    value if value == TrbType::CommandCompletionEvent as u8 => {
                        self.queue_pending_event(event);
                        None
                    }
                    _ if XHCI_VERBOSE_TRACE => {
                        Self::log_event("Event while waiting", event);
                        None
                    }
                    _ => None,
                }
            } else {
                None
            };

            let Some(event) = event else {
                relax_completion_wait(started_us, Some(deadline));
                continue;
            };
            match classify_transfer_td_event(
                event,
                slot_id,
                endpoint_id,
                td_start_dma,
                td_completion_dma,
            ) {
                TransferTdEventDisposition::IntermediateShortPacket => {
                    if XHCI_VERBOSE_TRACE {
                        Self::log_event("Intermediate short transfer event", event);
                    }
                    short_packet_event = Some(event);
                }
                TransferTdEventDisposition::Complete => {
                    if XHCI_VERBOSE_TRACE {
                        Self::log_event("Transfer TD completion event", event);
                    }
                    return Ok(TransferTdCompletion {
                        event,
                        short_packet_event,
                    });
                }
                TransferTdEventDisposition::Failed => {
                    Self::log_event("Transfer TD failed", event);
                    if endpoint_id == EP0_DCI {
                        self.log_ep0_failure_state(slot_id);
                    }
                    let endpoint_state = failed_transfer_endpoint_state(event.completion_code());
                    if (endpoint_id == EP0_DCI
                        || endpoint_state == FailedTransferEndpointState::Halted)
                        && let Err(recovery_error) = self.recover_failed_endpoint(
                            slot_id,
                            endpoint_id,
                            event.completion_code(),
                            recovery_dequeue_pointer,
                        )
                    {
                        println!(
                            "[xHCI] Failed endpoint recovery: slot={} dci={} completion_code={} error={}",
                            slot_id,
                            endpoint_id,
                            event.completion_code(),
                            recovery_error
                        );
                        return Err(if endpoint_id == EP0_DCI {
                            EP0_RECOVERY_FAILED
                        } else {
                            TRANSFER_ENDPOINT_RECOVERY_FAILED
                        });
                    }
                    return Err("xHCI transfer event failed");
                }
                TransferTdEventDisposition::Unrelated => {
                    self.queue_pending_event(event);
                    self.queue_interrupt_work(false);
                }
            }
            relax_completion_wait(started_us, Some(deadline));
        }
        self.log_transfer_timeout_state(slot_id, endpoint_id);
        Err("Timeout waiting for transfer event")
    }

    fn log_transfer_timeout_state(&self, slot_id: u8, endpoint_id: u8) {
        println!(
            "[xHCI] Transfer wait timeout: slot={} ep={}",
            slot_id, endpoint_id
        );
        println!(
            "[xHCI] Transfer timeout regs: USBCMD={:#x} USBSTS={:#x} CRCR={:#x} DCBAAP={:#x} CONFIG={:#x}",
            self.operational.read_usbcmd(),
            self.operational.read_usbsts(),
            self.operational.read_crcr(),
            self.operational.read_dcbaap(),
            self.operational.read_config()
        );
        println!(
            "[xHCI] Transfer timeout interrupter: MFINDEX={:#x} IMAN={:#x} IMOD={:#x} ERSTSZ={:#x} ERSTBA={:#x} ERDP={:#x}",
            self.read_runtime_u32(registers::runtime::MFINDEX),
            self.read_runtime_u32(registers::runtime::IR0_IMAN),
            self.read_runtime_u32(registers::runtime::IR0_IMOD),
            self.read_runtime_u32(registers::runtime::IR0_ERSTSZ),
            self.read_runtime_u64(registers::runtime::IR0_ERSTBA),
            self.read_runtime_u64(registers::runtime::IR0_ERDP)
        );

        self.log_event_ring_state();
        if endpoint_id == EP0_DCI {
            self.log_ep0_failure_state(slot_id);
        } else {
            self.log_bulk_endpoint_timeout_state(slot_id, endpoint_id);
        }
    }

    fn log_ep0_context_state(&self, ep0: &Ep0Runtime, phase: &str) {
        sync_pages_after_device_write(&ep0.device_context);
        let context = DeviceContextBuffer::new(ep0.device_context.as_vaddr(), self.context_size);
        if let Ok(endpoint) = context.endpoint(EP0_DCI) {
            let endpoint = unsafe { read_volatile(endpoint) };
            let dequeue =
                (u64::from(endpoint.tr_dequeue_high) << 32) | u64::from(endpoint.tr_dequeue_low);
            println!(
                "[xHCI] EP0 context slot={} phase={}: state={} max_packet={} dequeue={:#x} dcs={} d0={:#x} d1={:#x} d4={:#x}",
                ep0.slot_id,
                phase,
                endpoint.dword0 & 7,
                endpoint.dword1 >> 16,
                dequeue & !0xf,
                dequeue & 1,
                endpoint.dword0,
                endpoint.dword1,
                endpoint.dword4
            );
        }
    }

    fn log_ep0_failure_state(&self, slot_id: u8) {
        let Some(ep0) = self.ep0_runtime(slot_id) else {
            return;
        };
        // Arc keeps both DMA allocations alive after the registry guard drops.
        // The caller owns EP0 serialization, so the producer cannot advance
        // while this bounded failure-only ring snapshot is collected.
        self.log_ep0_context_state(&ep0, "failure");
        let snapshot = RingDiagnosticSnapshot::capture(&ep0.ring);
        println!(
            "[xHCI] EP0 ring slot={}: paddr={:#x} dma={:#x} producer={} cycle={}",
            slot_id,
            snapshot.physical_address,
            snapshot.dma_address,
            snapshot.producer,
            snapshot.cycle
        );
        snapshot.log_trbs("ep0");
    }

    fn log_bulk_endpoint_timeout_state(&self, slot_id: u8, endpoint_id: u8) {
        let slots = self.slot_runtime.lock();
        let Some(slot) = slots
            .iter()
            .find(|slot| slot.usb_device.slot_id() == slot_id)
        else {
            return;
        };
        sync_pages_after_device_write(&slot.ep0.device_context);
        let context =
            DeviceContextBuffer::new(slot.ep0.device_context.as_vaddr(), self.context_size);
        let endpoint_context = context
            .endpoint(endpoint_id)
            .ok()
            .map(|endpoint| unsafe { read_volatile(endpoint) });

        let endpoint_and_label = slot.storage.as_ref().and_then(|storage| {
            if storage.bulk_in.dci == endpoint_id {
                Some(("storage bulk-in", &storage.bulk_in))
            } else if storage.bulk_out.dci == endpoint_id {
                Some(("storage bulk-out", &storage.bulk_out))
            } else {
                None
            }
        });
        #[cfg(feature = "network")]
        let endpoint_and_label = endpoint_and_label.or_else(|| {
            slot.cdc_ncm.as_ref().and_then(|ncm| {
                if ncm.notification.dci == endpoint_id {
                    None
                } else if ncm.bulk_in.dci == endpoint_id {
                    Some(("ncm bulk-in", &ncm.bulk_in))
                } else if ncm.bulk_out.dci == endpoint_id {
                    Some(("ncm bulk-out", &ncm.bulk_out))
                } else {
                    None
                }
            })
        });
        let Some((label, endpoint)) = endpoint_and_label else {
            return;
        };
        let endpoint_address = endpoint.endpoint_address;
        let dci = endpoint.dci;
        let max_packet_size = endpoint.max_packet_size;
        let snapshot = RingDiagnosticSnapshot::capture(&endpoint.ring);
        drop(slots);
        if let Some(endpoint) = endpoint_context {
            println!(
                "[xHCI] Endpoint context slot={} dci={}: d0={:#x} d1={:#x} trdp={:#x}:{:#x} d4={:#x}",
                slot_id,
                endpoint_id,
                endpoint.dword0,
                endpoint.dword1,
                endpoint.tr_dequeue_high,
                endpoint.tr_dequeue_low,
                endpoint.dword4
            );
        }
        println!(
            "[xHCI] {} ring slot={} ep_addr={:#x} dci={} max_packet={} paddr={:#x} dma={:#x} producer={} cycle={}",
            label,
            slot_id,
            endpoint_address,
            dci,
            max_packet_size,
            snapshot.physical_address,
            snapshot.dma_address,
            snapshot.producer,
            snapshot.cycle
        );
        snapshot.log_trbs(label);
    }

    fn submit_interrupt_in_transfer(&self, slot_id: u8) -> Result<(), &'static str> {
        let mut slots = self.slot_runtime.lock();
        let slot = slots
            .iter_mut()
            .find(|slot| slot.usb_device.slot_id() == slot_id)
            .ok_or("Unknown slot for interrupt transfer")?;
        if slot.interrupt_trb_dma.is_some() {
            return Err("Interrupt transfer is already in flight");
        }
        let ring = slot
            .interrupt_ring
            .as_ref()
            .ok_or("Interrupt ring not configured")?;
        let buffer = slot
            .interrupt_buffer
            .as_ref()
            .ok_or("Interrupt buffer not configured")?;
        let buffer_mapping = slot
            .interrupt_buffer_mapping
            .as_ref()
            .ok_or("Interrupt buffer DMA mapping not configured")?;
        let dci = slot.interrupt_dci.ok_or("Interrupt DCI not configured")?;
        let max_packet = slot
            .interrupt_max_packet_size
            .ok_or("Interrupt packet size not configured")?;

        sync_pages_before_device_write(buffer);
        let trb_index = ring.enqueue(Trb::normal_transfer_in(
            buffer_mapping.dma_addr().as_u64(),
            max_packet as u32,
        ))?;
        slot.interrupt_trb_dma = Some(ring.dma_address() + (trb_index * size_of::<Trb>()) as u64);
        drop(slots);
        self.ring_endpoint_doorbell(slot_id, dci);
        Ok(())
    }

    fn submit_registered_interrupt_in_transfer(
        &self,
        slot_id: u8,
        endpoint_id: u8,
    ) -> Result<(), &'static str> {
        let mut slots = self.slot_runtime.lock();
        let slot = slots
            .iter_mut()
            .find(|slot| slot.usb_device.slot_id() == slot_id)
            .ok_or("Unknown slot for registered USB interrupt transfer")?;
        let runtime = slot
            .usb_interrupt_in
            .iter_mut()
            .find(|runtime| runtime.dci == endpoint_id)
            .ok_or("Registered USB interrupt endpoint is not configured")?;
        if runtime.trb_dma.is_some() {
            return Err("Registered USB interrupt transfer is already in flight");
        }

        sync_pages_before_device_write(runtime.buffer.as_ref());
        let trb_index = runtime.ring.enqueue(Trb::normal_transfer_in(
            runtime.buffer_mapping.dma_addr().as_u64(),
            u32::from(runtime.max_packet_size),
        ))?;
        runtime.trb_dma = Some(runtime.ring.dma_address() + (trb_index * size_of::<Trb>()) as u64);
        let dci = runtime.dci;
        drop(slots);
        self.ring_endpoint_doorbell(slot_id, dci);
        Ok(())
    }

    fn get_device_and_configuration_blob(
        &self,
        slot_id: u8,
    ) -> Result<(DeviceDescriptor, ContiguousPages), &'static str> {
        let descriptor = {
            let slot = self
                .ep0_runtime(slot_id)
                .ok_or("Unknown slot for descriptor fetch")?;
            self.get_device_descriptor(&slot)?
        };

        Ok((descriptor, self.get_configuration_blob_for_slot(slot_id)?))
    }

    fn get_configuration_blob_for_slot(
        &self,
        slot_id: u8,
    ) -> Result<ContiguousPages, &'static str> {
        let slot = self
            .ep0_runtime(slot_id)
            .ok_or("Unknown slot for config fetch")?;

        let mut header_buffer = self
            .dma_alloc_pages(1)
            .ok_or("Failed to allocate config header buffer")?;
        unsafe {
            core::ptr::write_bytes(
                header_buffer.as_vaddr() as *mut u8,
                0,
                crate::environment::PAGE_SIZE,
            )
        };
        self.control_transfer(
            &slot,
            0x80,
            USB_REQ_GET_DESCRIPTOR,
            (USB_DT_CONFIGURATION as u16) << 8,
            0,
            Some(&mut header_buffer),
            ConfigurationDescriptor::encoded_size() as u16,
        )?;
        let header =
            unsafe { read_unaligned(header_buffer.as_vaddr() as *const ConfigurationDescriptor) };
        self.get_configuration_blob(&slot, header.total_length)
    }

    fn configure_boot_hid_slot(&self, slot_id: u8) -> Result<bool, &'static str> {
        println!("[xHCI] Configuring boot HID for slot {}", slot_id);
        let (_descriptor, config_blob) = self.get_device_and_configuration_blob(slot_id)?;

        let boot = match self.parse_boot_interface(&config_blob) {
            Ok(boot) => boot,
            Err(_) => return Ok(false),
        };

        println!(
            "[xHCI] Slot {} boot interface: protocol={:?} ep={:#x} max_packet={} interval={} cfg={} if={}",
            slot_id,
            boot.protocol,
            boot.endpoint_address,
            boot.max_packet_size,
            boot.interval,
            boot.configuration_value,
            boot.interface_number
        );

        let interrupt_dci = Self::interrupt_dci(boot.endpoint_address);
        let interrupt_ring = DmaTrbRing::new_linked_aligned(64, self.dma_alignment())
            .ok_or("Failed to allocate interrupt ring")?;
        let interrupt_ring_dma_addr = self.dma_map_phys(
            interrupt_ring.physical_address(),
            interrupt_ring.dma_len(),
            dma_rw_flags(),
        )?;
        interrupt_ring.set_dma_address(interrupt_ring_dma_addr)?;
        let interrupt_buffer_pages = match boot.protocol {
            HidBootProtocol::Keyboard => {
                KeyboardBootReport::encoded_size().div_ceil(crate::environment::PAGE_SIZE)
            }
            HidBootProtocol::Mouse => {
                MouseBootReport::encoded_size().div_ceil(crate::environment::PAGE_SIZE)
            }
        };
        let interrupt_buffer = self
            .dma_alloc_pages(interrupt_buffer_pages)
            .ok_or("Failed to allocate interrupt buffer")?;
        let interrupt_buffer_mapping = self.dma_map_owned_pages(
            &interrupt_buffer,
            IommuMapFlags::WRITE | IommuMapFlags::COHERENT,
        )?;
        let input_pages = self
            .dma_alloc_pages(
                full_input_context_bytes(self.context_size).div_ceil(crate::environment::PAGE_SIZE),
            )
            .ok_or("Failed to allocate endpoint config context")?;
        let input_dma_mapping =
            self.dma_map_owned_pages(&input_pages, IommuMapFlags::READ | IommuMapFlags::COHERENT)?;

        unsafe {
            core::ptr::write_bytes(
                input_pages.as_vaddr() as *mut u8,
                0,
                input_pages.len() * crate::environment::PAGE_SIZE,
            );
            let input = InputContextBuffer::new(input_pages.as_vaddr(), self.context_size);
            let control = &mut *input.control_mut();
            control.add_slot_context();
            control.add_endpoint(interrupt_dci);

            let slots = self.slot_runtime.lock();
            let slot = slots
                .iter()
                .find(|slot| slot.usb_device.slot_id() == slot_id)
                .ok_or("Unknown slot for endpoint config")?;
            sync_pages_after_device_write(&slot.ep0.device_context);
            let device_speed = slot.usb_device.speed();
            let existing_ctx =
                DeviceContextBuffer::new(slot.ep0.device_context.as_vaddr(), self.context_size);
            let mut slot_ctx = core::ptr::read(existing_ctx.slot());
            slot_ctx.set_context_entries(context_entries_after_endpoint_add(
                slot_ctx.context_entries(),
                interrupt_dci,
            ));
            core::ptr::write(input.slot_mut(), slot_ctx);
            let xhci_interval = Self::xhci_interval(device_speed, boot.interval);
            let (_, ep_ctx) = InputContext::interrupt_endpoint_context(
                interrupt_dci,
                boot.max_packet_size,
                xhci_interval,
                interrupt_ring.dma_address() as u64,
                true,
            );
            core::ptr::write(input.endpoint_mut(interrupt_dci)?, ep_ctx);
        }
        sync_pages_for_device(&input_pages);
        interrupt_ring.sync_for_device();

        let event = self.send_command(Trb::configure_endpoint_command(
            input_dma_mapping.dma_addr().as_u64(),
            slot_id,
            false,
        ))?;
        if event.slot_id() != slot_id {
            return Err("Configure Endpoint completion slot mismatch");
        }

        self.ensure_slot_configuration(slot_id, boot.configuration_value)?;
        {
            let slot = self
                .ep0_runtime(slot_id)
                .ok_or("Unknown slot for boot protocol")?;
            self.control_transfer(
                &slot,
                0x21,
                USB_REQ_SET_PROTOCOL,
                0,
                boot.interface_number as u16,
                None,
                0,
            )?;
        }

        match boot.protocol {
            HidBootProtocol::Keyboard => self.attach_boot_keyboard(slot_id)?,
            HidBootProtocol::Mouse => self.attach_boot_mouse(slot_id)?,
        }

        {
            let mut slots = self.slot_runtime.lock();
            let slot = slots
                .iter_mut()
                .find(|slot| slot.usb_device.slot_id() == slot_id)
                .ok_or("Unknown slot for HID runtime update")?;
            slot.usb_device.set_state(UsbDeviceState::Configured);
            slot.interrupt_input_context = Some(input_pages);
            slot.interrupt_ring = Some(interrupt_ring);
            slot.interrupt_buffer = Some(interrupt_buffer);
            slot.interrupt_buffer_mapping = Some(interrupt_buffer_mapping);
            slot.interrupt_dci = Some(interrupt_dci);
            slot.interrupt_endpoint_address = Some(boot.endpoint_address);
            slot.interrupt_max_packet_size = Some(boot.max_packet_size);
        }

        self.submit_interrupt_in_transfer(slot_id)?;

        Ok(true)
    }

    fn configure_registered_interrupt_in_interfaces(
        &self,
        slot_id: u8,
    ) -> Result<usize, &'static str> {
        let drivers = DeviceManager::get_manager().usb_interrupt_in_drivers();
        if drivers.is_empty() {
            return Ok(0);
        }

        let (descriptor, config_blob) = self.get_device_and_configuration_blob(slot_id)?;
        let device = UsbDeviceIdentity {
            vendor_id: descriptor.vendor_id,
            product_id: descriptor.product_id,
            device_class: descriptor.device_class,
            device_subclass: descriptor.device_subclass,
            device_protocol: descriptor.device_protocol,
        };
        let endpoints = self.parse_registered_interrupt_in_endpoints(&config_blob)?;
        let (root_port_id, route_string) = self
            .slot_topology(slot_id)
            .ok_or("Unknown slot for registered USB interface topology")?;
        let location = UsbDeviceLocation {
            host_id: self.host_id.load(Ordering::Acquire),
            root_port_id,
            route_string,
        };
        let mut configured = 0usize;

        for endpoint in endpoints {
            let already_configured =
                self.slot_runtime
                    .lock()
                    .iter()
                    .find(|slot| slot.usb_device.slot_id() == slot_id)
                    .is_some_and(|slot| {
                        slot.interrupt_endpoint_address == Some(endpoint.endpoint_address)
                            || slot.usb_interrupt_in.iter().any(|runtime| {
                                runtime.endpoint_address == endpoint.endpoint_address
                            })
                    });
            if already_configured {
                continue;
            }

            let Some(driver) = drivers
                .iter()
                .find(|driver| driver.matches(&device, &endpoint))
                .cloned()
            else {
                continue;
            };

            self.configure_registered_interrupt_in_endpoint(
                slot_id, &device, location, endpoint, driver,
            )?;
            configured += 1;
        }

        Ok(configured)
    }

    fn configure_registered_interrupt_in_endpoint(
        &self,
        slot_id: u8,
        device: &UsbDeviceIdentity,
        location: UsbDeviceLocation,
        endpoint: UsbInterruptInEndpointInfo,
        driver: Arc<dyn UsbInterruptInDriver>,
    ) -> Result<(), &'static str> {
        let driver_name = driver.name();
        println!(
            "[xHCI] Slot {} driver {} claimed interrupt-IN ep={:#x} max_packet={} interval={} cfg={} if={}",
            slot_id,
            driver_name,
            endpoint.endpoint_address,
            endpoint.max_packet_size,
            endpoint.interval,
            endpoint.configuration_value,
            endpoint.interface_number,
        );

        let interrupt_dci = Self::interrupt_dci(endpoint.endpoint_address);
        let interrupt_ring = DmaTrbRing::new_linked_aligned(64, self.dma_alignment())
            .ok_or("Failed to allocate registered USB interrupt ring")?;
        let interrupt_ring_dma_addr = self.dma_map_phys(
            interrupt_ring.physical_address(),
            interrupt_ring.dma_len(),
            dma_rw_flags(),
        )?;
        interrupt_ring.set_dma_address(interrupt_ring_dma_addr)?;
        let interrupt_buffer = Arc::new(
            self.dma_alloc_pages(
                usize::from(endpoint.max_packet_size)
                    .div_ceil(crate::environment::PAGE_SIZE)
                    .max(1),
            )
            .ok_or("Failed to allocate registered USB interrupt buffer")?,
        );
        let interrupt_buffer_mapping = self.dma_map_owned_pages(
            interrupt_buffer.as_ref(),
            IommuMapFlags::WRITE | IommuMapFlags::COHERENT,
        )?;
        let input_pages = self
            .dma_alloc_pages(
                full_input_context_bytes(self.context_size).div_ceil(crate::environment::PAGE_SIZE),
            )
            .ok_or("Failed to allocate registered USB endpoint context")?;
        let input_dma_mapping =
            self.dma_map_owned_pages(&input_pages, IommuMapFlags::READ | IommuMapFlags::COHERENT)?;

        unsafe {
            core::ptr::write_bytes(
                input_pages.as_vaddr() as *mut u8,
                0,
                input_pages.len() * crate::environment::PAGE_SIZE,
            );
            let input = InputContextBuffer::new(input_pages.as_vaddr(), self.context_size);
            let control = &mut *input.control_mut();
            control.add_slot_context();
            control.add_endpoint(interrupt_dci);

            let slots = self.slot_runtime.lock();
            let slot = slots
                .iter()
                .find(|slot| slot.usb_device.slot_id() == slot_id)
                .ok_or("Unknown slot for registered USB endpoint config")?;
            sync_pages_after_device_write(&slot.ep0.device_context);
            let existing_ctx =
                DeviceContextBuffer::new(slot.ep0.device_context.as_vaddr(), self.context_size);
            let mut slot_ctx = core::ptr::read(existing_ctx.slot());
            slot_ctx.set_context_entries(context_entries_after_endpoint_add(
                slot_ctx.context_entries(),
                interrupt_dci,
            ));
            core::ptr::write(input.slot_mut(), slot_ctx);
            let interval = Self::xhci_interval(slot.usb_device.speed(), endpoint.interval);
            let (_, endpoint_ctx) = InputContext::interrupt_endpoint_context(
                interrupt_dci,
                endpoint.max_packet_size,
                interval,
                interrupt_ring.dma_address() as u64,
                true,
            );
            core::ptr::write(input.endpoint_mut(interrupt_dci)?, endpoint_ctx);
        }
        sync_pages_for_device(&input_pages);
        interrupt_ring.sync_for_device();

        let event = self.send_command(Trb::configure_endpoint_command(
            input_dma_mapping.dma_addr().as_u64(),
            slot_id,
            false,
        ))?;
        if event.slot_id() != slot_id {
            return Err("Registered USB Configure Endpoint slot mismatch");
        }

        self.ensure_slot_configuration(slot_id, endpoint.configuration_value)?;
        if endpoint.alternate_setting != 0 {
            let slot = self
                .ep0_runtime(slot_id)
                .ok_or("Unknown slot for registered USB alternate setting")?;
            self.control_transfer(
                &slot,
                0x01,
                USB_REQ_SET_INTERFACE,
                u16::from(endpoint.alternate_setting),
                u16::from(endpoint.interface_number),
                None,
                0,
            )?;
        }

        let handler = driver.bind(device, &endpoint, location)?;
        {
            let mut slots = self.slot_runtime.lock();
            let Some(slot) = slots
                .iter_mut()
                .find(|slot| slot.usb_device.slot_id() == slot_id)
            else {
                drop(slots);
                handler.disconnected();
                return Err("Unknown slot for registered USB runtime update");
            };
            slot.usb_device.set_state(UsbDeviceState::Configured);
            slot.usb_interrupt_in.push(UsbInterruptInRuntime {
                _input_context: input_pages,
                ring: interrupt_ring,
                buffer: interrupt_buffer,
                buffer_mapping: interrupt_buffer_mapping,
                dci: interrupt_dci,
                endpoint_address: endpoint.endpoint_address,
                max_packet_size: endpoint.max_packet_size,
                trb_dma: None,
                driver_name,
                handler,
                rejection_diagnostics: Arc::new(IrqSpinLock::new(
                    RejectedReportDiagnostics::default(),
                )),
            });
        }

        if let Err(error) = self.submit_registered_interrupt_in_transfer(slot_id, interrupt_dci) {
            let runtime = {
                let mut slots = self.slot_runtime.lock();
                slots
                    .iter_mut()
                    .find(|slot| slot.usb_device.slot_id() == slot_id)
                    .and_then(|slot| {
                        slot.usb_interrupt_in
                            .iter()
                            .position(|runtime| runtime.dci == interrupt_dci)
                            .map(|index| slot.usb_interrupt_in.remove(index))
                    })
            };
            if let Some(runtime) = runtime {
                runtime.handler.disconnected();
            }
            return Err(error);
        }

        Ok(())
    }

    fn configure_mass_storage_slot(self: &Arc<Self>, slot_id: u8) -> Result<bool, &'static str> {
        {
            let slots = self.slot_runtime.lock();
            let slot = slots
                .iter()
                .find(|slot| slot.usb_device.slot_id() == slot_id)
                .ok_or("Unknown slot for mass storage setup")?;
            if slot.storage.is_some() {
                return Ok(true);
            }
        }

        let config_blob = {
            let slot = self
                .ep0_runtime(slot_id)
                .ok_or("Unknown slot for storage config fetch")?;

            let mut header_buffer = self
                .dma_alloc_pages(1)
                .ok_or("Failed to allocate config header buffer")?;
            unsafe {
                core::ptr::write_bytes(
                    header_buffer.as_vaddr() as *mut u8,
                    0,
                    crate::environment::PAGE_SIZE,
                )
            };
            self.control_transfer(
                &slot,
                0x80,
                USB_REQ_GET_DESCRIPTOR,
                (USB_DT_CONFIGURATION as u16) << 8,
                0,
                Some(&mut header_buffer),
                ConfigurationDescriptor::encoded_size() as u16,
            )?;
            let header = unsafe {
                read_unaligned(header_buffer.as_vaddr() as *const ConfigurationDescriptor)
            };
            self.get_configuration_blob(&slot, header.total_length)?
        };

        let storage = match self.parse_mass_storage_interface(&config_blob) {
            Ok(storage) => storage,
            Err(_) => return Ok(false),
        };

        println!(
            "[xHCI] Slot {} mass storage interface: cfg={} if={} bulk_in={:#x}/{} bulk_out={:#x}/{}",
            slot_id,
            storage.configuration_value,
            storage.interface_number,
            storage.bulk_in_endpoint,
            storage.bulk_in_max_packet_size,
            storage.bulk_out_endpoint,
            storage.bulk_out_max_packet_size
        );

        self.ensure_slot_configuration(slot_id, storage.configuration_value)?;

        let bulk_in_dci = Self::endpoint_dci(storage.bulk_in_endpoint);
        let bulk_out_dci = Self::endpoint_dci(storage.bulk_out_endpoint);
        let max_dci = bulk_in_dci.max(bulk_out_dci);
        let bulk_in_ring = DmaTrbRing::new_linked_aligned(64, self.dma_alignment())
            .ok_or("Failed to allocate bulk IN ring")?;
        let bulk_out_ring = DmaTrbRing::new_linked_aligned(64, self.dma_alignment())
            .ok_or("Failed to allocate bulk OUT ring")?;
        let bulk_in_dma_addr = self.dma_map_phys(
            bulk_in_ring.physical_address(),
            bulk_in_ring.dma_len(),
            dma_rw_flags(),
        )?;
        bulk_in_ring.set_dma_address(bulk_in_dma_addr)?;
        let bulk_out_dma_addr = self.dma_map_phys(
            bulk_out_ring.physical_address(),
            bulk_out_ring.dma_len(),
            dma_rw_flags(),
        )?;
        bulk_out_ring.set_dma_address(bulk_out_dma_addr)?;
        let input_pages = self
            .dma_alloc_pages(
                full_input_context_bytes(self.context_size).div_ceil(crate::environment::PAGE_SIZE),
            )
            .ok_or("Failed to allocate mass storage endpoint context")?;
        let input_dma_mapping =
            self.dma_map_owned_pages(&input_pages, IommuMapFlags::READ | IommuMapFlags::COHERENT)?;

        unsafe {
            core::ptr::write_bytes(
                input_pages.as_vaddr() as *mut u8,
                0,
                input_pages.len() * crate::environment::PAGE_SIZE,
            );
            let input = InputContextBuffer::new(input_pages.as_vaddr(), self.context_size);
            let control = &mut *input.control_mut();
            control.add_slot_context();
            control.add_endpoint(bulk_in_dci);
            control.add_endpoint(bulk_out_dci);

            let slots = self.slot_runtime.lock();
            let slot = slots
                .iter()
                .find(|slot| slot.usb_device.slot_id() == slot_id)
                .ok_or("Unknown slot for mass storage endpoint config")?;
            sync_pages_after_device_write(&slot.ep0.device_context);
            let existing_ctx =
                DeviceContextBuffer::new(slot.ep0.device_context.as_vaddr(), self.context_size);
            let mut slot_ctx = core::ptr::read(existing_ctx.slot());
            slot_ctx.set_context_entries(context_entries_after_endpoint_add(
                slot_ctx.context_entries(),
                max_dci,
            ));
            core::ptr::write(input.slot_mut(), slot_ctx);

            let (_, bulk_in_ctx) = InputContext::bulk_endpoint_context(
                bulk_in_dci,
                storage.bulk_in_max_packet_size,
                bulk_in_ring.dma_address() as u64,
                true,
            );
            let (_, bulk_out_ctx) = InputContext::bulk_endpoint_context(
                bulk_out_dci,
                storage.bulk_out_max_packet_size,
                bulk_out_ring.dma_address() as u64,
                false,
            );
            core::ptr::write(input.endpoint_mut(bulk_in_dci)?, bulk_in_ctx);
            core::ptr::write(input.endpoint_mut(bulk_out_dci)?, bulk_out_ctx);
        }
        sync_pages_for_device(&input_pages);
        bulk_in_ring.sync_for_device();
        bulk_out_ring.sync_for_device();

        let event = self.send_command(Trb::configure_endpoint_command(
            input_dma_mapping.dma_addr().as_u64(),
            slot_id,
            false,
        ))?;
        if event.slot_id() != slot_id {
            return Err("Configure Endpoint completion slot mismatch");
        }

        {
            let mut slots = self.slot_runtime.lock();
            let slot = slots
                .iter_mut()
                .find(|slot| slot.usb_device.slot_id() == slot_id)
                .ok_or("Unknown slot for mass storage runtime update")?;
            slot.usb_device.set_state(UsbDeviceState::Configured);
            slot.storage = Some(MassStorageRuntime {
                input_context: input_pages,
                bulk_in: BulkEndpointRuntime {
                    endpoint_address: storage.bulk_in_endpoint,
                    dci: bulk_in_dci,
                    max_packet_size: storage.bulk_in_max_packet_size,
                    ring: bulk_in_ring,
                },
                bulk_out: BulkEndpointRuntime {
                    endpoint_address: storage.bulk_out_endpoint,
                    dci: bulk_out_dci,
                    max_packet_size: storage.bulk_out_max_packet_size,
                    ring: bulk_out_ring,
                },
            });
        }

        let block_device = Arc::new(UsbMassStorageBlockDevice::new(
            self.clone(),
            slot_id,
            storage.interface_number,
            storage.bulk_in_endpoint,
            storage.bulk_out_endpoint,
        ));
        block_device.initialize()?;
        let name = next_usb_block_device_name();
        DeviceManager::get_manager().register_device_with_name(name.clone(), block_device);
        println!("[usb-storage] registered {}", name);

        Ok(true)
    }

    #[cfg(feature = "network")]
    fn find_cdc_ncm_configuration(
        &self,
        slot: &Ep0Runtime,
        num_configurations: u8,
    ) -> Result<Option<CdcNcmInterfaceConfig>, &'static str> {
        for descriptor_index in 0..num_configurations {
            let blob = self.fetch_configuration_blob_at(slot, descriptor_index)?;
            // SAFETY: `blob` owns `len * PAGE_SIZE` contiguous, direct-mapped
            // bytes for the lifetime of the slice.
            let bytes = unsafe {
                core::slice::from_raw_parts(
                    blob.as_vaddr() as *const u8,
                    blob.len() * crate::environment::PAGE_SIZE,
                )
            };
            if let Ok(configuration) = parse_cdc_ncm_configuration(bytes) {
                return Ok(Some(configuration));
            }
        }
        Ok(None)
    }

    #[cfg(feature = "network")]
    fn read_cdc_ncm_parameters(
        &self,
        slot: &Ep0Runtime,
        control_interface: u8,
    ) -> Result<CdcNcmParameters, &'static str> {
        let bytes = self.control_transfer_bytes_in(
            slot,
            0xa1,
            USB_CDC_GET_NTB_PARAMETERS,
            0,
            u16::from(control_interface),
            28,
        )?;
        CdcNcmParameters::parse(&bytes)
    }

    #[cfg(feature = "network")]
    fn read_cdc_ncm_mac_address(
        &self,
        slot: &Ep0Runtime,
        configuration: CdcNcmInterfaceConfig,
    ) -> Result<MacAddress, &'static str> {
        let descriptor_mac = self
            .get_usb_string(slot, configuration.mac_string_index)
            .and_then(|value| parse_mac_address(&value));

        prefer_cdc_ncm_descriptor_mac(descriptor_mac, || {
            if configuration.network_capabilities & USB_CDC_NCM_NCAP_NET_ADDRESS == 0 {
                return Err("CDC-NCM device does not support GET_NET_ADDRESS");
            }

            let bytes = self.control_transfer_bytes_in(
                slot,
                0xa1,
                USB_CDC_GET_NET_ADDRESS,
                0,
                u16::from(configuration.control_interface),
                6,
            )?;
            if bytes.len() != 6 {
                return Err("CDC-NCM GET_NET_ADDRESS response has an invalid length");
            }

            let mut address = [0u8; 6];
            address.copy_from_slice(&bytes);
            validate_mac_address(address)
        })
    }

    fn control_transfer_bytes_in(
        &self,
        slot: &Ep0Runtime,
        request_type: u8,
        request: u8,
        value: u16,
        index: u16,
        length: u16,
    ) -> Result<Vec<u8>, &'static str> {
        let pages = usize::from(length)
            .max(1)
            .div_ceil(crate::environment::PAGE_SIZE);
        let mut buffer = self
            .dma_alloc_pages(pages)
            .ok_or("Failed to allocate USB control response")?;
        // SAFETY: `buffer` owns exactly `pages * PAGE_SIZE` writable bytes.
        unsafe {
            core::ptr::write_bytes(
                buffer.as_vaddr() as *mut u8,
                0,
                pages * crate::environment::PAGE_SIZE,
            );
        }
        let actual = self.control_transfer(
            slot,
            request_type,
            request,
            value,
            index,
            Some(&mut buffer),
            length,
        )?;
        // SAFETY: `actual` cannot exceed the requested `length`, which is no
        // greater than the allocated buffer capacity.
        let bytes = unsafe { core::slice::from_raw_parts(buffer.as_vaddr() as *const u8, actual) };
        Ok(bytes.to_vec())
    }

    fn control_transfer_bytes_out(
        &self,
        slot: &Ep0Runtime,
        request_type: u8,
        request: u8,
        value: u16,
        index: u16,
        bytes: &[u8],
    ) -> Result<(), &'static str> {
        if bytes.len() > u16::MAX as usize {
            return Err("USB control request payload is too large");
        }
        let pages = bytes.len().max(1).div_ceil(crate::environment::PAGE_SIZE);
        let mut buffer = self
            .dma_alloc_pages(pages)
            .ok_or("Failed to allocate USB control request")?;
        // SAFETY: `buffer` owns `pages * PAGE_SIZE` writable bytes, and
        // `pages` was calculated to contain every byte copied from `bytes`.
        unsafe {
            core::ptr::write_bytes(
                buffer.as_vaddr() as *mut u8,
                0,
                pages * crate::environment::PAGE_SIZE,
            );
            core::ptr::copy_nonoverlapping(
                bytes.as_ptr(),
                buffer.as_vaddr() as *mut u8,
                bytes.len(),
            );
        }
        self.control_transfer(
            slot,
            request_type,
            request,
            value,
            index,
            Some(&mut buffer),
            bytes.len() as u16,
        )?;
        Ok(())
    }

    fn get_usb_string(&self, slot: &Ep0Runtime, string_index: u8) -> Result<String, &'static str> {
        if string_index == 0 {
            return Err("USB string descriptor index is zero");
        }
        let languages = self.control_transfer_bytes_in(
            slot,
            0x80,
            USB_REQ_GET_DESCRIPTOR,
            (USB_DT_STRING as u16) << 8,
            0,
            255,
        )?;
        if languages.len() < 4 || languages[1] != USB_DT_STRING {
            return Err("USB device has no supported string language");
        }
        let language = u16::from_le_bytes([languages[2], languages[3]]);
        let descriptor = self.control_transfer_bytes_in(
            slot,
            0x80,
            USB_REQ_GET_DESCRIPTOR,
            ((USB_DT_STRING as u16) << 8) | u16::from(string_index),
            language,
            255,
        )?;
        if descriptor.len() < 2 || descriptor[1] != USB_DT_STRING {
            return Err("Invalid USB string descriptor");
        }
        let descriptor_length = usize::from(descriptor[0]);
        if descriptor_length < 2
            || descriptor_length > descriptor.len()
            || descriptor_length & 1 != 0
        {
            return Err("Malformed USB string descriptor");
        }

        let mut value = String::new();
        for unit in descriptor[2..descriptor_length].chunks_exact(2) {
            if unit[1] != 0 || !unit[0].is_ascii() {
                return Err("USB MAC string contains non-ASCII characters");
            }
            value.push(unit[0] as char);
        }
        Ok(value)
    }

    #[cfg(feature = "network")]
    fn configure_cdc_ncm_slot(&self, slot_id: u8) -> Result<bool, &'static str> {
        {
            let slots = self.slot_runtime.lock();
            let slot = slots
                .iter()
                .find(|slot| slot.usb_device.slot_id() == slot_id)
                .ok_or("Unknown slot for CDC-NCM setup")?;
            if slot.cdc_ncm.is_some() {
                return Ok(true);
            }
        }

        let (configuration, parameters, mac_address) = {
            let slot = self
                .ep0_runtime(slot_id)
                .ok_or("Unknown slot for CDC-NCM descriptor fetch")?;
            let descriptor = self.get_device_descriptor(&slot)?;
            let Some(configuration) =
                self.find_cdc_ncm_configuration(&slot, descriptor.num_configurations)?
            else {
                return Ok(false);
            };

            self.ensure_slot_configuration(slot_id, configuration.configuration_value)?;
            if configuration.data_alternate_setting != 0 {
                self.control_transfer(
                    &slot,
                    0x01,
                    USB_REQ_SET_INTERFACE,
                    0,
                    u16::from(configuration.data_interface),
                    None,
                    0,
                )?;
            }

            let parameters =
                self.read_cdc_ncm_parameters(&slot, configuration.control_interface)?;
            if parameters.formats_supported & USB_CDC_NCM_NTB32_SUPPORTED != 0 {
                self.control_transfer(
                    &slot,
                    0x21,
                    USB_CDC_SET_NTB_FORMAT,
                    USB_CDC_NCM_NTB16_FORMAT,
                    u16::from(configuration.control_interface),
                    None,
                    0,
                )?;
            }
            if configuration.network_capabilities & USB_CDC_NCM_NCAP_CRC_MODE != 0 {
                self.control_transfer(
                    &slot,
                    0x21,
                    USB_CDC_SET_CRC_MODE,
                    USB_CDC_NCM_CRC_NOT_APPENDED,
                    u16::from(configuration.control_interface),
                    None,
                    0,
                )?;
            }
            let receive_size = parameters.receive_size() as u32;
            let receive_size_bytes = ntb_input_size_payload(
                receive_size,
                (configuration.network_capabilities & USB_CDC_NCM_NCAP_NTB_INPUT_SIZE != 0)
                    .then_some(USB_CDC_NCM_MAX_RX_DATAGRAMS),
            );
            self.control_transfer_bytes_out(
                &slot,
                0x21,
                USB_CDC_SET_NTB_INPUT_SIZE,
                0,
                u16::from(configuration.control_interface),
                &receive_size_bytes,
            )?;
            if configuration.network_capabilities & USB_CDC_NCM_NCAP_MAX_DATAGRAM_SIZE != 0 {
                self.control_transfer_bytes_out(
                    &slot,
                    0x21,
                    USB_CDC_SET_MAX_DATAGRAM_SIZE,
                    0,
                    u16::from(configuration.control_interface),
                    &configuration.max_segment_size.to_le_bytes(),
                )?;
            }
            let mac_address = self.read_cdc_ncm_mac_address(&slot, configuration)?;
            (configuration, parameters, mac_address)
        };

        println!(
            "[usb-ncm] Slot {} cfg={} control_if={} data_if={}/alt{} bulk_in={:#x}/{} bulk_out={:#x}/{} rx_ntb={} rx_depth={} tx_ntb={} tx_depth={} mac={:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}",
            slot_id,
            configuration.configuration_value,
            configuration.control_interface,
            configuration.data_interface,
            configuration.data_alternate_setting,
            configuration.bulk_in_endpoint,
            configuration.bulk_in_max_packet_size,
            configuration.bulk_out_endpoint,
            configuration.bulk_out_max_packet_size,
            parameters.receive_size(),
            XHCI_CDC_NCM_RX_TRANSFER_DEPTH,
            parameters.transmit_size(),
            XHCI_CDC_NCM_TX_TRANSFER_DEPTH,
            mac_address.as_bytes()[0],
            mac_address.as_bytes()[1],
            mac_address.as_bytes()[2],
            mac_address.as_bytes()[3],
            mac_address.as_bytes()[4],
            mac_address.as_bytes()[5],
        );

        let bulk_in_dci = Self::endpoint_dci(configuration.bulk_in_endpoint);
        let bulk_out_dci = Self::endpoint_dci(configuration.bulk_out_endpoint);
        let notification_dci = Self::endpoint_dci(configuration.notification_endpoint);
        let max_dci = bulk_in_dci.max(bulk_out_dci).max(notification_dci);
        let notification_ring = DmaTrbRing::new_linked_aligned(64, self.dma_alignment())
            .ok_or("Failed to allocate CDC-NCM notification ring")?;
        let bulk_in_ring = DmaTrbRing::new_linked_aligned(64, self.dma_alignment())
            .ok_or("Failed to allocate CDC-NCM bulk IN ring")?;
        let bulk_out_ring = DmaTrbRing::new_linked_aligned(64, self.dma_alignment())
            .ok_or("Failed to allocate CDC-NCM bulk OUT ring")?;
        let notification_ring_mapping = self.dma_map_owned_phys(
            notification_ring.physical_address(),
            notification_ring.dma_len(),
            dma_rw_flags(),
        )?;
        notification_ring.set_dma_address(notification_ring_mapping.dma_addr().as_u64())?;
        let bulk_in_ring_mapping = self.dma_map_owned_phys(
            bulk_in_ring.physical_address(),
            bulk_in_ring.dma_len(),
            dma_rw_flags(),
        )?;
        bulk_in_ring.set_dma_address(bulk_in_ring_mapping.dma_addr().as_u64())?;
        let bulk_out_ring_mapping = self.dma_map_owned_phys(
            bulk_out_ring.physical_address(),
            bulk_out_ring.dma_len(),
            dma_rw_flags(),
        )?;
        bulk_out_ring.set_dma_address(bulk_out_ring_mapping.dma_addr().as_u64())?;

        let input_pages = self
            .dma_alloc_pages(
                full_input_context_bytes(self.context_size).div_ceil(crate::environment::PAGE_SIZE),
            )
            .ok_or("Failed to allocate CDC-NCM endpoint context")?;
        let input_dma_mapping =
            self.dma_map_owned_pages(&input_pages, IommuMapFlags::READ | IommuMapFlags::COHERENT)?;
        // SAFETY: `input_pages` owns the complete xHCI input-context region.
        // Context pointers below stay within that allocation, and all copied
        // contexts originate from the controller's live device context.
        unsafe {
            core::ptr::write_bytes(
                input_pages.as_vaddr() as *mut u8,
                0,
                input_pages.len() * crate::environment::PAGE_SIZE,
            );
            let input = InputContextBuffer::new(input_pages.as_vaddr(), self.context_size);
            let control = &mut *input.control_mut();
            control.add_slot_context();
            control.add_endpoint(notification_dci);
            control.add_endpoint(bulk_in_dci);
            control.add_endpoint(bulk_out_dci);

            let slots = self.slot_runtime.lock();
            let slot = slots
                .iter()
                .find(|slot| slot.usb_device.slot_id() == slot_id)
                .ok_or("Unknown slot for CDC-NCM endpoint config")?;
            sync_pages_after_device_write(&slot.ep0.device_context);
            let existing =
                DeviceContextBuffer::new(slot.ep0.device_context.as_vaddr(), self.context_size);
            let mut slot_context = core::ptr::read(existing.slot());
            slot_context.set_context_entries(context_entries_after_endpoint_add(
                slot_context.context_entries(),
                max_dci,
            ));
            core::ptr::write(input.slot_mut(), slot_context);

            let xhci_interval =
                Self::xhci_interval(slot.usb_device.speed(), configuration.notification_interval);
            let (_, notification_context) = InputContext::interrupt_endpoint_context(
                notification_dci,
                configuration.notification_max_packet_size,
                xhci_interval,
                notification_ring.dma_address() as u64,
                true,
            );
            let (_, bulk_in_context) = InputContext::bulk_endpoint_context(
                bulk_in_dci,
                configuration.bulk_in_max_packet_size,
                bulk_in_ring.dma_address() as u64,
                true,
            );
            let (_, bulk_out_context) = InputContext::bulk_endpoint_context(
                bulk_out_dci,
                configuration.bulk_out_max_packet_size,
                bulk_out_ring.dma_address() as u64,
                false,
            );
            core::ptr::write(input.endpoint_mut(notification_dci)?, notification_context);
            core::ptr::write(input.endpoint_mut(bulk_in_dci)?, bulk_in_context);
            core::ptr::write(input.endpoint_mut(bulk_out_dci)?, bulk_out_context);
        }
        sync_pages_for_device(&input_pages);
        notification_ring.sync_for_device();
        bulk_in_ring.sync_for_device();
        bulk_out_ring.sync_for_device();

        let event = self.send_command(Trb::configure_endpoint_command(
            input_dma_mapping.dma_addr().as_u64(),
            slot_id,
            false,
        ))?;
        if event.slot_id() != slot_id {
            return Err("CDC-NCM Configure Endpoint completion slot mismatch");
        }
        {
            let slot = self
                .ep0_runtime(slot_id)
                .ok_or("Unknown slot for CDC-NCM alternate setting")?;
            self.control_transfer(
                &slot,
                0x01,
                USB_REQ_SET_INTERFACE,
                u16::from(configuration.data_alternate_setting),
                u16::from(configuration.data_interface),
                None,
                0,
            )?;
        }

        let controller = self
            .self_weak
            .get()
            .cloned()
            .ok_or("xHCI controller self reference is unavailable")?;
        let interface_name = next_usb_network_device_name();
        let transport = Arc::new(XhciCdcNcmTransport {
            controller,
            slot_id,
            control_interface: configuration.control_interface,
            bulk_out_endpoint: configuration.bulk_out_endpoint,
            filter_supported: configuration.network_capabilities & USB_CDC_NCM_NCAP_ETH_FILTER != 0,
            operation_lock: Mutex::new(()),
        });
        let transport_trait: Arc<dyn CdcNcmTransport> = transport;
        let device = Arc::new(CdcNcmDevice::new(
            transport_trait,
            mac_address,
            usize::from(configuration.max_segment_size),
            parameters,
            usize::from(configuration.bulk_out_max_packet_size),
            interface_name.clone(),
        )?);

        let rx_transfer_size = parameters.receive_size();
        let rx_pages = rx_transfer_size.div_ceil(crate::environment::PAGE_SIZE);
        let mut rx_available = Vec::with_capacity(XHCI_CDC_NCM_RX_TRANSFER_DEPTH);
        for _ in 0..XHCI_CDC_NCM_RX_TRANSFER_DEPTH {
            let pages = self
                .dma_alloc_pages(rx_pages)
                .ok_or("Failed to allocate CDC-NCM receive buffer pool")?;
            let mapping =
                self.dma_map_owned_pages(&pages, IommuMapFlags::WRITE | IommuMapFlags::COHERENT)?;
            rx_available.push(CdcNcmDmaBuffer { mapping, pages });
        }
        let tx_transfer_size = parameters.transmit_size();
        let tx_pages = tx_transfer_size.div_ceil(crate::environment::PAGE_SIZE);
        let mut tx_available = Vec::with_capacity(XHCI_CDC_NCM_TX_TRANSFER_DEPTH);
        for _ in 0..XHCI_CDC_NCM_TX_TRANSFER_DEPTH {
            let pages = self
                .dma_alloc_pages(tx_pages)
                .ok_or("Failed to allocate CDC-NCM transmit buffer pool")?;
            let mapping =
                self.dma_map_owned_pages(&pages, IommuMapFlags::READ | IommuMapFlags::COHERENT)?;
            tx_available.push(CdcNcmDmaBuffer { mapping, pages });
        }
        let notification_pages = usize::from(configuration.notification_max_packet_size)
            .div_ceil(crate::environment::PAGE_SIZE);
        let notification_buffer = self
            .dma_alloc_pages(notification_pages)
            .ok_or("Failed to allocate CDC-NCM notification buffer")?;
        let notification_buffer_mapping = self.dma_map_owned_pages(
            &notification_buffer,
            IommuMapFlags::WRITE | IommuMapFlags::COHERENT,
        )?;
        {
            let mut slots = self.slot_runtime.lock();
            let slot = slots
                .iter_mut()
                .find(|slot| slot.usb_device.slot_id() == slot_id)
                .ok_or("Unknown slot for CDC-NCM runtime update")?;
            slot.usb_device.set_state(UsbDeviceState::Configured);
            slot.cdc_ncm = Some(CdcNcmRuntime {
                _ring_mappings: [
                    notification_ring_mapping,
                    bulk_in_ring_mapping,
                    bulk_out_ring_mapping,
                ],
                notification: InterruptEndpointRuntime {
                    dci: notification_dci,
                    max_packet_size: configuration.notification_max_packet_size,
                    ring: notification_ring,
                    buffer: notification_buffer,
                    buffer_mapping: notification_buffer_mapping,
                },
                bulk_in: BulkEndpointRuntime {
                    endpoint_address: configuration.bulk_in_endpoint,
                    dci: bulk_in_dci,
                    max_packet_size: configuration.bulk_in_max_packet_size,
                    ring: bulk_in_ring,
                },
                bulk_out: BulkEndpointRuntime {
                    endpoint_address: configuration.bulk_out_endpoint,
                    dci: bulk_out_dci,
                    max_packet_size: configuration.bulk_out_max_packet_size,
                    ring: bulk_out_ring,
                },
                rx_available,
                rx_in_flight: VecDeque::with_capacity(XHCI_CDC_NCM_RX_TRANSFER_DEPTH),
                rx_transfer_size,
                tx_available,
                tx_transfer_size,
                tx_queue: VecDeque::with_capacity(XHCI_CDC_NCM_TX_QUEUE_LIMIT),
                tx_preparing: 0,
                tx_in_flight: VecDeque::with_capacity(XHCI_CDC_NCM_TX_TRANSFER_DEPTH),
                device: device.clone(),
                device_id: None,
            });
        }

        self.submit_cdc_ncm_notification(slot_id)?;
        self.submit_cdc_ncm_rx(slot_id)?;
        device.register_interface()?;
        let registered: Arc<dyn Device> = device;
        let device_id = DeviceManager::get_manager()
            .register_device_with_name(interface_name.clone(), registered);
        {
            let mut slots = self.slot_runtime.lock();
            let runtime = slots
                .iter_mut()
                .find(|slot| slot.usb_device.slot_id() == slot_id)
                .and_then(|slot| slot.cdc_ncm.as_mut())
                .ok_or("CDC-NCM runtime disappeared during registration")?;
            runtime.device_id = Some(device_id);
        }
        println!("[usb-ncm] Registered interface {}", interface_name);
        Ok(true)
    }

    fn configure_known_classes(&self, slot_id: u8) {
        let ep0_usable = self
            .slot_runtime
            .lock()
            .iter()
            .find(|slot| slot.usb_device.slot_id() == slot_id)
            .map(|slot| slot.ep0.ep0_usable.load(Ordering::Acquire))
            .unwrap_or(false);
        if !ep0_usable {
            println!(
                "[xHCI] Slot {} class probing skipped because EP0 is unusable",
                slot_id
            );
            return;
        }
        let boot_hid_configured = match self.configure_boot_hid_slot(slot_id) {
            Ok(true) => {
                println!("[xHCI] Slot {} boot HID configured", slot_id);
                true
            }
            Ok(false) => {
                println!("[xHCI] Slot {} is not a boot HID device", slot_id);
                false
            }
            Err(error) => {
                println!("[xHCI] Slot {} HID setup failed: {}", slot_id, error);
                if error == EP0_RECOVERY_FAILED {
                    println!(
                        "[xHCI] Slot {} class probing stopped because EP0 recovery failed",
                        slot_id
                    );
                    return;
                }
                false
            }
        };

        let registered_interrupt_in_configured =
            match self.configure_registered_interrupt_in_interfaces(slot_id) {
                Ok(count) => {
                    if count != 0 {
                        println!(
                            "[xHCI] Slot {} configured {} registered interrupt-IN interface(s)",
                            slot_id, count
                        );
                    }
                    count != 0
                }
                Err(error) => {
                    println!(
                        "[xHCI] Slot {} registered interrupt-IN setup failed: {}",
                        slot_id, error
                    );
                    if error == EP0_RECOVERY_FAILED {
                        println!(
                            "[xHCI] Slot {} class probing stopped because EP0 recovery failed",
                            slot_id
                        );
                        return;
                    }
                    false
                }
            };

        if boot_hid_configured || registered_interrupt_in_configured {
            return;
        }

        match self.configure_hub_slot(slot_id) {
            Ok(true) => println!("[xHCI] Slot {} hub configured", slot_id),
            Ok(false) => {}
            Err(error) => {
                println!("[xHCI] Slot {} hub setup failed: {}", slot_id, error);
                if error == EP0_RECOVERY_FAILED {
                    println!(
                        "[xHCI] Slot {} class probing stopped because EP0 recovery failed",
                        slot_id
                    );
                    return;
                }
            }
        }

        #[cfg(feature = "network")]
        {
            match self.configure_cdc_ncm_slot(slot_id) {
                Ok(true) => println!("[xHCI] Slot {} CDC-NCM configured", slot_id),
                Ok(false) => {}
                Err(error) => println!("[xHCI] Slot {} CDC-NCM setup failed: {}", slot_id, error),
            }
        }
    }

    fn configure_hub_slot(&self, slot_id: u8) -> Result<bool, &'static str> {
        {
            let slots = self.slot_runtime.lock();
            let slot = slots
                .iter()
                .find(|slot| slot.usb_device.slot_id() == slot_id)
                .ok_or("Unknown slot for hub setup")?;
            if slot.hub.is_some() {
                return Ok(true);
            }
        }

        let descriptor = {
            let ep0 = self
                .ep0_runtime(slot_id)
                .ok_or("Unknown slot for hub descriptor fetch")?;
            self.get_device_descriptor(&ep0)?
        };
        let config_blob = {
            let ep0 = self
                .ep0_runtime(slot_id)
                .ok_or("Unknown slot for hub config fetch")?;
            self.fetch_configuration_blob(&ep0)?
        };

        let device_class = descriptor.device_class;
        let device_protocol = descriptor.device_protocol;
        let hub_interface = match self.parse_hub_interface(&config_blob) {
            Ok(interface) => interface,
            Err(error) if device_class == USB_CLASS_HUB => {
                println!(
                    "[xHCI] Slot {} hub interface not found in config: {}",
                    slot_id, error
                );
                return Err(error);
            }
            Err(_) => return Ok(false),
        };
        let (slot_speed, hub_depth) = {
            let slots = self.slot_runtime.lock();
            let slot = slots
                .iter()
                .find(|slot| slot.usb_device.slot_id() == slot_id)
                .ok_or("Unknown slot for hub speed fetch")?;
            (slot.usb_device.speed(), slot.route_depth)
        };
        let is_superspeed_hub = matches!(slot_speed, UsbSpeed::Super | UsbSpeed::SuperPlus)
            || device_protocol == USB_HUB_PROTOCOL_SUPERSPEED
            || hub_interface.protocol == USB_HUB_PROTOCOL_SUPERSPEED;

        self.ensure_slot_configuration(slot_id, hub_interface.configuration_value)?;
        {
            let ep0 = self
                .ep0_runtime(slot_id)
                .ok_or("Unknown slot for hub alternate setting")?;
            if hub_interface.alternate_setting != 0 {
                self.control_transfer(
                    &ep0,
                    0x01,
                    USB_REQ_SET_INTERFACE,
                    hub_interface.alternate_setting as u16,
                    hub_interface.interface_number as u16,
                    None,
                    0,
                )?;
            }
        }
        if is_superspeed_hub {
            self.set_hub_depth(slot_id, hub_depth)?;
        }

        let hub_descriptor = {
            let ep0 = self
                .ep0_runtime(slot_id)
                .ok_or("Unknown slot for hub descriptor fetch")?;
            self.get_hub_descriptor(&ep0, is_superspeed_hub)?
        };
        let num_ports = hub_descriptor.num_ports;
        if num_ports == 0 {
            return Err("Hub reports zero downstream ports");
        }
        let multi_tt = device_protocol == 2 || hub_interface.protocol == 2;
        let power_good_time_us =
            (hub_descriptor.power_on_to_power_good as u64 * 2_000).max(USB_HUB_POWER_RECOVERY_US);

        println!(
            "[xHCI] Slot {} hub: ports={} superspeed={} multi_tt={} power_good_us={} cfg={} if={} alt={} ep={:#x}/{} interval={}",
            slot_id,
            num_ports,
            is_superspeed_hub,
            multi_tt,
            power_good_time_us,
            hub_interface.configuration_value,
            hub_interface.interface_number,
            hub_interface.alternate_setting,
            hub_interface.endpoint_address,
            hub_interface.max_packet_size,
            hub_interface.interval
        );

        self.configure_hub_context(slot_id, num_ports, multi_tt)?;
        self.configure_hub_interrupt_endpoint(slot_id, hub_interface)?;

        {
            let mut slots = self.slot_runtime.lock();
            let slot = slots
                .iter_mut()
                .find(|slot| slot.usb_device.slot_id() == slot_id)
                .ok_or("Unknown slot for hub runtime update")?;
            slot.usb_device.set_state(UsbDeviceState::Configured);
            slot.hub = Some(HubRuntime {
                route_string: slot.route_string,
                depth: slot.route_depth,
                num_ports,
                multi_tt,
                is_superspeed: is_superspeed_hub,
                power_good_time_us,
            });
        }

        self.submit_interrupt_in_transfer(slot_id)?;
        self.power_hub_ports(slot_id)?;
        let discovered = self.enumerate_hub_ports(slot_id, true)?;
        if discovered != 0 {
            println!(
                "[xHCI] Slot {} hub enumerated {} downstream device(s)",
                slot_id, discovered
            );
        }

        Ok(true)
    }

    fn configure_hub_interrupt_endpoint(
        &self,
        slot_id: u8,
        interface: HubInterfaceConfig,
    ) -> Result<(), &'static str> {
        let interrupt_dci = Self::interrupt_dci(interface.endpoint_address);
        if interrupt_dci <= EP0_DCI {
            return Err("Hub interrupt endpoint address is invalid");
        }

        let interrupt_ring = DmaTrbRing::new_linked_aligned(64, self.dma_alignment())
            .ok_or("Failed to allocate hub interrupt ring")?;
        let interrupt_ring_dma_addr = self.dma_map_phys(
            interrupt_ring.physical_address(),
            interrupt_ring.dma_len(),
            dma_rw_flags(),
        )?;
        interrupt_ring.set_dma_address(interrupt_ring_dma_addr)?;
        let interrupt_buffer = self
            .dma_alloc_pages(
                usize::from(interface.max_packet_size)
                    .div_ceil(crate::environment::PAGE_SIZE)
                    .max(1),
            )
            .ok_or("Failed to allocate hub interrupt buffer")?;
        let interrupt_buffer_mapping = self.dma_map_owned_pages(
            &interrupt_buffer,
            IommuMapFlags::WRITE | IommuMapFlags::COHERENT,
        )?;
        let input_pages = self
            .dma_alloc_pages(
                full_input_context_bytes(self.context_size).div_ceil(crate::environment::PAGE_SIZE),
            )
            .ok_or("Failed to allocate hub endpoint config context")?;
        let input_dma_mapping =
            self.dma_map_owned_pages(&input_pages, IommuMapFlags::READ | IommuMapFlags::COHERENT)?;

        unsafe {
            core::ptr::write_bytes(
                input_pages.as_vaddr() as *mut u8,
                0,
                input_pages.len() * crate::environment::PAGE_SIZE,
            );
            let input = InputContextBuffer::new(input_pages.as_vaddr(), self.context_size);
            let control = &mut *input.control_mut();
            control.add_slot_context();
            control.add_endpoint(interrupt_dci);

            let slots = self.slot_runtime.lock();
            let slot = slots
                .iter()
                .find(|slot| slot.usb_device.slot_id() == slot_id)
                .ok_or("Unknown slot for hub endpoint config")?;
            sync_pages_after_device_write(&slot.ep0.device_context);
            let existing_ctx =
                DeviceContextBuffer::new(slot.ep0.device_context.as_vaddr(), self.context_size);
            let mut slot_ctx = core::ptr::read(existing_ctx.slot());
            slot_ctx.set_context_entries(context_entries_after_endpoint_add(
                slot_ctx.context_entries(),
                interrupt_dci,
            ));
            core::ptr::write(input.slot_mut(), slot_ctx);
            let interval = Self::xhci_interval(slot.usb_device.speed(), interface.interval);
            let (_, endpoint_ctx) = InputContext::interrupt_endpoint_context(
                interrupt_dci,
                interface.max_packet_size,
                interval,
                interrupt_ring.dma_address() as u64,
                true,
            );
            core::ptr::write(input.endpoint_mut(interrupt_dci)?, endpoint_ctx);
        }
        sync_pages_for_device(&input_pages);
        interrupt_ring.sync_for_device();

        let event = self.send_command(Trb::configure_endpoint_command(
            input_dma_mapping.dma_addr().as_u64(),
            slot_id,
            false,
        ))?;
        if event.slot_id() != slot_id {
            return Err("Hub Configure Endpoint completion slot mismatch");
        }

        let mut slots = self.slot_runtime.lock();
        let slot = slots
            .iter_mut()
            .find(|slot| slot.usb_device.slot_id() == slot_id)
            .ok_or("Unknown slot for hub interrupt runtime update")?;
        slot.interrupt_input_context = Some(input_pages);
        slot.interrupt_ring = Some(interrupt_ring);
        slot.interrupt_buffer = Some(interrupt_buffer);
        slot.interrupt_buffer_mapping = Some(interrupt_buffer_mapping);
        slot.interrupt_dci = Some(interrupt_dci);
        slot.interrupt_endpoint_address = Some(interface.endpoint_address);
        slot.interrupt_max_packet_size = Some(interface.max_packet_size);
        Ok(())
    }

    fn configure_hub_context(
        &self,
        slot_id: u8,
        num_ports: u8,
        multi_tt: bool,
    ) -> Result<(), &'static str> {
        let input_pages = self
            .dma_alloc_pages(
                full_input_context_bytes(self.context_size).div_ceil(crate::environment::PAGE_SIZE),
            )
            .ok_or("Failed to allocate hub context")?;
        let input_dma_mapping =
            self.dma_map_owned_pages(&input_pages, IommuMapFlags::READ | IommuMapFlags::COHERENT)?;

        unsafe {
            core::ptr::write_bytes(
                input_pages.as_vaddr() as *mut u8,
                0,
                input_pages.len() * crate::environment::PAGE_SIZE,
            );
            let input = InputContextBuffer::new(input_pages.as_vaddr(), self.context_size);
            let control = &mut *input.control_mut();
            control.add_slot_context();

            let slots = self.slot_runtime.lock();
            let slot = slots
                .iter()
                .find(|slot| slot.usb_device.slot_id() == slot_id)
                .ok_or("Unknown slot for hub context config")?;
            sync_pages_after_device_write(&slot.ep0.device_context);
            let existing_ctx =
                DeviceContextBuffer::new(slot.ep0.device_context.as_vaddr(), self.context_size);
            let mut slot_ctx = core::ptr::read(existing_ctx.slot());
            slot_ctx.set_hub(true);
            slot_ctx.set_multi_tt(multi_tt);
            slot_ctx.set_num_ports(num_ports);
            slot_ctx.set_context_entries(context_entries_after_endpoint_add(
                slot_ctx.context_entries(),
                EP0_DCI,
            ));
            core::ptr::write(input.slot_mut(), slot_ctx);
        }
        sync_pages_for_device(&input_pages);

        let event = self.send_command(Trb::configure_endpoint_command(
            input_dma_mapping.dma_addr().as_u64(),
            slot_id,
            false,
        ))?;
        if event.slot_id() != slot_id {
            return Err("Configure Endpoint completion slot mismatch");
        }

        Ok(())
    }

    fn set_hub_depth(&self, slot_id: u8, depth: u8) -> Result<(), &'static str> {
        let ep0 = self.ep0_runtime(slot_id).ok_or("Unknown hub slot")?;
        self.control_transfer(&ep0, 0x20, USB_HUB_REQ_SET_DEPTH, depth as u16, 0, None, 0)?;
        Ok(())
    }

    fn power_hub_ports(&self, slot_id: u8) -> Result<(), &'static str> {
        let (num_ports, power_good_time_us) = {
            let slots = self.slot_runtime.lock();
            let slot = slots
                .iter()
                .find(|slot| slot.usb_device.slot_id() == slot_id)
                .ok_or("Unknown hub slot")?;
            let hub = slot.hub.ok_or("Slot is not a hub")?;
            (hub.num_ports, hub.power_good_time_us)
        };

        for port in 1..=num_ports {
            self.hub_set_port_feature(slot_id, port, USB_HUB_FEATURE_PORT_POWER)?;
        }
        crate::time::udelay(power_good_time_us);
        Ok(())
    }

    fn enumerate_hub_ports(&self, slot_id: u8, initial: bool) -> Result<usize, &'static str> {
        let (hub, root_port_id, parent_speed) = {
            let slots = self.slot_runtime.lock();
            let slot = slots
                .iter()
                .find(|slot| slot.usb_device.slot_id() == slot_id)
                .ok_or("Unknown hub slot")?;
            (
                slot.hub.ok_or("Slot is not a hub")?,
                slot.usb_device.port_id(),
                slot.usb_device.speed(),
            )
        };
        let mut discovered = 0usize;

        for port in 1..=hub.num_ports {
            let result = (|| -> Result<bool, &'static str> {
                let status = self.hub_get_port_status(slot_id, port)?;
                self.log_hub_port_status(slot_id, port, status, hub.is_superspeed);
                self.clear_hub_port_changes(slot_id, port, status, hub.is_superspeed)?;
                if !status.connected() {
                    self.remove_disconnected_hub_port(
                        root_port_id,
                        hub.route_string,
                        hub.depth,
                        port,
                    );
                    return Ok(false);
                }
                if hub.depth >= USB_HUB_ROUTE_DEPTH_MAX || port > 15 {
                    println!(
                        "[xHCI] Slot {} hub port {} route depth unsupported",
                        slot_id, port
                    );
                    return Ok(false);
                }

                // xHCI Route String contains only downstream hub-port nibbles; the root
                // hub port is carried separately in the Slot Context Root Hub Port Number.
                let child_route = hub.route_string | ((port as u32) << (hub.depth as u32 * 4));
                let child_depth = hub.depth + 1;
                let child_exists = self.slot_runtime.lock().iter().any(|slot| {
                    slot.usb_device.port_id() == root_port_id
                        && slot.route_string == child_route
                        && slot.route_depth == child_depth
                });
                if child_exists && status.enabled() && !status.connection_changed() {
                    return Ok(false);
                }
                if child_exists {
                    self.remove_disconnected_hub_port(
                        root_port_id,
                        hub.route_string,
                        hub.depth,
                        port,
                    );
                }

                // Our own port reset also wakes the hub worker. Only a physical
                // transition (or the initial scan) starts a new enumeration.
                if !initial && !child_exists && !status.connection_changed() {
                    return Ok(false);
                }
                let status = self.reset_hub_port(slot_id, port)?;
                self.log_hub_port_status(slot_id, port, status, hub.is_superspeed);
                if !status.enabled() {
                    println!(
                        "[xHCI] Slot {} hub port {} reset did not enable port",
                        slot_id, port
                    );
                    return Ok(false);
                }

                let speed = status.speed(hub.is_superspeed);
                let tt_hub_slot_id = if matches!(parent_speed, UsbSpeed::High)
                    && matches!(speed, UsbSpeed::Low | UsbSpeed::Full)
                {
                    Some(slot_id)
                } else {
                    None
                };

                println!(
                    "[xHCI] Slot {} hub port {} connected, speed {:?}, route={:#x}",
                    slot_id, port, speed, child_route
                );
                let slot_runtime = self.address_device(
                    root_port_id,
                    speed,
                    child_route,
                    child_depth,
                    tt_hub_slot_id,
                    port,
                )?;
                let child_slot_id = slot_runtime.usb_device.slot_id();
                self.devices.lock().push(slot_runtime.usb_device);
                self.slot_runtime.lock().push(slot_runtime);
                self.configure_known_classes(child_slot_id);
                Ok(true)
            })();
            match result {
                Ok(true) => discovered += 1,
                Ok(false) => {}
                Err(error) => println!(
                    "[xHCI] Hub {} port {} enumeration failed: {}",
                    slot_id, port, error
                ),
            }
        }

        Ok(discovered)
    }

    fn clear_hub_port_changes(
        &self,
        slot_id: u8,
        port: u8,
        status: HubPortStatus,
        hub_is_superspeed: bool,
    ) -> Result<(), &'static str> {
        if status.connection_changed() {
            self.hub_clear_port_feature(slot_id, port, USB_HUB_FEATURE_C_PORT_CONNECTION)?;
        }
        if status.enable_changed() {
            self.hub_clear_port_feature(slot_id, port, USB_HUB_FEATURE_C_PORT_ENABLE)?;
        }
        if status.reset_complete_changed() {
            self.hub_clear_port_feature(slot_id, port, USB_HUB_FEATURE_C_PORT_RESET)?;
        }
        if hub_is_superspeed && status.bh_reset_changed() {
            self.hub_clear_port_feature(slot_id, port, USB_HUB_FEATURE_C_BH_PORT_RESET)?;
        }
        if hub_is_superspeed && status.link_state_changed() {
            self.hub_clear_port_feature(slot_id, port, USB_HUB_FEATURE_C_PORT_LINK_STATE)?;
        }
        Ok(())
    }

    fn reset_hub_port(&self, slot_id: u8, port: u8) -> Result<HubPortStatus, &'static str> {
        let is_superspeed = {
            let slots = self.slot_runtime.lock();
            let slot = slots
                .iter()
                .find(|slot| slot.usb_device.slot_id() == slot_id)
                .ok_or("Unknown hub slot")?;
            slot.hub.ok_or("Slot is not a hub")?.is_superspeed
        };
        self.hub_set_port_feature(slot_id, port, USB_HUB_FEATURE_PORT_RESET)?;
        let started_us = crate::time::current_time();
        let deadline = started_us + USB_HUB_PORT_RESET_TIMEOUT_US;
        let mut last_status = self.hub_get_port_status(slot_id, port)?;
        while crate::time::current_time() < deadline {
            let status = self.hub_get_port_status(slot_id, port)?;
            last_status = status;
            if status.reset_complete_changed() {
                self.hub_clear_port_feature(slot_id, port, USB_HUB_FEATURE_C_PORT_RESET)?;
                if is_superspeed {
                    let _ =
                        self.hub_clear_port_feature(slot_id, port, USB_HUB_FEATURE_C_BH_PORT_RESET);
                    let _ = self.hub_clear_port_feature(
                        slot_id,
                        port,
                        USB_HUB_FEATURE_C_PORT_LINK_STATE,
                    );
                }
                cooperative_delay_us(PORT_RESET_RECOVERY_US);
                return Ok(status);
            }
            relax_completion_wait(started_us, Some(deadline));
        }

        self.log_hub_port_status(slot_id, port, last_status, is_superspeed);
        Err("Timeout waiting for hub port reset")
    }

    fn hub_set_port_feature(
        &self,
        slot_id: u8,
        port: u8,
        feature: u16,
    ) -> Result<(), &'static str> {
        let ep0 = self.ep0_runtime(slot_id).ok_or("Unknown hub slot")?;
        self.control_transfer(
            &ep0,
            0x23,
            USB_REQ_SET_FEATURE,
            feature,
            port as u16,
            None,
            0,
        )?;
        Ok(())
    }

    fn hub_clear_port_feature(
        &self,
        slot_id: u8,
        port: u8,
        feature: u16,
    ) -> Result<(), &'static str> {
        let ep0 = self.ep0_runtime(slot_id).ok_or("Unknown hub slot")?;
        self.control_transfer(
            &ep0,
            0x23,
            USB_REQ_CLEAR_FEATURE,
            feature,
            port as u16,
            None,
            0,
        )?;
        Ok(())
    }

    fn hub_get_port_status(&self, slot_id: u8, port: u8) -> Result<HubPortStatus, &'static str> {
        let mut buffer = self
            .dma_alloc_pages(1)
            .ok_or("Failed to allocate hub port status buffer")?;
        unsafe {
            core::ptr::write_bytes(
                buffer.as_vaddr() as *mut u8,
                0,
                crate::environment::PAGE_SIZE,
            )
        };
        let ep0 = self.ep0_runtime(slot_id).ok_or("Unknown hub slot")?;
        self.control_transfer(
            &ep0,
            0xa3,
            USB_REQ_GET_STATUS,
            0,
            port as u16,
            Some(&mut buffer),
            4,
        )?;

        let bytes = unsafe { core::slice::from_raw_parts(buffer.as_vaddr() as *const u8, 4) };
        Ok(HubPortStatus {
            status: u16::from_le_bytes([bytes[0], bytes[1]]),
            change: u16::from_le_bytes([bytes[2], bytes[3]]),
        })
    }

    fn log_hub_port_status(
        &self,
        slot_id: u8,
        port: u8,
        status: HubPortStatus,
        hub_is_superspeed: bool,
    ) {
        println!(
            "[xHCI] Slot {} hub port {} status={:#06x} change={:#06x} connected={} enabled={} c_connection={} c_reset={} speed={:?}",
            slot_id,
            port,
            status.status,
            status.change,
            status.connected(),
            status.enabled(),
            status.connection_changed(),
            status.reset_complete_changed(),
            status.speed(hub_is_superspeed)
        );
    }

    fn get_device_descriptor(&self, slot: &Ep0Runtime) -> Result<DeviceDescriptor, &'static str> {
        let mut buffer = self
            .dma_alloc_pages(1)
            .ok_or("Failed to allocate device descriptor buffer")?;
        unsafe {
            core::ptr::write_bytes(
                buffer.as_vaddr() as *mut u8,
                0,
                crate::environment::PAGE_SIZE,
            )
        };
        if matches!(slot.speed, UsbSpeed::Low | UsbSpeed::Full)
            && !slot.ep0_mps_negotiated.load(Ordering::Acquire)
        {
            // Full-speed devices may use 8, 16, 32, or 64-byte EP0 packets.
            // Request only the descriptor prefix while the Address Device
            // context still carries the safe 8-byte default, then update A1
            // with Evaluate Context before requesting all 18 bytes.
            self.control_transfer(
                slot,
                0x80,
                USB_REQ_GET_DESCRIPTOR,
                (USB_DT_DEVICE as u16) << 8,
                0,
                Some(&mut buffer),
                8,
            )?;
            let descriptor_length = unsafe { read_volatile(buffer.as_vaddr() as *const u8) };
            let descriptor_type = unsafe { read_volatile((buffer.as_vaddr() + 1) as *const u8) };
            let reported_max_packet =
                unsafe { read_volatile((buffer.as_vaddr() + 7) as *const u8) };
            let valid_descriptor = descriptor_length as usize == DeviceDescriptor::encoded_size()
                && descriptor_type == USB_DT_DEVICE;
            let valid_max_packet = valid_descriptor
                && match slot.speed {
                    UsbSpeed::Low => reported_max_packet == 8,
                    UsbSpeed::Full => matches!(reported_max_packet, 8 | 16 | 32 | 64),
                    _ => true,
                };
            if !valid_max_packet {
                println!(
                    "[xHCI] Invalid initial device descriptor: slot={} speed={:?} length={} type={} max_packet={}",
                    slot.slot_id,
                    slot.speed,
                    descriptor_length,
                    descriptor_type,
                    reported_max_packet
                );
                slot.ep0_usable.store(false, Ordering::Release);
                return Err(EP0_RECOVERY_FAILED);
            }
            if usize::from(reported_max_packet) != slot.ep0_max_packet_size.load(Ordering::Acquire)
            {
                if let Err(error) =
                    self.update_ep0_max_packet_size(slot, u16::from(reported_max_packet))
                {
                    println!(
                        "[xHCI] EP0 max packet Evaluate Context failed: slot={} error={}",
                        slot.slot_id, error
                    );
                    slot.ep0_usable.store(false, Ordering::Release);
                    return Err(EP0_RECOVERY_FAILED);
                }
            }
            slot.ep0_mps_negotiated.store(true, Ordering::Release);
        }

        self.control_transfer(
            slot,
            0x80,
            USB_REQ_GET_DESCRIPTOR,
            (USB_DT_DEVICE as u16) << 8,
            0,
            Some(&mut buffer),
            DeviceDescriptor::encoded_size() as u16,
        )?;
        let descriptor = unsafe { read_unaligned(buffer.as_vaddr() as *const DeviceDescriptor) };
        self.log_device_descriptor(slot.slot_id, &descriptor);
        Ok(descriptor)
    }

    fn fetch_configuration_blob(&self, slot: &Ep0Runtime) -> Result<ContiguousPages, &'static str> {
        self.fetch_configuration_blob_at(slot, 0)
    }

    fn fetch_configuration_blob_at(
        &self,
        slot: &Ep0Runtime,
        descriptor_index: u8,
    ) -> Result<ContiguousPages, &'static str> {
        let mut header_buffer = self
            .dma_alloc_pages(1)
            .ok_or("Failed to allocate config header buffer")?;
        unsafe {
            core::ptr::write_bytes(
                header_buffer.as_vaddr() as *mut u8,
                0,
                crate::environment::PAGE_SIZE,
            )
        };
        self.control_transfer(
            slot,
            0x80,
            USB_REQ_GET_DESCRIPTOR,
            ((USB_DT_CONFIGURATION as u16) << 8) | u16::from(descriptor_index),
            0,
            Some(&mut header_buffer),
            ConfigurationDescriptor::encoded_size() as u16,
        )?;
        let header =
            unsafe { read_unaligned(header_buffer.as_vaddr() as *const ConfigurationDescriptor) };
        self.get_configuration_blob_at(slot, descriptor_index, header.total_length)
    }

    fn get_configuration_blob(
        &self,
        slot: &Ep0Runtime,
        total_length: u16,
    ) -> Result<ContiguousPages, &'static str> {
        self.get_configuration_blob_at(slot, 0, total_length)
    }

    fn get_configuration_blob_at(
        &self,
        slot: &Ep0Runtime,
        descriptor_index: u8,
        total_length: u16,
    ) -> Result<ContiguousPages, &'static str> {
        let minimum = ConfigurationDescriptor::encoded_size() as u16;
        if total_length < minimum {
            println!(
                "[xHCI] Invalid configuration descriptor total_length={}",
                total_length
            );
            return Err("Invalid config descriptor length");
        }
        let pages = (total_length as usize).div_ceil(crate::environment::PAGE_SIZE);
        let mut buffer = self
            .dma_alloc_pages(pages)
            .ok_or("Failed to allocate config buffer")?;
        unsafe {
            core::ptr::write_bytes(
                buffer.as_vaddr() as *mut u8,
                0,
                pages * crate::environment::PAGE_SIZE,
            )
        };
        self.control_transfer(
            slot,
            0x80,
            USB_REQ_GET_DESCRIPTOR,
            ((USB_DT_CONFIGURATION as u16) << 8) | u16::from(descriptor_index),
            0,
            Some(&mut buffer),
            total_length,
        )?;
        self.log_configuration_blob(slot.slot_id, &buffer, total_length);
        Ok(buffer)
    }

    fn get_hub_descriptor(
        &self,
        slot: &Ep0Runtime,
        is_superspeed: bool,
    ) -> Result<HubDescriptor, &'static str> {
        let mut buffer = self
            .dma_alloc_pages(1)
            .ok_or("Failed to allocate hub descriptor buffer")?;
        unsafe {
            core::ptr::write_bytes(
                buffer.as_vaddr() as *mut u8,
                0,
                crate::environment::PAGE_SIZE,
            )
        };
        let requested_descriptor_type = if is_superspeed {
            USB_DT_SS_HUB
        } else {
            USB_DT_HUB
        };
        let descriptor_size = if is_superspeed {
            USB_DT_SS_HUB_SIZE
        } else {
            HubDescriptor::encoded_size()
        };
        self.control_transfer(
            slot,
            0xa0,
            USB_REQ_GET_DESCRIPTOR,
            (requested_descriptor_type as u16) << 8,
            0,
            Some(&mut buffer),
            descriptor_size as u16,
        )?;
        let descriptor = unsafe { read_unaligned(buffer.as_vaddr() as *const HubDescriptor) };
        let length = descriptor.length;
        let descriptor_type = descriptor.descriptor_type;
        let num_ports = descriptor.num_ports;
        let characteristics = descriptor.characteristics;
        let power_on_to_power_good = descriptor.power_on_to_power_good;
        let controller_current = descriptor.controller_current;
        println!(
            "[xHCI] Slot {} hub descriptor: len={} type={:#04x} ports={} characteristics={:#06x} pgood={} current={}",
            slot.slot_id,
            length,
            descriptor_type,
            num_ports,
            characteristics,
            power_on_to_power_good,
            controller_current
        );
        if descriptor.descriptor_type != requested_descriptor_type || length < descriptor_size as u8
        {
            return Err("Invalid hub descriptor");
        }

        Ok(descriptor)
    }

    fn log_device_descriptor(&self, slot_id: u8, descriptor: &DeviceDescriptor) {
        let vendor_id = descriptor.vendor_id;
        let product_id = descriptor.product_id;
        let device_version = descriptor.device_version;
        let device_class = descriptor.device_class;
        let device_subclass = descriptor.device_subclass;
        let device_protocol = descriptor.device_protocol;
        let max_packet_size0 = descriptor.max_packet_size0;
        let num_configurations = descriptor.num_configurations;
        let ep0_max_packet_bytes = self
            .slot_runtime
            .lock()
            .iter()
            .find(|slot| slot.usb_device.slot_id() == slot_id)
            .map(|slot| slot.ep0.ep0_max_packet_size.load(Ordering::Acquire))
            .unwrap_or(0);
        println!(
            "[xHCI] Slot {} device descriptor: vid={:#06x} pid={:#06x} bcdDevice={:#06x} class={:#04x} subclass={:#04x} protocol={:#04x} ep0_mps_raw={} ep0_mps_bytes={} configs={}",
            slot_id,
            vendor_id,
            product_id,
            device_version,
            device_class,
            device_subclass,
            device_protocol,
            max_packet_size0,
            ep0_max_packet_bytes,
            num_configurations
        );
    }

    fn log_configuration_blob(&self, slot_id: u8, blob: &ContiguousPages, total_length: u16) {
        if !XHCI_VERBOSE_TRACE {
            return;
        }

        let total = (total_length as usize).min(blob.len() * crate::environment::PAGE_SIZE);
        let base = blob.as_vaddr();
        let mut offset = 0usize;

        println!(
            "[xHCI] Slot {} configuration descriptor total_length={}",
            slot_id, total_length
        );

        while offset + size_of::<DescriptorHeader>() <= total {
            let header = unsafe { read_unaligned((base + offset) as *const DescriptorHeader) };
            if header.length == 0 || offset + header.length as usize > total {
                println!(
                    "[xHCI] Slot {} descriptor parse stopped: offset={} len={} type={:#04x}",
                    slot_id, offset, header.length, header.descriptor_type
                );
                break;
            }

            match header.descriptor_type {
                USB_DT_CONFIGURATION
                    if header.length as usize >= ConfigurationDescriptor::encoded_size() =>
                {
                    let cfg = unsafe {
                        read_unaligned((base + offset) as *const ConfigurationDescriptor)
                    };
                    let configuration_value = cfg.configuration_value;
                    let num_interfaces = cfg.num_interfaces;
                    let attributes = cfg.attributes;
                    let max_power = cfg.max_power;
                    println!(
                        "[xHCI] Slot {} config: value={} interfaces={} attributes={:#04x} max_power={}",
                        slot_id, configuration_value, num_interfaces, attributes, max_power
                    );
                }
                USB_DT_INTERFACE
                    if header.length as usize >= InterfaceDescriptor::encoded_size() =>
                {
                    let interface =
                        unsafe { read_unaligned((base + offset) as *const InterfaceDescriptor) };
                    let interface_number = interface.interface_number;
                    let alternate_setting = interface.alternate_setting;
                    let num_endpoints = interface.num_endpoints;
                    let interface_class = interface.interface_class;
                    let interface_subclass = interface.interface_subclass;
                    let interface_protocol = interface.interface_protocol;
                    println!(
                        "[xHCI] Slot {} interface: number={} alt={} endpoints={} class={:#04x} subclass={:#04x} protocol={:#04x}",
                        slot_id,
                        interface_number,
                        alternate_setting,
                        num_endpoints,
                        interface_class,
                        interface_subclass,
                        interface_protocol
                    );
                }
                USB_DT_ENDPOINT if header.length as usize >= EndpointDescriptor::encoded_size() => {
                    let endpoint =
                        unsafe { read_unaligned((base + offset) as *const EndpointDescriptor) };
                    let endpoint_address = endpoint.endpoint_address;
                    let attributes = endpoint.attributes;
                    let max_packet_size = endpoint.max_packet_size;
                    let interval = endpoint.interval;
                    println!(
                        "[xHCI] Slot {} endpoint: addr={:#04x} attributes={:#04x} max_packet={} interval={}",
                        slot_id, endpoint_address, attributes, max_packet_size, interval
                    );
                }
                _ => {
                    println!(
                        "[xHCI] Slot {} descriptor: offset={} len={} type={:#04x}",
                        slot_id, offset, header.length, header.descriptor_type
                    );
                }
            }

            offset += header.length as usize;
        }
    }

    fn parse_hub_interface(
        &self,
        blob: &ContiguousPages,
    ) -> Result<HubInterfaceConfig, &'static str> {
        let total = blob.len() * crate::environment::PAGE_SIZE;
        let base = blob.as_vaddr();
        let mut offset = 0usize;
        let mut current_config = 0u8;
        let mut current_interface: Option<(u8, u8, u8)> = None;
        let mut selected: Option<HubInterfaceConfig> = None;

        while offset + size_of::<DescriptorHeader>() <= total {
            let header = unsafe { read_unaligned((base + offset) as *const DescriptorHeader) };
            if header.length == 0 {
                break;
            }

            match header.descriptor_type {
                USB_DT_CONFIGURATION
                    if header.length as usize >= ConfigurationDescriptor::encoded_size() =>
                {
                    let cfg = unsafe {
                        read_unaligned((base + offset) as *const ConfigurationDescriptor)
                    };
                    current_config = cfg.configuration_value;
                }
                USB_DT_INTERFACE
                    if header.length as usize >= InterfaceDescriptor::encoded_size() =>
                {
                    let interface =
                        unsafe { read_unaligned((base + offset) as *const InterfaceDescriptor) };
                    current_interface = (interface.interface_class == USB_CLASS_HUB).then_some((
                        interface.interface_number,
                        interface.alternate_setting,
                        interface.interface_protocol,
                    ));
                }
                USB_DT_ENDPOINT if header.length as usize >= EndpointDescriptor::encoded_size() => {
                    if let Some((interface_number, alternate_setting, protocol)) = current_interface
                    {
                        let endpoint =
                            unsafe { read_unaligned((base + offset) as *const EndpointDescriptor) };
                        if endpoint.attributes & 0x3 == USB_ENDPOINT_XFER_INT
                            && endpoint.endpoint_address & 0x80 != 0
                            && endpoint.max_packet_size != 0
                        {
                            let candidate = HubInterfaceConfig {
                                configuration_value: current_config,
                                interface_number,
                                alternate_setting,
                                protocol,
                                endpoint_address: endpoint.endpoint_address,
                                max_packet_size: endpoint.max_packet_size,
                                interval: endpoint.interval,
                            };
                            if selected
                                .map(|current| candidate.protocol > current.protocol)
                                .unwrap_or(true)
                            {
                                selected = Some(candidate);
                            }
                        }
                    }
                }
                _ => {}
            }

            offset += header.length as usize;
        }

        selected.ok_or("No USB hub interrupt interface found")
    }

    fn parse_boot_interface(
        &self,
        blob: &ContiguousPages,
    ) -> Result<BootInterfaceConfig, &'static str> {
        let total = blob.len() * crate::environment::PAGE_SIZE;
        let base = blob.as_vaddr();
        let mut offset = 0usize;
        let mut current_config = 0u8;
        let mut current_interface: Option<(u8, HidBootProtocol)> = None;

        while offset + size_of::<DescriptorHeader>() <= total {
            let header = unsafe { read_unaligned((base + offset) as *const DescriptorHeader) };
            if header.length == 0 {
                break;
            }

            match header.descriptor_type {
                USB_DT_CONFIGURATION
                    if header.length as usize >= ConfigurationDescriptor::encoded_size() =>
                {
                    let cfg = unsafe {
                        read_unaligned((base + offset) as *const ConfigurationDescriptor)
                    };
                    current_config = cfg.configuration_value;
                }
                USB_DT_INTERFACE
                    if header.length as usize >= InterfaceDescriptor::encoded_size() =>
                {
                    let interface =
                        unsafe { read_unaligned((base + offset) as *const InterfaceDescriptor) };
                    current_interface = boot_protocol_for_interface(
                        interface.interface_subclass,
                        interface.interface_protocol,
                    )
                    .map(|protocol| (interface.interface_number, protocol));
                }
                USB_DT_ENDPOINT if header.length as usize >= EndpointDescriptor::encoded_size() => {
                    if let Some((interface_number, protocol)) = current_interface {
                        let endpoint =
                            unsafe { read_unaligned((base + offset) as *const EndpointDescriptor) };
                        if endpoint.attributes & 0x3 == USB_ENDPOINT_XFER_INT
                            && (endpoint.endpoint_address & 0x80) != 0
                        {
                            return Ok(BootInterfaceConfig {
                                protocol,
                                configuration_value: current_config,
                                interface_number,
                                endpoint_address: endpoint.endpoint_address,
                                max_packet_size: endpoint.max_packet_size,
                                interval: endpoint.interval,
                            });
                        }
                    }
                }
                _ => {}
            }

            offset += header.length as usize;
        }

        Err("No HID boot interface found")
    }

    fn parse_registered_interrupt_in_endpoints(
        &self,
        blob: &ContiguousPages,
    ) -> Result<Vec<UsbInterruptInEndpointInfo>, &'static str> {
        let total = blob.len() * crate::environment::PAGE_SIZE;
        let base = blob.as_vaddr();
        let mut offset = 0usize;
        let mut current_config = 0u8;
        let mut current_interface: Option<(u8, u8, u8, u8, u8)> = None;
        let mut endpoints = Vec::new();

        while offset + size_of::<DescriptorHeader>() <= total {
            let header = unsafe { read_unaligned((base + offset) as *const DescriptorHeader) };
            if header.length == 0 || offset + header.length as usize > total {
                break;
            }

            match header.descriptor_type {
                USB_DT_CONFIGURATION
                    if header.length as usize >= ConfigurationDescriptor::encoded_size() =>
                {
                    let config = unsafe {
                        read_unaligned((base + offset) as *const ConfigurationDescriptor)
                    };
                    current_config = config.configuration_value;
                }
                USB_DT_INTERFACE
                    if header.length as usize >= InterfaceDescriptor::encoded_size() =>
                {
                    let interface =
                        unsafe { read_unaligned((base + offset) as *const InterfaceDescriptor) };
                    current_interface = Some((
                        interface.interface_number,
                        interface.alternate_setting,
                        interface.interface_class,
                        interface.interface_subclass,
                        interface.interface_protocol,
                    ));
                }
                USB_DT_ENDPOINT if header.length as usize >= EndpointDescriptor::encoded_size() => {
                    if let Some((
                        interface_number,
                        alternate_setting,
                        interface_class,
                        interface_subclass,
                        interface_protocol,
                    )) = current_interface
                    {
                        let endpoint =
                            unsafe { read_unaligned((base + offset) as *const EndpointDescriptor) };
                        if endpoint.attributes & 0x3 == USB_ENDPOINT_XFER_INT
                            && endpoint.endpoint_address & 0x80 != 0
                            && endpoint.max_packet_size != 0
                        {
                            endpoints.push(UsbInterruptInEndpointInfo {
                                configuration_value: current_config,
                                interface_number,
                                alternate_setting,
                                interface_class,
                                interface_subclass,
                                interface_protocol,
                                endpoint_address: endpoint.endpoint_address,
                                max_packet_size: endpoint.max_packet_size,
                                interval: endpoint.interval,
                            });
                        }
                    }
                }
                _ => {}
            }

            offset += header.length as usize;
        }

        Ok(endpoints)
    }

    fn parse_mass_storage_interface(
        &self,
        blob: &ContiguousPages,
    ) -> Result<MassStorageInterfaceConfig, &'static str> {
        let total = blob.len() * crate::environment::PAGE_SIZE;
        let base = blob.as_vaddr();
        let mut offset = 0usize;
        let mut current_config = 0u8;
        let mut current_interface: Option<u8> = None;
        let mut bulk_in: Option<(u8, u16)> = None;
        let mut bulk_out: Option<(u8, u16)> = None;

        while offset + size_of::<DescriptorHeader>() <= total {
            let header = unsafe { read_unaligned((base + offset) as *const DescriptorHeader) };
            if header.length == 0 {
                break;
            }

            match header.descriptor_type {
                USB_DT_CONFIGURATION
                    if header.length as usize >= ConfigurationDescriptor::encoded_size() =>
                {
                    let cfg = unsafe {
                        read_unaligned((base + offset) as *const ConfigurationDescriptor)
                    };
                    current_config = cfg.configuration_value;
                }
                USB_DT_INTERFACE
                    if header.length as usize >= InterfaceDescriptor::encoded_size() =>
                {
                    let interface =
                        unsafe { read_unaligned((base + offset) as *const InterfaceDescriptor) };
                    let is_msc = interface.interface_class == USB_CLASS_MASS_STORAGE
                        && interface.interface_subclass == USB_MSC_SUBCLASS_SCSI
                        && interface.interface_protocol == USB_MSC_PROTOCOL_BULK_ONLY;
                    current_interface = is_msc.then_some(interface.interface_number);
                    bulk_in = None;
                    bulk_out = None;
                }
                USB_DT_ENDPOINT if header.length as usize >= EndpointDescriptor::encoded_size() => {
                    if let Some(interface_number) = current_interface {
                        let endpoint =
                            unsafe { read_unaligned((base + offset) as *const EndpointDescriptor) };
                        if endpoint.attributes & 0x3 == USB_ENDPOINT_XFER_BULK {
                            let endpoint_address = endpoint.endpoint_address;
                            let max_packet_size = endpoint.max_packet_size;
                            if endpoint_address & 0x80 != 0 {
                                bulk_in = Some((endpoint_address, max_packet_size));
                            } else {
                                bulk_out = Some((endpoint_address, max_packet_size));
                            }

                            if let (
                                Some((bulk_in_endpoint, bulk_in_max_packet_size)),
                                Some((bulk_out_endpoint, bulk_out_max_packet_size)),
                            ) = (bulk_in, bulk_out)
                            {
                                return Ok(MassStorageInterfaceConfig {
                                    configuration_value: current_config,
                                    interface_number,
                                    bulk_in_endpoint,
                                    bulk_in_max_packet_size,
                                    bulk_out_endpoint,
                                    bulk_out_max_packet_size,
                                });
                            }
                        }
                    }
                }
                _ => {}
            }

            offset += header.length as usize;
        }

        Err("No USB mass storage bulk-only interface found")
    }

    fn interrupt_dci(endpoint_address: u8) -> u8 {
        Self::endpoint_dci(endpoint_address)
    }

    fn endpoint_dci(endpoint_address: u8) -> u8 {
        let ep_num = endpoint_address & 0x0f;
        if endpoint_address & 0x80 != 0 {
            ep_num * 2 + 1
        } else {
            ep_num * 2
        }
    }

    fn xhci_interval(speed: UsbSpeed, b_interval: u8) -> u8 {
        match speed {
            UsbSpeed::High | UsbSpeed::Super | UsbSpeed::SuperPlus => {
                b_interval.saturating_sub(1).clamp(0, 15)
            }
            UsbSpeed::Full | UsbSpeed::Low => {
                if b_interval == 0 {
                    0
                } else {
                    let ms = b_interval as u32;
                    let frames_125us = ms * 8;
                    (32u32 - frames_125us.leading_zeros()).clamp(0, 15) as u8
                }
            }
        }
    }

    pub fn enumerate_ports(&self) -> Result<usize, &'static str> {
        let mut discovered = 0usize;
        for port_id in 1..=self.max_ports {
            let portsc = self.read_portsc(port_id);
            let status = PortStatus::from_portsc(portsc);
            self.log_port_status(port_id, portsc);
            self.clear_port_change_bits(port_id, portsc);
            if !status.connected {
                self.remove_disconnected_root_port(port_id);
                continue;
            }
            if self
                .devices
                .lock()
                .iter()
                .any(|device| device.port_id() == port_id)
            {
                continue;
            }
            let status = self.reset_port(port_id)?;
            let speed = status.speed();
            println!("[xHCI] Port {} reset complete, speed {:?}", port_id, speed);
            let slot_runtime = match self.address_device(port_id, speed, 0, 0, None, 0) {
                Ok(slot) => slot,
                Err(error) => {
                    println!("[xHCI] Root port {} enumeration failed: {}", port_id, error);
                    continue;
                }
            };
            let slot_id = slot_runtime.usb_device.slot_id();
            self.devices.lock().push(slot_runtime.usb_device);
            self.slot_runtime.lock().push(slot_runtime);
            self.configure_known_classes(slot_id);
            discovered += 1;
        }
        Ok(discovered)
    }

    fn remove_disconnected_root_port(&self, port_id: u8) {
        let slots_to_disable: Vec<(u8, u8)> = self
            .slot_runtime
            .lock()
            .iter()
            .filter(|slot| slot.usb_device.port_id() == port_id)
            .map(|slot| (slot.route_depth, slot.usb_device.slot_id()))
            .collect();
        self.disable_and_remove_slots(slots_to_disable);
    }

    fn remove_disconnected_hub_port(
        &self,
        root_port_id: u8,
        hub_route: u32,
        hub_depth: u8,
        port: u8,
    ) {
        if port == 0 || port > 15 || hub_depth >= USB_HUB_ROUTE_DEPTH_MAX {
            return;
        }
        let child_depth = hub_depth + 1;
        let child_route = hub_route | (u32::from(port) << (u32::from(hub_depth) * 4));
        let prefix_bits = u32::from(child_depth) * 4;
        let prefix_mask = (1u32 << prefix_bits) - 1;
        let slots_to_disable = self
            .slot_runtime
            .lock()
            .iter()
            .filter(|slot| {
                slot.usb_device.port_id() == root_port_id
                    && slot.route_depth >= child_depth
                    && slot.route_string & prefix_mask == child_route
            })
            .map(|slot| (slot.route_depth, slot.usb_device.slot_id()))
            .collect();
        self.disable_and_remove_slots(slots_to_disable);
    }

    fn disable_and_remove_slots(&self, mut slots_to_disable: Vec<(u8, u8)>) {
        slots_to_disable.sort_unstable_by(|left, right| right.cmp(left));
        if slots_to_disable.is_empty() {
            return;
        }

        #[cfg(feature = "network")]
        {
            let slots = self.slot_runtime.lock();
            for (_, slot_id) in &slots_to_disable {
                if let Some(ncm) = slots
                    .iter()
                    .find(|slot| slot.usb_device.slot_id() == *slot_id)
                    .and_then(|slot| slot.cdc_ncm.as_ref())
                {
                    ncm.device.disconnect();
                }
            }
        }

        for (_, slot_id) in slots_to_disable {
            if let Err(error) = self.send_command(Trb::disable_slot_command(slot_id)) {
                println!(
                    "[xHCI] Failed to disable disconnected slot {}: {}",
                    slot_id, error
                );
                continue;
            }

            self.clear_slot_context(slot_id);
            self.pending_events
                .lock()
                .retain(|event| event.slot_id() != slot_id);
            let runtime = {
                let mut slots = self.slot_runtime.lock();
                slots
                    .iter()
                    .position(|slot| slot.usb_device.slot_id() == slot_id)
                    .map(|index| slots.remove(index))
            };
            self.devices
                .lock()
                .retain(|device| device.slot_id() != slot_id);

            if let Some(mut runtime) = runtime {
                let root_port_id = runtime.usb_device.port_id();
                let route_string = runtime.route_string;
                if let Some(hid) = runtime.hid.as_mut() {
                    match hid {
                        HidDeviceState::Keyboard(keyboard) => {
                            keyboard.handle_report(KeyboardBootReport::default());
                        }
                        HidDeviceState::Mouse(mouse) => {
                            mouse.handle_report(MouseBootReport::default());
                        }
                    }
                }
                if let (Some(hid), Some(device_id)) =
                    (runtime.hid.take(), runtime.hid_device_id.take())
                {
                    self.retained_hid_devices.lock().push(RetainedHidDevice {
                        root_port_id,
                        route_string,
                        state: hid,
                        device_id,
                    });
                }

                for interface in runtime.usb_interrupt_in.drain(..) {
                    interface.handler.disconnected();
                }

                #[cfg(feature = "network")]
                {
                    if let Some(ncm) = runtime.cdc_ncm.take() {
                        let name = ncm.device.registered_interface_name();
                        crate::network::get_network_manager().unregister_interface(name);
                        if let Some(layer) =
                            crate::network::get_network_manager().get_layer("ethernet")
                            && let Some(ethernet) = layer
                                .as_any()
                                .downcast_ref::<crate::network::ethernet::EthernetLayer>(
                            )
                        {
                            ethernet.unregister_interface(name);
                        }
                        if let Some(device_id) = ncm.device_id {
                            DeviceManager::get_manager().unregister_device(device_id);
                        }
                        println!("[usb-ncm] Unregistered disconnected interface {}", name);
                    }
                }
                println!("[xHCI] Removed disconnected slot {}", slot_id);
            }
        }
    }

    pub fn devices(&self) -> Vec<UsbDevice> {
        self.devices.lock().clone()
    }

    fn bulk_transfer(
        &self,
        slot_id: u8,
        endpoint_address: u8,
        buffer: &mut ContiguousPages,
        length: usize,
    ) -> Result<usize, &'static str> {
        let deadline = crate::time::current_time() + XHCI_TRANSFER_TIMEOUT_US;
        self.bulk_transfer_until(slot_id, endpoint_address, buffer, length, deadline)
    }

    fn bulk_transfer_until(
        &self,
        slot_id: u8,
        endpoint_address: u8,
        buffer: &mut ContiguousPages,
        length: usize,
        deadline: u64,
    ) -> Result<usize, &'static str> {
        if crate::time::current_time() >= deadline {
            return Err("Timeout waiting for transfer event");
        }

        if length > USB_BULK_MAX_TRANSFER {
            return Err("USB bulk transfer too large");
        }
        let buffer_capacity = buffer
            .len()
            .checked_mul(crate::environment::PAGE_SIZE)
            .ok_or("USB bulk DMA buffer size overflow")?;
        if length > buffer_capacity {
            return Err("USB bulk transfer exceeds its DMA buffer");
        }

        let dci = Self::endpoint_dci(endpoint_address);
        let direction_in;
        let dma_mapping;
        let trb_dma;
        let recovery_dequeue_pointer;
        {
            let slots = self.slot_runtime.lock();
            let slot = slots
                .iter()
                .find(|slot| slot.usb_device.slot_id() == slot_id)
                .ok_or("Unknown slot for bulk transfer")?;
            let endpoint = slot.storage.as_ref().and_then(|storage| {
                let _context_paddr = storage.input_context.as_paddr();
                if storage.bulk_in.endpoint_address == endpoint_address {
                    Some(&storage.bulk_in)
                } else if storage.bulk_out.endpoint_address == endpoint_address {
                    Some(&storage.bulk_out)
                } else {
                    None
                }
            });
            #[cfg(feature = "network")]
            let endpoint = endpoint.or_else(|| {
                slot.cdc_ncm.as_ref().and_then(|ncm| {
                    if ncm.bulk_in.endpoint_address == endpoint_address {
                        Some(&ncm.bulk_in)
                    } else if ncm.bulk_out.endpoint_address == endpoint_address {
                        Some(&ncm.bulk_out)
                    } else {
                        None
                    }
                })
            });
            let endpoint = endpoint.ok_or("Bulk endpoint not configured for slot")?;
            if endpoint.dci != dci {
                return Err("Bulk endpoint DCI mismatch");
            }
            let _max_packet_size = endpoint.max_packet_size;
            let ring = &endpoint.ring;

            direction_in = endpoint_address & 0x80 != 0;
            let flags = if direction_in {
                IommuMapFlags::WRITE | IommuMapFlags::COHERENT
            } else {
                IommuMapFlags::READ | IommuMapFlags::COHERENT
            };
            if direction_in {
                Self::poison_buffer_prefix_for_trace(buffer, length);
                sync_pages_before_device_write(buffer);
            } else {
                sync_pages_for_device(buffer);
            }
            dma_mapping = self.dma_map_owned_pages(buffer, flags)?;
            let trb = if direction_in {
                Trb::normal_transfer_in(dma_mapping.dma_addr().as_u64(), length as u32)
            } else {
                Trb::normal_transfer(dma_mapping.dma_addr().as_u64(), length as u32)
            };
            let trb_index = ring.enqueue(trb)?;
            trb_dma = ring.dma_address() + (trb_index * size_of::<Trb>()) as u64;
            recovery_dequeue_pointer = transfer_ring_dequeue_pointer(
                ring.dma_address(),
                ring.current_producer_index(),
                ring.cycle_state(),
            );
            if XHCI_VERBOSE_TRACE {
                println!(
                    "[xHCI] Bulk submit: slot={} ep_addr={:#x} dci={} dir={} len={} buffer_dma={:#x} ring_dma={:#x} trb_index={}",
                    slot_id,
                    endpoint_address,
                    dci,
                    if direction_in { "in" } else { "out" },
                    length,
                    dma_mapping.dma_addr().as_u64(),
                    ring.dma_address(),
                    trb_index
                );
            }
        }

        self.ring_endpoint_doorbell(slot_id, dci);
        let completion = match self.wait_for_transfer_event_until(
            slot_id,
            dci,
            trb_dma,
            trb_dma,
            recovery_dequeue_pointer,
            deadline,
        ) {
            Ok(completion) => completion,
            Err(error) if error == "Timeout waiting for transfer event" => {
                println!(
                    "[xHCI] Bulk transfer timed out; stopping endpoint before releasing DMA: slot={} dci={}",
                    slot_id, dci
                );
                if let Err(recovery_error) =
                    self.recover_timed_out_endpoint(slot_id, dci, recovery_dequeue_pointer)
                {
                    panic!(
                        "xHCI: cannot safely release timed-out bulk DMA buffer: {}",
                        recovery_error
                    );
                }
                if direction_in {
                    sync_pages_after_device_write(buffer);
                    Self::log_buffer_prefix("Bulk IN timeout buffer", buffer, length);
                }
                return Err(error);
            }
            Err(error) => {
                if direction_in {
                    sync_pages_after_device_write(buffer);
                }
                return Err(error);
            }
        };
        if direction_in {
            sync_pages_after_device_write(buffer);
        }
        Ok(length.saturating_sub(completion.remaining_length()))
    }

    fn attach_mass_storage_devices(self: &Arc<Self>) {
        let slot_ids: Vec<u8> = self
            .slot_runtime
            .lock()
            .iter()
            .map(|slot| slot.usb_device.slot_id())
            .collect();
        for slot_id in slot_ids {
            match self.configure_mass_storage_slot(slot_id) {
                Ok(true) => println!("[xHCI] Slot {} mass storage configured", slot_id),
                Ok(false) => {}
                Err(error) => {
                    println!(
                        "[xHCI] Slot {} mass storage setup failed: {}",
                        slot_id, error
                    )
                }
            }
        }
    }

    #[cfg(feature = "network")]
    fn submit_cdc_ncm_rx(&self, slot_id: u8) -> Result<(), &'static str> {
        let (dci, submitted, first_error) = {
            let mut slots = self.slot_runtime.lock();
            let slot = slots
                .iter_mut()
                .find(|slot| slot.usb_device.slot_id() == slot_id)
                .ok_or("Unknown slot for CDC-NCM receive")?;
            let ncm = slot
                .cdc_ncm
                .as_mut()
                .ok_or("CDC-NCM runtime is not configured")?;
            let dci = ncm.bulk_in.dci;
            let mut submitted = 0usize;
            let mut first_error = None;
            while ncm.rx_in_flight.len() < XHCI_CDC_NCM_RX_TRANSFER_DEPTH {
                let Some(buffer) = ncm.rx_available.pop() else {
                    break;
                };
                sync_pages_before_device_write(&buffer.pages);
                match ncm.bulk_in.ring.enqueue(Trb::normal_transfer_in(
                    buffer.mapping.dma_addr().as_u64(),
                    ncm.rx_transfer_size as u32,
                )) {
                    Ok(trb_index) => {
                        let trb_dma =
                            ncm.bulk_in.ring.dma_address() + (trb_index * size_of::<Trb>()) as u64;
                        ncm.rx_in_flight
                            .push_back(InFlightCdcNcmRx { buffer, trb_dma });
                        submitted += 1;
                    }
                    Err(error) => {
                        ncm.rx_available.push(buffer);
                        first_error = Some(error);
                        break;
                    }
                }
            }
            (dci, submitted, first_error)
        };
        if submitted != 0 {
            self.ring_endpoint_doorbell(slot_id, dci);
        }
        first_error.map_or(Ok(()), Err)
    }

    #[cfg(feature = "network")]
    fn submit_cdc_ncm_notification(&self, slot_id: u8) -> Result<(), &'static str> {
        let dci;
        {
            let slots = self.slot_runtime.lock();
            let slot = slots
                .iter()
                .find(|slot| slot.usb_device.slot_id() == slot_id)
                .ok_or("Unknown slot for CDC-NCM notification")?;
            let ncm = slot
                .cdc_ncm
                .as_ref()
                .ok_or("CDC-NCM runtime is not configured")?;
            let notification = &ncm.notification;
            dci = notification.dci;
            sync_pages_before_device_write(&notification.buffer);
            notification.ring.enqueue(Trb::normal_transfer_in(
                notification.buffer_mapping.dma_addr().as_u64(),
                u32::from(notification.max_packet_size),
            ))?;
        }
        self.ring_endpoint_doorbell(slot_id, dci);
        Ok(())
    }

    fn ep0_runtime(&self, slot_id: u8) -> Option<Arc<Ep0Runtime>> {
        self.slot_runtime
            .lock()
            .iter()
            .find(|slot| slot.usb_device.slot_id() == slot_id)
            .map(|slot| slot.ep0.clone())
    }

    fn slot_topology(&self, slot_id: u8) -> Option<(u8, u32)> {
        self.slot_runtime
            .lock()
            .iter()
            .find(|slot| slot.usb_device.slot_id() == slot_id)
            .map(|slot| (slot.usb_device.port_id(), slot.route_string))
    }

    fn take_retained_hid(
        &self,
        slot_id: u8,
        protocol: HidBootProtocol,
    ) -> Option<(HidDeviceState, usize)> {
        let (root_port_id, route_string) = self.slot_topology(slot_id)?;
        let mut retained = self.retained_hid_devices.lock();
        let index = retained.iter().position(|device| {
            device.root_port_id == root_port_id
                && device.route_string == route_string
                && matches!(
                    (&device.state, protocol),
                    (HidDeviceState::Keyboard(_), HidBootProtocol::Keyboard)
                        | (HidDeviceState::Mouse(_), HidBootProtocol::Mouse)
                )
        })?;
        let retained = retained.remove(index);
        Some((retained.state, retained.device_id))
    }

    pub fn attach_boot_keyboard(&self, slot_id: u8) -> Result<(), &'static str> {
        let (root_port_id, route_string) = self
            .slot_topology(slot_id)
            .ok_or("Unknown slot for keyboard topology")?;
        let retained = self.take_retained_hid(slot_id, HidBootProtocol::Keyboard);
        let (keyboard, device_id, newly_registered) = match retained {
            Some((HidDeviceState::Keyboard(keyboard), device_id)) => {
                println!(
                    "[xHCI] Reusing {} for reconnected keyboard",
                    keyboard.event_device().get_name()
                );
                (keyboard, device_id, false)
            }
            Some(_) => unreachable!("retained HID protocol mismatch"),
            None => {
                let keyboard = HidKeyboardDevice::new();
                let event_device = keyboard.event_device();
                let name = event_device.get_name().to_string();
                let as_device: Arc<dyn Device> = event_device;
                let device_id =
                    DeviceManager::get_manager().register_device_with_name(name, as_device);
                (keyboard, device_id, true)
            }
        };

        let mut slots = self.slot_runtime.lock();
        let Some(slot) = slots
            .iter_mut()
            .find(|slot| slot.usb_device.slot_id() == slot_id)
        else {
            drop(slots);
            if newly_registered {
                DeviceManager::get_manager().unregister_device(device_id);
            } else {
                self.retained_hid_devices.lock().push(RetainedHidDevice {
                    root_port_id,
                    route_string,
                    state: HidDeviceState::Keyboard(keyboard),
                    device_id,
                });
            }
            return Err("Unknown slot for keyboard attach");
        };
        slot.hid = Some(HidDeviceState::Keyboard(keyboard));
        slot.hid_device_id = Some(device_id);
        Ok(())
    }

    pub fn attach_boot_mouse(&self, slot_id: u8) -> Result<(), &'static str> {
        let (root_port_id, route_string) = self
            .slot_topology(slot_id)
            .ok_or("Unknown slot for mouse topology")?;
        let retained = self.take_retained_hid(slot_id, HidBootProtocol::Mouse);
        let (mouse, device_id, newly_registered) = match retained {
            Some((HidDeviceState::Mouse(mouse), device_id)) => {
                println!(
                    "[xHCI] Reusing {} for reconnected mouse",
                    mouse.event_device().get_name()
                );
                (mouse, device_id, false)
            }
            Some(_) => unreachable!("retained HID protocol mismatch"),
            None => {
                let mouse = HidMouseDevice::new();
                let event_device = mouse.event_device();
                let name = event_device.get_name().to_string();
                let as_device: Arc<dyn Device> = event_device;
                let device_id =
                    DeviceManager::get_manager().register_device_with_name(name, as_device);
                (mouse, device_id, true)
            }
        };

        let mut slots = self.slot_runtime.lock();
        let Some(slot) = slots
            .iter_mut()
            .find(|slot| slot.usb_device.slot_id() == slot_id)
        else {
            drop(slots);
            if newly_registered {
                DeviceManager::get_manager().unregister_device(device_id);
            } else {
                self.retained_hid_devices.lock().push(RetainedHidDevice {
                    root_port_id,
                    route_string,
                    state: HidDeviceState::Mouse(mouse),
                    device_id,
                });
            }
            return Err("Unknown slot for mouse attach");
        };
        slot.hid = Some(HidDeviceState::Mouse(mouse));
        slot.hid_device_id = Some(device_id);
        Ok(())
    }

    #[cfg(feature = "network")]
    fn complete_cdc_ncm_rx(&self, event: Trb, completed: CompletedCdcNcmRx) {
        let CompletedCdcNcmRx {
            request,
            device,
            slot_id,
            dci,
            transfer_size,
        } = completed;
        let successful = Self::transfer_successful(event);
        let actual = if successful {
            transfer_size.saturating_sub(event.transfer_length() as usize)
        } else {
            0
        };
        net_profile::event(net_profile::Stage::RxNtb, actual, transfer_size);
        let packets = if actual != 0 {
            let invalidate_profile = net_profile::begin(
                net_profile::Stage::XhciRxInvalidate,
                actual,
                request.buffer.pages.len() * crate::environment::PAGE_SIZE,
            );
            sync_pages_after_device_write(&request.buffer.pages);
            drop(invalidate_profile);
            // SAFETY: the successful completed request owns the entire transfer
            // range. Parsing produces owned frames before this buffer is reused.
            let ntb = unsafe {
                core::slice::from_raw_parts(request.buffer.pages.as_vaddr() as *const u8, actual)
            };
            Some(device.parse_received_ntb(ntb))
        } else {
            None
        };
        // Keep the existing full-buffer cache handoff before publishing a TRB.
        // This span now also includes reacquiring the registry and publication;
        // it still excludes the doorbell and packet dispatch below.
        let requeue_profile = if device.is_attached() {
            let profile = net_profile::begin(
                net_profile::Stage::XhciRxRequeue,
                transfer_size,
                request.buffer.pages.len() * crate::environment::PAGE_SIZE,
            );
            sync_pages_before_device_write(&request.buffer.pages);
            Some(profile)
        } else {
            None
        };
        // An obsolete generation retains its unpublished buffer locally until
        // after releasing the registry, so unmap/free cannot run under it.
        let mut request = Some(request);
        let mut slots = self.slot_runtime.lock();
        let current = slots
            .iter_mut()
            .find(|slot| slot.usb_device.slot_id() == slot_id)
            .and_then(|slot| slot.cdc_ncm.as_mut())
            .filter(|ncm| Arc::ptr_eq(&ncm.device, &device));
        let resubmit = match current {
            Some(ncm) if ncm.bulk_in.dci != dci || ncm.rx_transfer_size != transfer_size => {
                Err("CDC-NCM receive runtime changed while preparing request")
            }
            Some(ncm) if device.is_attached() && requeue_profile.is_some() => {
                let mut completed = request.take().expect("CDC-NCM completed request missing");
                match ncm.bulk_in.ring.enqueue(Trb::normal_transfer_in(
                    completed.buffer.mapping.dma_addr().as_u64(),
                    transfer_size as u32,
                )) {
                    Ok(trb_index) => {
                        completed.trb_dma =
                            ncm.bulk_in.ring.dma_address() + (trb_index * size_of::<Trb>()) as u64;
                        // Publication and its software owner stay serialized
                        // with teardown under this same registry guard.
                        ncm.rx_in_flight.push_back(completed);
                        Ok(true)
                    }
                    Err(error) => {
                        ncm.rx_available.push(completed.buffer);
                        Err(error)
                    }
                }
            }
            Some(ncm) => {
                ncm.rx_available.push(
                    request
                        .take()
                        .expect("CDC-NCM completed request missing")
                        .buffer,
                );
                Ok(false)
            }
            None => Ok(false),
        };
        drop(slots);
        drop(requeue_profile);
        drop(request);

        match resubmit {
            Ok(true) => self.ring_endpoint_doorbell(slot_id, dci),
            Ok(false) => {}
            Err(error) => device.handle_receive_error(error),
        }
        if !successful {
            device.handle_receive_error("xHCI CDC-NCM bulk IN transfer failed");
        } else if let Some(packets) = packets {
            device.handle_received_packets(packets);
        } else {
            device.handle_receive_error("CDC-NCM bulk IN completed without data");
        }
    }

    fn handle_transfer_event(&self, event: Trb) -> bool {
        let slot_id = event.slot_id();
        let endpoint_id = event.endpoint_id();
        let mut slots = self.slot_runtime.lock();
        let Some(slot) = slots
            .iter_mut()
            .find(|slot| slot.usb_device.slot_id() == slot_id)
        else {
            return false;
        };

        #[cfg(feature = "network")]
        {
            if let Some(ncm) = slot.cdc_ncm.as_mut()
                && ncm.bulk_out.dci == endpoint_id
            {
                let device = ncm.device.clone();
                if ncm.tx_in_flight.is_empty() {
                    drop(slots);
                    println!(
                        "[xHCI] Unexpected CDC-NCM bulk OUT completion: slot={} dci={} trb={:#x}",
                        slot_id,
                        endpoint_id,
                        event.trb_pointer()
                    );
                    return true;
                }
                let completed_trb_dma = event.trb_pointer() & !0xf;
                let Some(completed_index) = ncm
                    .tx_in_flight
                    .iter()
                    .position(|in_flight| (in_flight.trb_dma & !0xf) == completed_trb_dma)
                else {
                    let expected = ncm
                        .tx_in_flight
                        .front()
                        .map(|in_flight| in_flight.trb_dma)
                        .unwrap_or(0);
                    drop(slots);
                    println!(
                        "[xHCI] Stale CDC-NCM bulk OUT completion: slot={} dci={} trb={:#x} expected={:#x}",
                        slot_id,
                        endpoint_id,
                        event.trb_pointer(),
                        expected
                    );
                    return true;
                };

                let completed = ncm
                    .tx_in_flight
                    .remove(completed_index)
                    .expect("CDC-NCM transmit request disappeared while completing it");
                let has_queued = !ncm.tx_queue.is_empty();
                let successful = Self::transfer_successful(event) && event.transfer_length() == 0;
                let frame_len = completed.frame_len;
                let frame_count = completed.frame_count;
                let transfer_len = completed.transfer_len;
                ncm.tx_available.push(completed.buffer);
                drop(slots);

                if successful {
                    device.handle_transmit_complete(frame_len, frame_count);
                } else if Self::transfer_successful(event) {
                    println!(
                        "[xHCI] Short CDC-NCM bulk OUT: slot={} dci={} code={} len={} residual={} trb={:#x}",
                        slot_id,
                        endpoint_id,
                        event.completion_code(),
                        transfer_len,
                        event.transfer_length(),
                        event.trb_pointer()
                    );
                    device.handle_transmit_error("Short CDC-NCM bulk OUT transfer", frame_count);
                } else {
                    println!(
                        "[xHCI] Failed CDC-NCM bulk OUT: slot={} dci={} code={} len={} residual={} trb={:#x}",
                        slot_id,
                        endpoint_id,
                        event.completion_code(),
                        transfer_len,
                        event.transfer_length(),
                        event.trb_pointer()
                    );
                    device.handle_transmit_error(
                        "xHCI CDC-NCM bulk OUT transfer failed",
                        frame_count,
                    );
                }
                if XHCI_VERBOSE_TRACE {
                    println!(
                        "[xHCI] CDC-NCM bulk OUT complete: slot={} dci={} len={} residual={}",
                        slot_id,
                        endpoint_id,
                        transfer_len,
                        event.transfer_length()
                    );
                }
                if has_queued {
                    self.queue_interrupt_work(false);
                }
                return true;
            }
        }

        #[cfg(feature = "network")]
        {
            if let Some(ncm) = slot.cdc_ncm.as_ref()
                && ncm.notification.dci == endpoint_id
            {
                if !ncm.device.is_attached() {
                    return true;
                }
                if !Self::transfer_successful(event) {
                    let device = ncm.device.clone();
                    drop(slots);
                    device.handle_receive_error("xHCI CDC-NCM notification transfer failed");
                    return true;
                }

                let actual = usize::from(ncm.notification.max_packet_size)
                    .saturating_sub(event.transfer_length() as usize);
                sync_pages_after_device_write(&ncm.notification.buffer);
                // SAFETY: `actual` is bounded by the configured maximum packet
                // size, and the notification DMA allocation contains that range.
                let notification = unsafe {
                    core::slice::from_raw_parts(
                        ncm.notification.buffer.as_vaddr() as *const u8,
                        actual,
                    )
                    .to_vec()
                };
                let device = ncm.device.clone();
                sync_pages_before_device_write(&ncm.notification.buffer);
                let resubmit = ncm.notification.ring.enqueue(Trb::normal_transfer_in(
                    ncm.notification.buffer_mapping.dma_addr().as_u64(),
                    u32::from(ncm.notification.max_packet_size),
                ));
                let dci = ncm.notification.dci;
                drop(slots);

                if let Err(error) = resubmit {
                    device.handle_receive_error(error);
                } else {
                    self.ring_endpoint_doorbell(slot_id, dci);
                }
                device.handle_notification(&notification);
                return true;
            }
        }

        #[cfg(feature = "network")]
        {
            if let Some(ncm) = slot.cdc_ncm.as_mut()
                && ncm.bulk_in.dci == endpoint_id
            {
                let completed_trb_dma = event.trb_pointer() & !0xf;
                let Some(completed_index) = ncm
                    .rx_in_flight
                    .iter()
                    .position(|in_flight| (in_flight.trb_dma & !0xf) == completed_trb_dma)
                else {
                    let expected = ncm
                        .rx_in_flight
                        .front()
                        .map(|in_flight| in_flight.trb_dma)
                        .unwrap_or(0);
                    drop(slots);
                    println!(
                        "[xHCI] Stale CDC-NCM bulk IN completion: slot={} dci={} trb={:#x} expected={:#x}",
                        slot_id,
                        endpoint_id,
                        event.trb_pointer(),
                        expected
                    );
                    return true;
                };
                let completed = CompletedCdcNcmRx {
                    request: ncm
                        .rx_in_flight
                        .remove(completed_index)
                        .expect("CDC-NCM receive request disappeared while completing it"),
                    device: ncm.device.clone(),
                    slot_id,
                    dci: ncm.bulk_in.dci,
                    transfer_size: ncm.rx_transfer_size,
                };
                drop(slots);
                self.complete_cdc_ncm_rx(event, completed);
                return true;
            }
        }

        if let Some(runtime_index) = slot
            .usb_interrupt_in
            .iter()
            .position(|runtime| runtime.dci == endpoint_id)
        {
            let runtime = &mut slot.usb_interrupt_in[runtime_index];
            let completed_trb_dma = event.trb_pointer() & !0xf;
            let Some(expected_trb_dma) = runtime.trb_dma else {
                let driver_name = runtime.driver_name;
                drop(slots);
                println!(
                    "[xHCI] Unexpected {} completion without an in-flight transfer: slot={} dci={} trb={:#x}",
                    driver_name,
                    slot_id,
                    endpoint_id,
                    event.trb_pointer()
                );
                return true;
            };
            if (expected_trb_dma & !0xf) != completed_trb_dma {
                let driver_name = runtime.driver_name;
                drop(slots);
                println!(
                    "[xHCI] Stale {} completion: slot={} dci={} trb={:#x} expected={:#x}",
                    driver_name,
                    slot_id,
                    endpoint_id,
                    event.trb_pointer(),
                    expected_trb_dma
                );
                return true;
            }
            runtime.trb_dma = None;

            let successful = Self::transfer_successful(event);
            let residual = event.transfer_length() as usize;
            let actual = usize::from(runtime.max_packet_size).checked_sub(residual);
            let report_len = if successful {
                sync_pages_after_device_write(runtime.buffer.as_ref());
                actual.filter(|actual| {
                    *actual <= runtime.buffer.len() * crate::environment::PAGE_SIZE
                })
            } else {
                None
            };
            let buffer = runtime.buffer.clone();
            let driver_name = runtime.driver_name;
            let handler = runtime.handler.clone();
            let rejection_diagnostics = runtime.rejection_diagnostics.clone();
            drop(slots);

            if !successful {
                println!(
                    "[xHCI] {} interrupt transfer failed: slot={} dci={} code={} trb={:#x}",
                    driver_name,
                    slot_id,
                    endpoint_id,
                    event.completion_code(),
                    event.trb_pointer()
                );
                // A detached keyboard base first reports a failed child TD;
                // let hub status processing remove and later re-enumerate it.
                self.port_change_pending.store(true, Ordering::Release);
            } else {
                match report_len {
                    Some(report_len) => {
                        // SAFETY: `report_len` was checked against the complete
                        // DMA allocation retained by `buffer` for this call.
                        let report = unsafe {
                            core::slice::from_raw_parts(buffer.as_vaddr() as *const u8, report_len)
                        };
                        if let Err(error) = handler.handle_report(report) {
                            let log = rejection_diagnostics.lock().record_rejection();
                            match log {
                                RejectedReportLog::Detail => println!(
                                    "[xHCI] {} rejected interrupt report: slot={} dci={} actual={} bytes={:02x?} error={}",
                                    driver_name,
                                    slot_id,
                                    endpoint_id,
                                    report.len(),
                                    interrupt_report_prefix(report),
                                    error
                                ),
                                RejectedReportLog::Summary { suppressed } => println!(
                                    "[xHCI] {} suppressed {} rejected interrupt reports: slot={} dci={} latest_actual={} latest_bytes={:02x?} latest_error={}",
                                    driver_name,
                                    suppressed,
                                    slot_id,
                                    endpoint_id,
                                    report.len(),
                                    interrupt_report_prefix(report),
                                    error
                                ),
                                RejectedReportLog::Suppress => {}
                            }
                        }
                    }
                    None => {
                        let log = rejection_diagnostics.lock().record_rejection();
                        match log {
                            RejectedReportLog::Detail => println!(
                                "[xHCI] Ignored malformed {} report: slot={} dci={} actual={} residual={}",
                                driver_name,
                                slot_id,
                                endpoint_id,
                                actual.unwrap_or(0),
                                residual
                            ),
                            RejectedReportLog::Summary { suppressed } => println!(
                                "[xHCI] {} suppressed {} malformed interrupt reports: slot={} dci={} latest_actual={} latest_residual={}",
                                driver_name,
                                suppressed,
                                slot_id,
                                endpoint_id,
                                actual.unwrap_or(0),
                                residual
                            ),
                            RejectedReportLog::Suppress => {}
                        }
                    }
                }
                if let Err(error) =
                    self.submit_registered_interrupt_in_transfer(slot_id, endpoint_id)
                {
                    println!(
                        "[xHCI] Failed to resubmit {} transfer for slot {}: {}",
                        driver_name, slot_id, error
                    );
                }
            }
            return true;
        }

        if slot.interrupt_dci != Some(endpoint_id) {
            return false;
        }

        let completed_trb_dma = event.trb_pointer() & !0xf;
        let Some(expected_trb_dma) = slot.interrupt_trb_dma else {
            drop(slots);
            println!(
                "[xHCI] Unexpected HID completion without an in-flight transfer: slot={} dci={} trb={:#x}",
                slot_id,
                endpoint_id,
                event.trb_pointer()
            );
            return true;
        };
        if (expected_trb_dma & !0xf) != completed_trb_dma {
            drop(slots);
            println!(
                "[xHCI] Stale HID completion: slot={} dci={} trb={:#x} expected={:#x}",
                slot_id,
                endpoint_id,
                event.trb_pointer(),
                expected_trb_dma
            );
            return true;
        }
        slot.interrupt_trb_dma = None;

        let Some(buffer) = slot.interrupt_buffer.as_ref() else {
            return true;
        };
        let successful = Self::transfer_successful(event);
        let is_hub_interrupt = slot.hub.is_some();
        let actual = slot
            .interrupt_max_packet_size
            .map(usize::from)
            .unwrap_or(0)
            .saturating_sub(event.transfer_length() as usize);
        if successful {
            sync_pages_after_device_write(buffer);
        }

        match (successful, slot.hid.as_mut()) {
            (true, Some(HidDeviceState::Keyboard(keyboard))) => {
                if KeyboardBootReport::encoded_size() <= actual
                    && actual <= buffer.len() * crate::environment::PAGE_SIZE
                {
                    let report =
                        unsafe { read_volatile(buffer.as_vaddr() as *const KeyboardBootReport) };
                    keyboard.handle_report(report);
                }
            }
            (true, Some(HidDeviceState::Mouse(mouse))) => {
                if MouseBootReport::encoded_size() <= actual
                    && actual <= buffer.len() * crate::environment::PAGE_SIZE
                {
                    let report =
                        unsafe { read_volatile(buffer.as_vaddr() as *const MouseBootReport) };
                    mouse.handle_report(report);
                }
            }
            _ => {}
        }

        drop(slots);
        if !successful {
            println!(
                "[xHCI] {} interrupt transfer failed: slot={} dci={} code={} trb={:#x}",
                if is_hub_interrupt { "hub" } else { "HID" },
                slot_id,
                endpoint_id,
                event.completion_code(),
                event.trb_pointer()
            );
            // A downstream disconnect commonly completes the child's active
            // interrupt TD with USB Transaction Error before the hub's status
            // bitmap is consumed. Scan hubs in the worker either way so the
            // dead slot is disabled instead of remaining permanently present.
            self.port_change_pending.store(true, Ordering::Release);
        } else {
            if is_hub_interrupt {
                self.port_change_pending.store(true, Ordering::Release);
            }
            if let Err(error) = self.submit_interrupt_in_transfer(slot_id) {
                println!(
                    "[xHCI] Failed to resubmit interrupt transfer for slot {}: {}",
                    slot_id, error
                );
            }
        }
        true
    }

    fn process_interrupt_events(&self) -> (usize, bool) {
        let mut processed = 0usize;
        let mut port_change = false;
        while processed < EVENT_RING_TRBS {
            let Some(event) = self.poll_event() else {
                break;
            };
            processed += 1;
            match event.trb_type() {
                value if value == TrbType::TransferEvent as u8 => {
                    // EP0 completions belong to synchronous control TD waiters.
                    // Queue them for the exact TD waiter; the stable EP0 owner
                    // lets that waiter run without retaining `slot_runtime`.
                    if event.endpoint_id() == EP0_DCI || !self.handle_transfer_event(event) {
                        self.queue_pending_event(event);
                    }
                }
                value if value == TrbType::PortStatusChangeEvent as u8 => {
                    port_change = true;
                }
                value if value == TrbType::CommandCompletionEvent as u8 => {
                    self.queue_pending_event(event);
                }
                _ => {}
            }
        }
        (processed, port_change)
    }

    fn queue_interrupt_work(&self, port_change: bool) {
        if port_change {
            self.port_change_pending.store(true, Ordering::Release);
        }
        if !self.interrupt_work_pending.swap(true, Ordering::AcqRel) {
            XHCI_WORKER_WAKER.wake_one();
        }
    }

    fn process_deferred_interrupt_work(&self) -> bool {
        if !self.interrupt_work_pending.swap(false, Ordering::AcqRel) {
            return false;
        }

        let pending_async = self.process_pending_async_transfer_events();
        let deferred_mode = self.deferred_interrupt_mode.load(Ordering::Acquire);
        self.mask_primary_interrupter();
        let status = self.operational.read_usbsts();
        let pending = status & (USBSTS_EVENT_INTERRUPT | USBSTS_PORT_CHANGE_DETECT);
        crate::breadcrumb::drop(
            crate::breadcrumb::XHCI_IRQ_STATUS,
            self.mmio_base as u64,
            status as u64,
        );
        if pending != 0 {
            self.deferred_interrupt_cause_seen
                .store(true, Ordering::Release);
            if (pending & USBSTS_PORT_CHANGE_DETECT) != 0 {
                self.port_change_pending.store(true, Ordering::Release);
            }
            self.acknowledge_interrupt_status(pending);
            crate::breadcrumb::drop(
                crate::breadcrumb::XHCI_IRQ_ACK_DONE,
                self.mmio_base as u64,
                pending as u64,
            );
        }

        crate::breadcrumb::drop(crate::breadcrumb::XHCI_IRQ_DRAIN, self.mmio_base as u64, 0);
        let (processed, event_port_change) = self.process_interrupt_events();
        if processed != 0 || pending_async != 0 {
            self.deferred_interrupt_cause_seen
                .store(true, Ordering::Release);
        }
        crate::breadcrumb::drop(
            crate::breadcrumb::XHCI_IRQ_DRAIN_DONE,
            self.mmio_base as u64,
            (processed + pending_async) as u64,
        );
        if event_port_change {
            self.port_change_pending.store(true, Ordering::Release);
        }

        // Submission is bounded work: enqueue a limited batch of ready NCM
        // transfers and return. Completion is consumed on a later Transfer
        // Event; this worker never waits for the device and therefore cannot
        // head-of-line block unrelated xHCI work when a function stops
        // responding. Serve TX before deferring another full RX pass so
        // sustained ingress cannot starve queued responses or TCP ACKs.
        #[cfg(feature = "network")]
        let _submitted_tx = self.process_pending_cdc_ncm_tx();

        if processed == EVENT_RING_TRBS {
            #[cfg(feature = "network")]
            {
                net_profile::event(net_profile::Stage::XhciFullEventBudget, 0, 0);
            }
            self.interrupt_work_pending.store(true, Ordering::Release);
            return true;
        }

        if !deferred_mode {
            self.deferred_interrupt_cause_seen
                .store(false, Ordering::Release);
            self.enable_primary_interrupter();
        } else {
            let completion_count = self.deferred_interrupt_completions.lock().len();
            if completion_count == 0 {
                // Startup work may be queued before the external source is
                // registered and therefore has no core completion token.
                self.deferred_interrupt_cause_seen
                    .store(false, Ordering::Release);
                self.enable_primary_interrupter();
            } else {
                let cause_seen = self
                    .deferred_interrupt_cause_seen
                    .swap(false, Ordering::AcqRel);
                // Restore the device source first. The controller line remains
                // core-masked until every completion below succeeds, so a new
                // event can become pending without re-entering this worker.
                self.enable_primary_interrupter();
                if !self.complete_deferred_interrupts(completion_count) {
                    return true;
                }
                if !cause_seen {
                    self.report_deferred_interrupt_without_cause();
                }
                self.deferred_spurious_count.reset();
            }
        }

        // Port enumeration can wait for reset and transfer completions. The
        // device source and core line must be restored before entering that
        // lengthy path so unrelated endpoint events continue to make progress.
        self.process_pending_port_change(processed);
        true
    }

    fn process_pending_port_change(&self, processed: usize) {
        if !self.port_change_pending.swap(false, Ordering::AcqRel) {
            return;
        }
        crate::breadcrumb::drop(crate::breadcrumb::XHCI_PORT_WORK, self.mmio_base as u64, 0);
        self.handle_port_change_detected();
        crate::breadcrumb::drop(
            crate::breadcrumb::XHCI_PORT_WORK_DONE,
            self.mmio_base as u64,
            processed as u64,
        );
    }

    fn complete_deferred_interrupts(&self, completion_count: usize) -> bool {
        for _ in 0..completion_count {
            let Some(mut completion) = self.deferred_interrupt_completions.lock().pop_front()
            else {
                return true;
            };
            if let Err(error) = completion.complete() {
                let interrupt_id = completion.interrupt_id();
                self.deferred_interrupt_completions
                    .lock()
                    .push_front(completion);
                self.report_deferred_completion_failure(interrupt_id, error);
                self.queue_interrupt_work(false);
                return false;
            }
        }
        true
    }

    fn report_deferred_interrupt_without_cause(&self) {
        let Some(count) = self.take_deferred_diagnostic_report_slot() else {
            return;
        };
        crate::emergency_println!(
            "[xHCI] deferred IRQ observed no xHCI cause: irq={:?} mmio={:#x} count={}",
            *self.interrupt_id.lock(),
            self.mmio_base,
            count,
        );
    }

    fn report_deferred_completion_failure(
        &self,
        interrupt_id: InterruptId,
        error: crate::interrupt::InterruptError,
    ) {
        let Some(count) = self.take_deferred_diagnostic_report_slot() else {
            return;
        };
        crate::emergency_println!(
            "[xHCI] deferred IRQ completion failed: irq={} mmio={:#x} error={} count={}",
            interrupt_id,
            self.mmio_base,
            error,
            count,
        );
    }

    fn take_deferred_diagnostic_report_slot(&self) -> Option<u64> {
        let count = self.deferred_spurious_count.tick()?;
        if (count == 1 || count.is_power_of_two())
            && self
                .deferred_spurious_reports
                .try_claim(get_time_ns(), 1_000_000_000)
        {
            Some(count)
        } else {
            None
        }
    }

    fn mask_primary_interrupter(&self) {
        // SAFETY: `runtime_base` refers to this live xHCI controller's mapped
        // runtime register window. Writing IMAN.IP clears the sampled pending
        // state while IMAN.IE=0 prevents new delivery during the worker drain.
        unsafe {
            write_volatile(
                (self.regs.runtime_base + registers::runtime::IR0_IMAN) as *mut u32,
                iman_write_value(false, true),
            );
        }
    }

    fn acknowledge_interrupt_status(&self, pending: u32) {
        self.operational.write_usbsts(pending);
    }

    fn enable_primary_interrupter(&self) {
        // SAFETY: Same mapped runtime-register invariant as
        // `mask_primary_interrupter`. IMAN.IP is W1C, so leave it zero here:
        // an event that arrived during draining remains pending when IE is
        // restored and triggers another worker pass.
        unsafe {
            write_volatile(
                (self.regs.runtime_base + registers::runtime::IR0_IMAN) as *mut u32,
                iman_write_value(true, false),
            );
        }
    }

    fn handle_port_change_detected(&self) {
        println!("[xHCI] Port change detected");
        match self.enumerate_ports() {
            Ok(count) => {
                if count != 0 {
                    println!("[xHCI] Port change enumerated {} device(s)", count);
                }
            }
            Err(error) => println!("[xHCI] Port change enumeration failed: {}", error),
        }

        let hub_slots: Vec<u8> = self
            .slot_runtime
            .lock()
            .iter()
            .filter(|slot| slot.hub.is_some())
            .map(|slot| slot.usb_device.slot_id())
            .collect();
        for slot_id in hub_slots {
            if !self
                .slot_runtime
                .lock()
                .iter()
                .any(|slot| slot.usb_device.slot_id() == slot_id && slot.hub.is_some())
            {
                continue;
            }
            match self.enumerate_hub_ports(slot_id, false) {
                Ok(count) if count != 0 => println!(
                    "[xHCI] Hub slot {} change enumerated {} device(s)",
                    slot_id, count
                ),
                Ok(_) => {}
                Err(error) => println!(
                    "[xHCI] Hub slot {} change enumeration failed: {}",
                    slot_id, error
                ),
            }
        }
    }

    /// Get the number of supported device slots
    pub fn max_slots(&self) -> u8 {
        self.max_slots
    }

    /// Get the number of ports
    pub fn max_ports(&self) -> u8 {
        self.max_ports
    }

    /// Get the MMIO base address
    pub fn mmio_base(&self) -> usize {
        self.mmio_base
    }
}

static USB_BLOCK_COUNTER: AtomicUsize = AtomicUsize::new(0);
#[cfg(feature = "network")]
static USB_NETWORK_COUNTER: AtomicUsize = AtomicUsize::new(0);

fn next_usb_block_device_name() -> alloc::string::String {
    alloc::format!("usbblk{}", USB_BLOCK_COUNTER.fetch_add(1, Ordering::SeqCst))
}

#[cfg(feature = "network")]
fn next_usb_network_device_name() -> alloc::string::String {
    alloc::format!(
        "usbnet{}",
        USB_NETWORK_COUNTER.fetch_add(1, Ordering::SeqCst)
    )
}

#[cfg(feature = "network")]
struct XhciCdcNcmTransport {
    controller: Weak<XhciController>,
    slot_id: u8,
    control_interface: u8,
    bulk_out_endpoint: u8,
    filter_supported: bool,
    operation_lock: Mutex<()>,
}

#[cfg(feature = "network")]
impl CdcNcmTransport for XhciCdcNcmTransport {
    fn enqueue_frame(&self, packet: DevicePacket) -> Result<(), &'static str> {
        let controller = self
            .controller
            .upgrade()
            .ok_or("xHCI controller is no longer available")?;
        controller.enqueue_cdc_ncm_tx(self.slot_id, self.bulk_out_endpoint, packet)
    }

    fn set_packet_filter(&self, filter: u16) -> Result<(), &'static str> {
        if !self.filter_supported {
            return Ok(());
        }
        let _operation = self.operation_lock.lock();
        let controller = self
            .controller
            .upgrade()
            .ok_or("xHCI controller is no longer available")?;
        controller.set_cdc_ncm_packet_filter(self.slot_id, self.control_interface, filter)
    }
}

struct UsbMassStorageBlockDevice {
    controller: Arc<XhciController>,
    slot_id: u8,
    interface_number: u8,
    bulk_in_endpoint: u8,
    bulk_out_endpoint: u8,
    sector_size: IrqSpinLock<usize>,
    sector_count: IrqSpinLock<usize>,
    request_queue: IrqSpinLock<VecDeque<Box<BlockIORequest>>>,
    command_in_flight: AtomicBool,
    next_tag: AtomicUsize,
}

struct UsbStorageCommandGuard<'a> {
    in_flight: &'a AtomicBool,
}

impl Drop for UsbStorageCommandGuard<'_> {
    fn drop(&mut self) {
        self.in_flight.store(false, Ordering::Release);
    }
}

impl UsbMassStorageBlockDevice {
    fn new(
        controller: Arc<XhciController>,
        slot_id: u8,
        interface_number: u8,
        bulk_in_endpoint: u8,
        bulk_out_endpoint: u8,
    ) -> Self {
        Self {
            controller,
            slot_id,
            interface_number,
            bulk_in_endpoint,
            bulk_out_endpoint,
            sector_size: IrqSpinLock::new(512),
            sector_count: IrqSpinLock::new(0),
            request_queue: IrqSpinLock::new(VecDeque::new()),
            command_in_flight: AtomicBool::new(false),
            next_tag: AtomicUsize::new(1),
        }
    }

    fn acquire_command(&self) -> UsbStorageCommandGuard<'_> {
        // BOT permits one command at a time. Do not use an IRQ-disabling lock
        // for that protocol serialization: a command includes DMA completion
        // waits and recovery delays, and masking local IRQs for that lifetime
        // can prevent the xHCI completion path and scheduler from progressing.
        let started_us = crate::time::current_time();
        while self
            .command_in_flight
            .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            while self.command_in_flight.load(Ordering::Relaxed) {
                relax_completion_wait(started_us, None);
            }
        }
        UsbStorageCommandGuard {
            in_flight: &self.command_in_flight,
        }
    }

    fn initialize(&self) -> Result<(), &'static str> {
        let mut inquiry = self
            .controller
            .dma_alloc_pages(1)
            .ok_or("Failed to allocate INQUIRY buffer")?;
        self.scsi_command(
            &[SCSI_INQUIRY, 0, 0, 0, 36, 0],
            Some((&mut inquiry, 36, true)),
        )?;

        let test_unit_ready = [SCSI_TEST_UNIT_READY, 0, 0, 0, 0, 0];
        match self.scsi_command(&test_unit_ready, None) {
            Ok(()) => {}
            Err("USB storage SCSI command failed") => {
                // Linux's file-backed mass-storage gadget reports a unit
                // attention once after SET_CONFIGURATION.  A CHECK
                // CONDITION from TEST UNIT READY is therefore a normal SCSI
                // discovery step, not a BOT transport failure.  Requesting
                // sense clears that condition; resetting the BOT endpoints
                // here can strand xHCI's bulk ring before the retry.
                let mut sense = self
                    .controller
                    .dma_alloc_pages(1)
                    .ok_or("Failed to allocate REQUEST SENSE buffer")?;
                self.scsi_command(
                    &[SCSI_REQUEST_SENSE, 0, 0, 0, 18, 0],
                    Some((&mut sense, 18, true)),
                )?;
                self.scsi_command(&test_unit_ready, None)?;
            }
            Err(error) => return Err(error),
        }

        let mut capacity = self
            .controller
            .dma_alloc_pages(1)
            .ok_or("Failed to allocate capacity buffer")?;
        self.scsi_command(
            &[SCSI_READ_CAPACITY_10, 0, 0, 0, 0, 0, 0, 0, 0, 0],
            Some((&mut capacity, 8, true)),
        )?;

        let data = unsafe { core::slice::from_raw_parts(capacity.as_vaddr() as *const u8, 8) };
        let last_lba = u32::from_be_bytes([data[0], data[1], data[2], data[3]]) as usize;
        let block_len = u32::from_be_bytes([data[4], data[5], data[6], data[7]]) as usize;
        if block_len == 0 {
            return Err("USB storage reported zero block size");
        }

        *self.sector_size.lock() = block_len;
        *self.sector_count.lock() = last_lba.saturating_add(1);
        println!(
            "[usb-storage] capacity sectors={} sector_size={}",
            last_lba.saturating_add(1),
            block_len
        );
        Ok(())
    }

    fn scsi_opcode_name(opcode: u8) -> &'static str {
        match opcode {
            SCSI_TEST_UNIT_READY => "TEST_UNIT_READY",
            SCSI_REQUEST_SENSE => "REQUEST_SENSE",
            SCSI_INQUIRY => "INQUIRY",
            SCSI_READ_CAPACITY_10 => "READ_CAPACITY_10",
            SCSI_READ_10 => "READ_10",
            SCSI_WRITE_10 => "WRITE_10",
            _ => "UNKNOWN",
        }
    }

    fn scsi_rw10_fields(command: &[u8]) -> Option<(u32, u16)> {
        if command.len() < 10 || (command[0] != SCSI_READ_10 && command[0] != SCSI_WRITE_10) {
            return None;
        }
        Some((
            u32::from_be_bytes([command[2], command[3], command[4], command[5]]),
            u16::from_be_bytes([command[7], command[8]]),
        ))
    }

    fn log_scsi_failure(&self, tag: u32, command: &[u8], stage: &str, error: &'static str) {
        let opcode = command.first().copied().unwrap_or(0xff);
        if let Some((lba, blocks)) = Self::scsi_rw10_fields(command) {
            println!(
                "[usb-storage] SCSI failure tag={} opcode={}({:#x}) stage={} lba={} blocks={} error={}",
                tag,
                Self::scsi_opcode_name(opcode),
                opcode,
                stage,
                lba,
                blocks,
                error
            );
        } else {
            println!(
                "[usb-storage] SCSI failure tag={} opcode={}({:#x}) stage={} cdb_len={} error={}",
                tag,
                Self::scsi_opcode_name(opcode),
                opcode,
                stage,
                command.len(),
                error
            );
        }
    }

    fn is_recoverable_scsi_error(error: &'static str) -> bool {
        matches!(
            error,
            "Timeout waiting for transfer event"
                | "xHCI transfer event failed"
                | "Short USB BOT CBW transfer"
                | "Short USB BOT data transfer"
                | "Short USB BOT CSW transfer"
                | "Invalid USB BOT CSW signature"
                | "USB BOT CSW tag mismatch"
                | "USB BOT CSW reported residual data"
        )
    }

    fn recover_bot(&self, reason: &'static str) -> Result<(), &'static str> {
        println!(
            "[usb-storage] BOT recovery start: slot={} if={} bulk_in={:#x} bulk_out={:#x} reason={}",
            self.slot_id,
            self.interface_number,
            self.bulk_in_endpoint,
            self.bulk_out_endpoint,
            reason
        );

        self.controller.drain_pending_transfer_events(
            self.slot_id,
            XhciController::endpoint_dci(self.bulk_in_endpoint),
        );
        self.controller.drain_pending_transfer_events(
            self.slot_id,
            XhciController::endpoint_dci(self.bulk_out_endpoint),
        );

        let ep0 = self
            .controller
            .ep0_runtime(self.slot_id)
            .ok_or("Unknown slot for BOT recovery")?;
        self.controller.control_transfer(
            &ep0,
            0x21,
            USB_REQ_BULK_ONLY_MASS_STORAGE_RESET,
            0,
            self.interface_number as u16,
            None,
            0,
        )?;

        crate::time::udelay(USB_STORAGE_RECOVERY_DELAY_US);

        self.controller.control_transfer(
            &ep0,
            0x02,
            USB_REQ_CLEAR_FEATURE,
            USB_FEATURE_ENDPOINT_HALT,
            self.bulk_in_endpoint as u16,
            None,
            0,
        )?;
        self.controller.control_transfer(
            &ep0,
            0x02,
            USB_REQ_CLEAR_FEATURE,
            USB_FEATURE_ENDPOINT_HALT,
            self.bulk_out_endpoint as u16,
            None,
            0,
        )?;

        println!("[usb-storage] BOT recovery complete");
        Ok(())
    }

    fn scsi_command_once(
        &self,
        command: &[u8],
        data_stage: Option<(&mut ContiguousPages, usize, bool)>,
        tag: u32,
    ) -> Result<(), &'static str> {
        let (data_len, direction_in) = data_stage
            .as_ref()
            .map(|(_, len, direction_in)| (*len, *direction_in))
            .unwrap_or((0, false));
        let data_len_u32 =
            u32::try_from(data_len).map_err(|_| "USB BOT data stage is too large")?;
        let command_deadline = crate::time::current_time() + XHCI_TRANSFER_TIMEOUT_US;

        let mut cbw = self
            .controller
            .dma_alloc_pages(1)
            .ok_or("Failed to allocate USB BOT CBW")?;
        unsafe {
            core::ptr::write_bytes(cbw.as_vaddr() as *mut u8, 0, crate::environment::PAGE_SIZE);
            let bytes =
                core::slice::from_raw_parts_mut(cbw.as_vaddr() as *mut u8, USB_STORAGE_CBW_LEN);
            bytes[0..4].copy_from_slice(&USB_STORAGE_CBW_SIGNATURE.to_le_bytes());
            bytes[4..8].copy_from_slice(&tag.to_le_bytes());
            bytes[8..12].copy_from_slice(&data_len_u32.to_le_bytes());
            bytes[12] = if direction_in { 0x80 } else { 0x00 };
            bytes[13] = 0;
            bytes[14] = command.len() as u8;
            bytes[15..15 + command.len()].copy_from_slice(command);
        }
        if XHCI_VERBOSE_TRACE {
            let cbw_bytes = unsafe {
                core::slice::from_raw_parts(cbw.as_vaddr() as *const u8, USB_STORAGE_CBW_LEN)
            };
            print!(
                "[usb-storage] CBW tag={} opcode={}({:#x}) data_len={} dir={} bytes=",
                tag,
                Self::scsi_opcode_name(command.first().copied().unwrap_or(0xff)),
                command.first().copied().unwrap_or(0xff),
                data_len,
                if direction_in { "in" } else { "out" }
            );
            XhciController::print_hex_bytes(cbw_bytes);
            print!("\n");
        }

        let transferred = match self.controller.bulk_transfer(
            self.slot_id,
            self.bulk_out_endpoint,
            &mut cbw,
            USB_STORAGE_CBW_LEN,
        ) {
            Ok(transferred) => transferred,
            Err(error) => {
                self.log_scsi_failure(tag, command, "cbw", error);
                return Err(error);
            }
        };
        if transferred != USB_STORAGE_CBW_LEN {
            self.log_scsi_failure(tag, command, "cbw-short", "Short USB BOT CBW transfer");
            return Err("Short USB BOT CBW transfer");
        }

        if let Some((buffer, len, is_in)) = data_stage {
            let endpoint = if is_in {
                self.bulk_in_endpoint
            } else {
                self.bulk_out_endpoint
            };
            let transferred = match self.controller.bulk_transfer_until(
                self.slot_id,
                endpoint,
                buffer,
                len,
                command_deadline,
            ) {
                Ok(transferred) => transferred,
                Err(error) => {
                    self.log_scsi_failure(
                        tag,
                        command,
                        if is_in { "data-in" } else { "data-out" },
                        error,
                    );
                    return Err(error);
                }
            };
            if transferred != len {
                self.log_scsi_failure(
                    tag,
                    command,
                    if is_in {
                        "data-in-short"
                    } else {
                        "data-out-short"
                    },
                    "Short USB BOT data transfer",
                );
                return Err("Short USB BOT data transfer");
            }
        }

        let mut csw = self
            .controller
            .dma_alloc_pages(1)
            .ok_or("Failed to allocate USB BOT CSW")?;
        unsafe {
            core::ptr::write_bytes(csw.as_vaddr() as *mut u8, 0, crate::environment::PAGE_SIZE);
        }
        let transferred = match self.controller.bulk_transfer_until(
            self.slot_id,
            self.bulk_in_endpoint,
            &mut csw,
            USB_STORAGE_CSW_LEN,
            command_deadline,
        ) {
            Ok(transferred) => transferred,
            Err(error) => {
                self.log_scsi_failure(tag, command, "csw", error);
                return Err(error);
            }
        };
        if transferred != USB_STORAGE_CSW_LEN {
            self.log_scsi_failure(tag, command, "csw-short", "Short USB BOT CSW transfer");
            return Err("Short USB BOT CSW transfer");
        }

        let csw_bytes = unsafe {
            core::slice::from_raw_parts(csw.as_vaddr() as *const u8, USB_STORAGE_CSW_LEN)
        };
        let signature =
            u32::from_le_bytes([csw_bytes[0], csw_bytes[1], csw_bytes[2], csw_bytes[3]]);
        let returned_tag =
            u32::from_le_bytes([csw_bytes[4], csw_bytes[5], csw_bytes[6], csw_bytes[7]]);
        let residue =
            u32::from_le_bytes([csw_bytes[8], csw_bytes[9], csw_bytes[10], csw_bytes[11]]);
        let status = csw_bytes[12];
        if signature != USB_STORAGE_CSW_SIGNATURE {
            self.log_scsi_failure(
                tag,
                command,
                "csw-signature",
                "Invalid USB BOT CSW signature",
            );
            return Err("Invalid USB BOT CSW signature");
        }
        if returned_tag != tag {
            self.log_scsi_failure(tag, command, "csw-tag", "USB BOT CSW tag mismatch");
            return Err("USB BOT CSW tag mismatch");
        }
        if residue != 0 {
            self.log_scsi_failure(
                tag,
                command,
                "csw-residue",
                "USB BOT CSW reported residual data",
            );
            return Err("USB BOT CSW reported residual data");
        }
        if status != 0 {
            println!(
                "[usb-storage] SCSI command status failed tag={} opcode={}({:#x}) status={} residue={}",
                tag,
                Self::scsi_opcode_name(command.first().copied().unwrap_or(0xff)),
                command.first().copied().unwrap_or(0xff),
                status,
                residue
            );
            return Err("USB storage SCSI command failed");
        }

        Ok(())
    }

    fn scsi_command(
        &self,
        command: &[u8],
        mut data_stage: Option<(&mut ContiguousPages, usize, bool)>,
    ) -> Result<(), &'static str> {
        if command.is_empty() || command.len() > 16 {
            return Err("Invalid SCSI command size for BOT CBW");
        }

        let _command_guard = self.acquire_command();
        let mut recovered = false;

        loop {
            let tag = self.next_tag.fetch_add(1, Ordering::SeqCst) as u32;
            let stage = data_stage
                .as_mut()
                .map(|(buffer, len, direction_in)| (&mut **buffer, *len, *direction_in));
            match self.scsi_command_once(command, stage, tag) {
                Ok(()) => return Ok(()),
                Err(error) if !recovered && Self::is_recoverable_scsi_error(error) => {
                    println!(
                        "[usb-storage] retrying SCSI opcode={}({:#x}) after recovery: {}",
                        Self::scsi_opcode_name(command.first().copied().unwrap_or(0xff)),
                        command.first().copied().unwrap_or(0xff),
                        error
                    );
                    self.recover_bot(error)?;
                    recovered = true;
                }
                Err(error) => return Err(error),
            }
        }
    }

    fn read_sectors(&self, request: &mut BlockIORequest) -> Result<(), &'static str> {
        let sector_size = *self.sector_size.lock();
        let sector_count = *self.sector_count.lock();
        if sector_size == 0 {
            return Err("USB storage sector size not initialized");
        }
        if request.sector_count == 0 {
            request.buffer.clear();
            return Ok(());
        }
        if request.sector >= sector_count
            || request.sector_count > sector_count.saturating_sub(request.sector)
        {
            return Err("USB storage read out of range");
        }

        let total_len = request
            .sector_count
            .checked_mul(sector_size)
            .ok_or("USB storage read length overflow")?;
        if request.buffer.len() != total_len {
            request.buffer.resize(total_len, 0);
        }

        let max_blocks = (USB_BULK_MAX_TRANSFER / sector_size)
            .max(1)
            .min(u16::MAX as usize);
        let mut done_blocks = 0usize;
        while done_blocks < request.sector_count {
            let blocks = (request.sector_count - done_blocks).min(max_blocks);
            let bytes = blocks * sector_size;
            let pages = bytes.div_ceil(crate::environment::PAGE_SIZE);
            let mut buffer = self
                .controller
                .dma_alloc_pages(pages)
                .ok_or("Failed to allocate USB read buffer")?;
            unsafe {
                core::ptr::write_bytes(
                    buffer.as_vaddr() as *mut u8,
                    0,
                    pages * crate::environment::PAGE_SIZE,
                );
            }

            let lba = request.sector + done_blocks;
            let command = scsi_rw10_command(SCSI_READ_10, lba, blocks)?;
            self.scsi_command(&command, Some((&mut buffer, bytes, true)))?;

            let dst_offset = done_blocks * sector_size;
            unsafe {
                let src = core::slice::from_raw_parts(buffer.as_vaddr() as *const u8, bytes);
                request.buffer[dst_offset..dst_offset + bytes].copy_from_slice(src);
            }
            done_blocks += blocks;
        }

        Ok(())
    }

    fn write_sectors(&self, request: &mut BlockIORequest) -> Result<(), &'static str> {
        let sector_size = *self.sector_size.lock();
        let sector_count = *self.sector_count.lock();
        if sector_size == 0 {
            return Err("USB storage sector size not initialized");
        }
        if request.sector_count == 0 {
            return Ok(());
        }
        if request.sector >= sector_count
            || request.sector_count > sector_count.saturating_sub(request.sector)
        {
            return Err("USB storage write out of range");
        }

        let total_len = request
            .sector_count
            .checked_mul(sector_size)
            .ok_or("USB storage write length overflow")?;
        if request.buffer.len() < total_len {
            return Err("USB storage write buffer too small");
        }

        let max_blocks = (USB_BULK_MAX_TRANSFER / sector_size)
            .max(1)
            .min(u16::MAX as usize);
        let mut done_blocks = 0usize;
        while done_blocks < request.sector_count {
            let blocks = (request.sector_count - done_blocks).min(max_blocks);
            let bytes = blocks * sector_size;
            let pages = bytes.div_ceil(crate::environment::PAGE_SIZE);
            let mut buffer = self
                .controller
                .dma_alloc_pages(pages)
                .ok_or("Failed to allocate USB write buffer")?;
            let src_offset = done_blocks * sector_size;
            unsafe {
                core::ptr::write_bytes(
                    buffer.as_vaddr() as *mut u8,
                    0,
                    pages * crate::environment::PAGE_SIZE,
                );
                let dst = core::slice::from_raw_parts_mut(buffer.as_vaddr() as *mut u8, bytes);
                dst.copy_from_slice(&request.buffer[src_offset..src_offset + bytes]);
            }

            let lba = request.sector + done_blocks;
            let command = scsi_rw10_command(SCSI_WRITE_10, lba, blocks)?;
            self.scsi_command(&command, Some((&mut buffer, bytes, false)))?;

            done_blocks += blocks;
        }

        Ok(())
    }

    fn process_request(&self, request: &mut BlockIORequest) -> Result<(), &'static str> {
        match request.request_type {
            BlockIORequestType::Read => self.read_sectors(request),
            BlockIORequestType::Write => self.write_sectors(request),
        }
    }
}

impl Device for UsbMassStorageBlockDevice {
    fn device_type(&self) -> crate::device::DeviceType {
        crate::device::DeviceType::Block
    }

    fn name(&self) -> &'static str {
        "usb-storage"
    }

    fn as_any(&self) -> &dyn Any {
        self
    }

    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }

    fn as_block_device(&self) -> Option<&dyn BlockDevice> {
        Some(self)
    }

    fn into_block_device(self: Arc<Self>) -> Option<Arc<dyn BlockDevice>> {
        Some(self)
    }
}

impl BlockDevice for UsbMassStorageBlockDevice {
    fn get_disk_name(&self) -> &'static str {
        "usb-storage"
    }

    fn get_disk_size(&self) -> usize {
        let sector_count = *self.sector_count.lock();
        let sector_size = *self.sector_size.lock();
        sector_count.saturating_mul(sector_size)
    }

    fn get_sector_size(&self) -> usize {
        *self.sector_size.lock()
    }

    fn enqueue_request(&self, request: Box<BlockIORequest>) {
        self.request_queue.lock().push_back(request);
    }

    fn process_requests(&self) -> Vec<BlockIOResult> {
        let requests = {
            let mut queue = self.request_queue.lock();
            let mut requests = Vec::new();
            while let Some(request) = queue.pop_front() {
                requests.push(request);
            }
            requests
        };

        self.submit_requests(requests)
    }

    fn submit_requests(&self, requests: Vec<Box<BlockIORequest>>) -> Vec<BlockIOResult> {
        let mut results = Vec::with_capacity(requests.len());
        for mut request in requests {
            let result = self.process_request(&mut request);
            results.push(BlockIOResult { request, result });
        }
        results
    }
}

impl ControlOps for UsbMassStorageBlockDevice {
    fn control(&self, _command: u32, _arg: usize) -> Result<i32, &'static str> {
        Err("Control operations not supported")
    }
}

impl MemoryMappingOps for UsbMassStorageBlockDevice {
    fn get_mapping_info(
        &self,
        _offset: usize,
        _length: usize,
    ) -> Result<MemoryMappingInfo, &'static str> {
        Err("Memory mapping not supported by USB storage")
    }

    fn on_mapped(&self, _vaddr: usize, _paddr: u64, _length: usize, _offset: usize) {}

    fn on_unmapped(&self, _vaddr: usize, _length: usize) {}

    fn supports_mmap(&self) -> bool {
        false
    }
}

impl Selectable for UsbMassStorageBlockDevice {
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

/// Decodes a memory BAR into a normalized MMIO description.
pub fn decode_mmio_bar(low: u32, high: Option<u32>) -> Option<PciBar> {
    // Bit 0 indicates I/O space (1) or memory space (0)
    if (low & 0x1) != 0 {
        return None; // I/O BAR, not supported
    }

    let bar_type = (low >> 1) & 0x3;
    let is_64bit = bar_type == 0x2;
    let prefetchable = (low & 0x8) != 0;

    let base = if is_64bit {
        let high = high? as u64;
        (high << 32) | ((low & !0xf) as u64)
    } else {
        (low & !0xf) as u64
    };

    Some(PciBar {
        base,
        size: 0, // Size needs to be determined separately
        is_memory: true,
        is_64bit,
        prefetchable,
    })
}

/// Determine BAR size by writing 0xFFFFFFFF and reading back
fn determine_bar_size(
    config: &PciConfig,
    addr: &crate::device::pci::PciAddress,
    bar_offset: usize,
) -> usize {
    let original_low = config.read_u32(addr, bar_offset);
    if (original_low & 0x1) != 0 {
        return 0;
    }

    let is_64bit = (original_low & 0x6) == 0x4;
    let probe_low = (original_low & 0xF) | 0xFFFF_FFF0;

    if is_64bit {
        let original_high = config.read_u32(addr, bar_offset + 4);

        config.write_u32(addr, bar_offset, probe_low);
        config.write_u32(addr, bar_offset + 4, 0xFFFF_FFFF);

        let size_low = config.read_u32(addr, bar_offset);
        let size_high = config.read_u32(addr, bar_offset + 4);

        config.write_u32(addr, bar_offset, original_low);
        config.write_u32(addr, bar_offset + 4, original_high);

        let mask = ((size_high as u64) << 32) | (u64::from(size_low) & 0xFFFF_FFF0);
        if mask == 0 {
            return 0;
        }

        (!mask).wrapping_add(1) as usize
    } else {
        config.write_u32(addr, bar_offset, probe_low);

        let size_low = config.read_u32(addr, bar_offset);

        config.write_u32(addr, bar_offset, original_low);

        let mask = size_low & 0xFFFF_FFF0;
        if mask == 0 {
            return 0;
        }

        (!mask).wrapping_add(1) as usize
    }
}

impl UsbHostController for XhciController {}

/// xHCI driver instance container
static NEXT_USB_HOST_ID: AtomicUsize = AtomicUsize::new(1);
static XHCI_WORKER_STARTED: AtomicBool = AtomicBool::new(false);
static XHCI_WORKER_WAKER: crate::sync::Waker =
    crate::sync::Waker::new_uninterruptible("xhci-worker");
static XHCI_WORKER_CONTROLLERS: Once<IrqSpinLock<Vec<Weak<XhciController>>>> = Once::new();

fn xhci_worker_controllers() -> &'static IrqSpinLock<Vec<Weak<XhciController>>> {
    XHCI_WORKER_CONTROLLERS.call_once(|| IrqSpinLock::new(Vec::new()))
}

// Keep a bounded burst of IRQ/TX work on the worker before a voluntary yield.
// Waiting when drained remains interrupt-driven; this is not an idle poll.
const XHCI_WORKER_PASS_BUDGET: usize = 4;

fn xhci_worker_entry() {
    // Preserve allocation capacity across wakes. Strong controller references
    // are still released before either sleeping or yielding.
    let mut controllers = Vec::new();
    let mut consecutive_passes = 0;
    loop {
        {
            let mut registered = xhci_worker_controllers().lock();
            registered.retain(|weak| {
                if let Some(controller) = weak.upgrade() {
                    controllers.push(controller);
                    true
                } else {
                    false
                }
            });
        }

        let mut processed = false;
        for controller in &controllers {
            processed |= controller.process_deferred_interrupt_work();
        }
        controllers.clear();
        if processed {
            consecutive_passes += 1;
            if consecutive_passes < XHCI_WORKER_PASS_BUDGET {
                continue;
            }
            // Event/TX batches are individually bounded. Cap consecutive
            // passes too, so continuously active endpoints cannot starve
            // protocol tasks. All controller/registry locks are released.
            consecutive_passes = 0;
            let Some(task) = crate::task::mytask() else {
                crate::arch::instruction::idle();
            };
            crate::sched::scheduler::schedule(task.get_trapframe());
            continue;
        }

        consecutive_passes = 0;
        let Some(task) = crate::task::mytask() else {
            crate::arch::instruction::idle();
        };
        XHCI_WORKER_WAKER.wait(task.get_id(), task.get_trapframe());
    }
}

fn register_xhci_worker_controller(controller: &Arc<XhciController>) {
    xhci_worker_controllers()
        .lock()
        .push(Arc::downgrade(controller));
    if XHCI_WORKER_STARTED
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        return;
    }

    let task = crate::task::new_kernel_task(String::from("xhci-worker"), 1, xhci_worker_entry);
    task.init();
    crate::sched::scheduler::add_task(task, crate::arch::get_cpu().get_cpuid());
}

impl InterruptCapableDevice for XhciController {
    fn handle_interrupt(&self) -> crate::interrupt::InterruptResult<()> {
        let _ = self.claim_interrupt()?;
        Ok(())
    }

    fn interrupt_id(&self) -> Option<InterruptId> {
        *self.interrupt_id.lock()
    }

    fn claim_interrupt(&self) -> crate::interrupt::InterruptResult<InterruptClaim> {
        // Deferred xHCI delivery is owned by the interrupt core: it masks the
        // external line, completes controller EOI, and only then hands a token
        // to the worker. Keep this hard-IRQ path free of xHCI MMIO so platform
        // controllers do not inherit PCI INTx acknowledgement assumptions.
        if self.deferred_interrupt_mode.load(Ordering::Acquire) {
            crate::breadcrumb::drop(crate::breadcrumb::XHCI_IRQ_DONE, self.mmio_base as u64, 0);
            return Ok(InterruptClaim::Deferred);
        }

        let status = self.operational.read_usbsts();
        let pending = status & (USBSTS_EVENT_INTERRUPT | USBSTS_PORT_CHANGE_DETECT);
        crate::breadcrumb::drop(
            crate::breadcrumb::XHCI_IRQ_STATUS,
            self.mmio_base as u64,
            status as u64,
        );
        if pending == 0 {
            return Ok(InterruptClaim::NotMine);
        }

        let port_change = (pending & USBSTS_PORT_CHANGE_DETECT) != 0;
        self.mask_primary_interrupter();
        self.acknowledge_interrupt_status(pending);
        crate::breadcrumb::drop(
            crate::breadcrumb::XHCI_IRQ_ACK_DONE,
            self.mmio_base as u64,
            pending as u64,
        );
        if port_change {
            crate::breadcrumb::drop(
                crate::breadcrumb::XHCI_IRQ_PORT,
                self.mmio_base as u64,
                status as u64,
            );
        }

        self.queue_interrupt_work(port_change);
        crate::breadcrumb::drop(
            crate::breadcrumb::XHCI_IRQ_DONE,
            self.mmio_base as u64,
            pending as u64,
        );
        Ok(InterruptClaim::Handled)
    }

    fn deferred_interrupt_ready(&self, completion: DeferredInterruptCompletion) {
        self.deferred_interrupt_completions
            .lock()
            .push_back(completion);
        self.queue_interrupt_work(false);
    }
}

fn imod_interval_ticks(interval_ns: u32) -> Result<u16, &'static str> {
    // Round down like Linux's nanosecond setter, but reject unrepresentable values.
    if interval_ns > u32::from(u16::MAX) * 250 {
        return Err("xHCI interrupt moderation interval exceeds hardware range");
    }
    Ok((interval_ns / 250) as u16)
}

fn initialize_xhci_controller(
    mmio_vaddr: usize,
    dma_context: DmaContext,
    imod_interval: Option<u16>,
) -> Result<Arc<XhciController>, &'static str> {
    println!("[xHCI] Binding platform xHCI at {:#x}", mmio_vaddr);

    let controller = Arc::new(XhciController::new_with_dma_context(
        mmio_vaddr,
        dma_context,
    )?);
    let host_id = NEXT_USB_HOST_ID.fetch_add(1, Ordering::SeqCst) as u32;
    controller.host_id.store(host_id, Ordering::Release);
    controller
        .self_weak
        .get_or_init(|| Arc::downgrade(&controller));

    controller.init_with_imod_interval(imod_interval)?;
    controller.start()?;

    match controller.enumerate_ports() {
        Ok(count) => println!("[xHCI] Enumerated {} device(s)", count),
        Err(error) => println!("[xHCI] Enumeration deferred: {}", error),
    }
    controller.attach_mass_storage_devices();
    register_xhci_worker_controller(&controller);

    Ok(controller)
}

fn register_xhci_host(controller: Arc<XhciController>) {
    let host_id = controller.host_id.load(Ordering::Acquire);
    let host: Arc<dyn UsbHostController> = controller.clone();
    DeviceManager::get_manager().register_usb_host(host_id, host);

    println!("[xHCI] Platform controller registered successfully");
}

/// Bind a platform MMIO xHCI controller.
///
/// # Arguments
///
/// * `mmio_vaddr` - Kernel virtual address of the xHCI MMIO register block.
/// * `interrupt` - Platform interrupt ID for the controller. `None` is rejected
///   because asynchronous xHCI completions require an interrupt source.
/// * `dma_context` - DMA mapping context for xHCI-owned rings and contexts.
///
/// # Returns
///
/// `Ok(())` when the controller is initialized and registered.
pub fn bind_xhci_mmio(
    mmio_vaddr: usize,
    interrupt: Option<InterruptId>,
    dma_context: DmaContext,
) -> Result<(), &'static str> {
    bind_xhci_mmio_with_imod_interval_ns(mmio_vaddr, interrupt, dma_context, None)
}

/// Bind a platform controller with an optional interrupt moderation interval.
///
/// `imod_interval_ns` uses nanoseconds, rounded down to 250 ns ticks. Values
/// above 65535 ticks are rejected before accessing MMIO. `None` preserves the
/// controller's reset policy, as does the existing generic/PCI binding.
/// The override is applied after reset and before enabling interrupter 0.
pub fn bind_xhci_mmio_with_imod_interval_ns(
    mmio_vaddr: usize,
    interrupt: Option<InterruptId>,
    dma_context: DmaContext,
    imod_interval_ns: Option<u32>,
) -> Result<(), &'static str> {
    let interrupt_id = interrupt.ok_or("xHCI requires an interrupt source")?;
    let imod_interval = imod_interval_ns.map(imod_interval_ticks).transpose()?;
    let controller = initialize_xhci_controller(mmio_vaddr, dma_context, imod_interval)?;

    controller
        .deferred_interrupt_mode
        .store(true, Ordering::Release);
    InterruptManager::global()
        .register_interrupt_device(interrupt_id, controller.clone())
        .map_err(|_| "Failed to register xHCI interrupt device")?;
    controller.enable_interrupts(interrupt_id)?;
    InterruptManager::global()
        .enable_external_interrupt(interrupt_id, crate::arch::get_cpu().get_cpuid() as u32)
        .map_err(|_| "Failed to enable xHCI interrupt")?;
    println!("[xHCI] Registered IRQ {}", interrupt_id);

    register_xhci_host(controller);
    Ok(())
}

fn probe_xhci(device: &PciDeviceInfo) -> Result<(), &'static str> {
    println!(
        "[xHCI] Probing device: {:04x}:{:04x}",
        device.vendor_id(),
        device.device_id()
    );

    let config = device.config();
    let addr = device.address();

    // Enable bus mastering
    let command = config.read_u16(&addr, config::offset::COMMAND);
    config.write_u16(
        &addr,
        config::offset::COMMAND,
        command | config::command::BUS_MASTER | config::command::INTERRUPT_DISABLE,
    );
    println!("[xHCI] Bus mastering enabled");

    // Enable memory access
    let command = config.read_u16(&addr, config::offset::COMMAND);
    config.write_u16(
        &addr,
        config::offset::COMMAND,
        command | config::command::MEMORY_SPACE | config::command::INTERRUPT_DISABLE,
    );
    println!("[xHCI] Memory access enabled");

    // Read BAR0 (and BAR1 if 64-bit)
    let bar0_raw = config.read_u32(&addr, config::offset::BAR0);
    let bar = decode_mmio_bar(bar0_raw, None);

    let bar = match bar {
        Some(b) => b,
        None => {
            // Try 64-bit BAR
            let bar1_raw = config.read_u32(&addr, config::offset::BAR0 + 4);
            decode_mmio_bar(bar0_raw, Some(bar1_raw)).ok_or("Failed to decode xHCI BAR0")?
        }
    };

    println!("[xHCI] BAR0: base={:#x}, 64-bit={}", bar.base, bar.is_64bit);

    // Determine BAR size
    let bar_size = determine_bar_size(&config, &addr, config::offset::BAR0);
    println!("[xHCI] BAR0 size: {:#x}", bar_size);

    // Map MMIO region
    let mmio_size = if bar_size > 0 { bar_size } else { 0x10000 }; // Default 64KB
    let mmio_vaddr =
        vm::ioremap(bar.base, mmio_size).map_err(|_| "Failed to map xHCI MMIO region")?;

    println!("[xHCI] MMIO mapped at {:#x}", mmio_vaddr);

    let routed_irq = device.routed_irq();
    let interrupt_line = routed_irq.unwrap_or_else(|| device.interrupt_line() as InterruptId);
    let interrupt_pin = device.interrupt_pin();
    println!(
        "[xHCI] IRQ routing: config_line={} pin={} routed_irq={:?}",
        device.interrupt_line(),
        interrupt_pin,
        routed_irq
    );
    let interrupt_id = if interrupt_line != 0 && interrupt_line != 0xff && interrupt_pin != 0 {
        println!(
            "[xHCI] Registered IRQ {} (pin {})",
            interrupt_line, interrupt_pin
        );
        interrupt_line
    } else {
        return Err("xHCI requires usable PCI interrupt routing");
    };

    let controller = initialize_xhci_controller(mmio_vaddr, DmaContext::direct(), None)?;

    controller.enable_interrupts(interrupt_id)?;
    let source = PciIntxInterruptSource::new(device, controller.clone())
        .ok_or("Failed to create xHCI INTx source")?;
    let source: Arc<dyn crate::interrupt::MaskableInterruptSource> = Arc::new(source);
    InterruptManager::global()
        .register_and_enable_interrupt_source(source, crate::arch::get_cpu().get_cpuid() as u32)
        .map_err(|_| "Failed to register xHCI interrupt device")?;
    // Registration clears stale source state by invoking the handler without
    // a deferred completion token. Switch to oneshot/deferred delivery only
    // after that lifecycle step has completed.
    controller
        .deferred_interrupt_mode
        .store(true, Ordering::Release);
    println!("[xHCI] Registered IRQ {}", interrupt_id);

    register_xhci_host(controller);
    Ok(())
}

/// Remove function for xHCI PCI devices
fn remove_xhci(_device: &PciDeviceInfo) -> Result<(), &'static str> {
    // TODO: Implement proper cleanup
    Ok(())
}

/// Register the xHCI driver with the device manager
fn register_driver() {
    // Match xHCI class code (0x0C0330)
    let id_table = alloc::vec![PciDeviceId::from_class(XHCI_CLASS_CODE, 0xFFFFFF),];

    let driver = PciDeviceDriver::new("xhci", id_table, probe_xhci, remove_xhci);

    DeviceManager::get_manager().register_driver(Box::new(driver), DriverPriority::Standard);
}

driver_initcall!(register_driver);

#[cfg(test)]
mod tests {
    use super::*;
    use crate::device::pci::PciAddress;

    #[test_case]
    fn completion_poll_preserves_fast_path_then_sleeps_in_bounded_steps() {
        assert_eq!(completion_wait_duration_us(1_000, 1_099, None, true), None);
        assert_eq!(
            completion_wait_duration_us(1_000, 1_100, None, true),
            Some(1_000)
        );
        assert_eq!(
            completion_wait_duration_us(1_000, 50_000, None, true),
            Some(1_000)
        );
    }

    #[test_case]
    fn completion_poll_clips_sleep_to_the_original_deadline() {
        assert_eq!(
            completion_wait_duration_us(1_000, 1_200, Some(1_273), true),
            Some(73)
        );
        assert_eq!(
            completion_wait_duration_us(1_000, 1_273, Some(1_273), true),
            None
        );
        assert_eq!(
            completion_wait_duration_us(1_000, 1_300, Some(1_273), true),
            None
        );
        let started = 1_000;
        let deadline = started + USB_SET_ADDRESS_SETTLE_US;
        let mut now = started + XHCI_COMPLETION_SPIN_US;
        while now < deadline {
            now += completion_wait_duration_us(started, now, Some(deadline), true).unwrap();
        }
        assert_eq!(now, deadline);
    }

    #[test_case]
    fn completion_poll_never_sleeps_in_atomic_context() {
        assert_eq!(
            completion_wait_duration_us(1_000, 50_000, None, false),
            None
        );
        let ring_lock = IrqSpinLock::new(());
        let guard = ring_lock.lock();
        assert_eq!(
            completion_wait_duration_us(
                1_000,
                50_000,
                None,
                crate::sync::preemptible() && crate::interrupt::are_interrupts_enabled()
            ),
            None
        );
        drop(guard);
        crate::interrupt::with_interrupts_disabled(|| {
            assert_eq!(
                completion_wait_duration_us(
                    1_000,
                    50_000,
                    None,
                    crate::sync::preemptible() && crate::interrupt::are_interrupts_enabled()
                ),
                None
            );
        });
    }

    fn sample_xhci_device() -> PciDeviceInfo {
        PciDeviceInfo::new(
            PciAddress::new(0, 0, 5, 0),
            0,
            0x8086,
            0x1e31,
            XHCI_CLASS_CODE,
            0x01,
            0,
            0,
            11,
            1,
            None,
            "xhci-controller",
            1,
        )
    }

    fn transfer_event_for_test(
        slot_id: u8,
        endpoint_id: u8,
        trb_dma: u64,
        completion_code: u8,
        remaining: u32,
    ) -> Trb {
        Trb {
            parameter: trb_dma as u64,
            status: (remaining & 0x00ff_ffff) | (u32::from(completion_code) << 24),
            control: ((TrbType::TransferEvent as u32) << 10)
                | (u32::from(endpoint_id) << 16)
                | (u32::from(slot_id) << 24),
        }
    }

    fn command_completion_for_test(command_trb_dma: u64) -> Trb {
        Trb {
            parameter: command_trb_dma as u64,
            status: u32::from(COMMAND_COMPLETION_SUCCESS) << 24,
            control: (TrbType::CommandCompletionEvent as u32) << 10,
        }
    }

    #[cfg(feature = "network")]
    #[test_case]
    fn cdc_ncm_mac_prefers_descriptor_string_without_calling_fallback() {
        let descriptor_mac = MacAddress::new([0x02, 0x11, 0x22, 0x33, 0x44, 0x55]);
        let stale_control_response = MacAddress::new([0x1c, 0x00, 0x01, 0x00, 0x00, 0x80]);
        let mut fallback_called = false;

        let selected = prefer_cdc_ncm_descriptor_mac(Ok(descriptor_mac), || {
            fallback_called = true;
            Ok(stale_control_response)
        })
        .unwrap();

        assert_eq!(selected, descriptor_mac);
        assert!(!fallback_called);
    }

    #[cfg(feature = "network")]
    #[test_case]
    fn cdc_ncm_mac_uses_control_request_as_descriptor_fallback() {
        let control_mac = MacAddress::new([0x02, 0xaa, 0xbb, 0xcc, 0xdd, 0xee]);

        let selected =
            prefer_cdc_ncm_descriptor_mac(Err("CDC Ethernet MAC string is unavailable"), || {
                Ok(control_mac)
            })
            .unwrap();

        assert_eq!(selected, control_mac);
    }

    #[test_case]
    fn control_td_waits_past_data_short_packet_for_status_completion() {
        let setup_dma = 0x1000;
        let data_dma = 0x1010;
        let status_dma = 0x1020;
        let short_event =
            transfer_event_for_test(3, EP0_DCI, data_dma, TRANSFER_EVENT_SHORT_PACKET, 251);
        let status_event =
            transfer_event_for_test(3, EP0_DCI, status_dma, COMMAND_COMPLETION_SUCCESS, 0);

        assert_eq!(
            classify_transfer_td_event(short_event, 3, EP0_DCI, setup_dma, status_dma),
            TransferTdEventDisposition::IntermediateShortPacket
        );
        assert_eq!(
            classify_transfer_td_event(status_event, 3, EP0_DCI, setup_dma, status_dma),
            TransferTdEventDisposition::Complete
        );
        assert_eq!(
            TransferTdCompletion {
                event: status_event,
                short_packet_event: Some(short_event),
            }
            .remaining_length(),
            251
        );
    }

    #[test_case]
    fn control_td_rejects_another_requests_status_event() {
        let stale_status_event =
            transfer_event_for_test(3, EP0_DCI, 0x0ff0, COMMAND_COMPLETION_SUCCESS, 0);

        assert_eq!(
            classify_transfer_td_event(stale_status_event, 3, EP0_DCI, 0x1000, 0x1020),
            TransferTdEventDisposition::Unrelated
        );
    }

    #[test_case]
    fn timed_out_endpoint_recovery_skips_to_the_producer_cycle() {
        assert_eq!(transfer_ring_dequeue_pointer(0x8000, 3, true), 0x8031);
        assert_eq!(transfer_ring_dequeue_pointer(0x8000, 4, false), 0x8040);
    }

    #[test_case]
    fn selecting_the_active_usb_configuration_is_idempotent() {
        assert_eq!(configuration_request_needed(None, 1), Ok(true));
        assert_eq!(configuration_request_needed(Some(1), 1), Ok(false));
        assert!(configuration_request_needed(Some(1), 2).is_err());
    }

    #[test_case]
    fn adding_composite_endpoints_never_shrinks_context_entries() {
        assert_eq!(context_entries_after_endpoint_add(7, 3), 7);
        assert_eq!(context_entries_after_endpoint_add(3, 7), 7);
    }

    #[test_case]
    fn rejected_interrupt_report_diagnostic_prefix_is_bounded() {
        assert_eq!(interrupt_report_prefix(&[1, 2, 3]), &[1, 2, 3]);
        assert_eq!(
            interrupt_report_prefix(&[0, 1, 2, 3, 4, 5, 6, 7, 8]),
            &[0, 1, 2, 3, 4, 5, 6, 7]
        );
    }

    #[test_case]
    fn rejected_interrupt_report_diagnostics_limit_detail_and_summarize() {
        let mut diagnostics = RejectedReportDiagnostics::default();
        for _ in 0..INTERRUPT_REPORT_REJECTION_DETAIL_LIMIT {
            assert_eq!(diagnostics.record_rejection(), RejectedReportLog::Detail);
        }
        for _ in 1..INTERRUPT_REPORT_REJECTION_SUMMARY_INTERVAL {
            assert_eq!(diagnostics.record_rejection(), RejectedReportLog::Suppress);
        }
        assert_eq!(
            diagnostics.record_rejection(),
            RejectedReportLog::Summary {
                suppressed: INTERRUPT_REPORT_REJECTION_SUMMARY_INTERVAL
            }
        );
        assert_eq!(diagnostics.record_rejection(), RejectedReportLog::Suppress);
    }

    #[test_case]
    fn five_hundred_rejected_interrupt_reports_emit_only_five_logs() {
        let mut diagnostics = RejectedReportDiagnostics::default();
        let emitted = (0..500)
            .filter(|_| diagnostics.record_rejection() != RejectedReportLog::Suppress)
            .count();

        assert_eq!(emitted, 5);
    }

    #[test_case]
    fn failed_transfer_endpoint_state_classifies_halting_and_unknown_codes() {
        assert_eq!(
            failed_transfer_endpoint_state(TRANSFER_EVENT_BABBLE_DETECTED_ERROR),
            FailedTransferEndpointState::Halted
        );
        assert_eq!(
            failed_transfer_endpoint_state(TRANSFER_EVENT_USB_TRANSACTION_ERROR),
            FailedTransferEndpointState::Halted
        );
        assert_eq!(
            failed_transfer_endpoint_state(TRANSFER_EVENT_STALL_ERROR),
            FailedTransferEndpointState::Halted
        );
        assert_eq!(
            failed_transfer_endpoint_state(0xff),
            FailedTransferEndpointState::Unknown
        );
    }

    #[test_case]
    fn command_completion_matches_only_its_submitted_trb() {
        let completion = command_completion_for_test(0x9030);
        assert!(command_completion_matches(completion, 0x9030));
        assert!(!command_completion_matches(completion, 0x9020));
        assert!(!command_completion_matches(
            transfer_event_for_test(1, EP0_DCI, 0x9030, COMMAND_COMPLETION_SUCCESS, 0),
            0x9030
        ));
    }

    #[test_case]
    fn test_xhci_pci_class_match() {
        let device = sample_xhci_device();
        let id = PciDeviceId::from_class(XHCI_CLASS_CODE, 0xFFFFFF);
        assert!(id.matches(&device));
    }

    #[test_case]
    fn test_decode_32bit_mmio_bar() {
        let bar = decode_mmio_bar(0xfedc_0000, None).unwrap();
        assert_eq!(bar.base, 0xfedc_0000u64);
        assert!(bar.is_memory);
        assert!(!bar.is_64bit);
    }

    #[test_case]
    fn test_decode_64bit_mmio_bar() {
        let bar = decode_mmio_bar(0x1234_0004, Some(0x0000_0001)).unwrap();
        assert_eq!(bar.base, 0x0000_0001_1234_0000u64);
        assert!(bar.is_64bit);
    }

    #[test_case]
    fn test_reject_io_bar() {
        assert!(decode_mmio_bar(0x0000_1001, None).is_none());
    }

    #[test_case]
    fn test_xhci_capabilities_layout() {
        // Verify capability struct size is reasonable
        assert!(size_of::<XhciCapabilities>() <= 64);
    }

    #[test_case]
    fn test_pci_bar_struct_size() {
        // Verify PciBar size
        assert!(size_of::<PciBar>() <= 32);
    }

    #[test_case]
    fn iman_disable_preserves_pending_status_for_worker() {
        assert_eq!(iman_write_value(false, false), 0);
        assert_eq!(iman_write_value(false, true), IMAN_INTERRUPT_PENDING);
        assert_eq!(iman_write_value(true, false), IMAN_INTERRUPT_ENABLE);
    }

    #[test_case]
    fn test_port_status_decodes_rxdetect_unconnected_port() {
        let status = PortStatus::from_portsc(0x2a0);

        assert!(!status.connected);
        assert!(!status.enabled);
        assert_eq!(status.link_state, 5);
        assert!(status.powered);
        assert_eq!(status.speed_raw, 0);
        assert_eq!(status.change_bits, 0);
    }

    #[test_case]
    fn test_port_status_extracts_change_bits() {
        let portsc = PORTSC_CCS | PORTSC_CSC | PORTSC_PLC | PORTSC_CEC;
        let status = PortStatus::from_portsc(portsc);

        assert!(status.connected);
        assert_eq!(status.change_bits, PORTSC_CSC | PORTSC_PLC | PORTSC_CEC);
    }

    #[test_case]
    fn test_portsc_write_preserve_bits_does_not_write_ped_or_changes() {
        let portsc = PORTSC_PP | PORTSC_PED | PORTSC_CSC | PORTSC_PRC | PORTSC_CEC;

        assert_eq!(
            XhciController::portsc_write_preserve_bits(portsc),
            PORTSC_PP
        );
    }

    #[test_case]
    fn test_scsi_read10_command_encoding() {
        let command = scsi_rw10_command(SCSI_READ_10, 0x0102_0304, 0x0506).unwrap();

        assert_eq!(command, [0x28, 0, 0x01, 0x02, 0x03, 0x04, 0, 0x05, 0x06, 0]);
    }

    #[test_case]
    fn test_scsi_write10_command_encoding() {
        let command = scsi_rw10_command(SCSI_WRITE_10, 0x1020_3040, 0x1122).unwrap();

        assert_eq!(command, [0x2a, 0, 0x10, 0x20, 0x30, 0x40, 0, 0x11, 0x22, 0]);
    }

    #[test_case]
    fn test_scsi_rw10_command_rejects_zero_blocks() {
        assert!(scsi_rw10_command(SCSI_READ_10, 0, 0).is_err());
    }
}
