//! # VirtIO Block Device Driver
//!
//! This module provides a driver for VirtIO block devices, implementing the
//! BlockDevice trait for integration with the kernel's block device subsystem.
//!
//! The driver supports basic block operations (read/write) and handles the VirtIO
//! queue management for block device requests.
//!
//! ## Features Support
//!
//! The driver checks for and handles the following VirtIO block device features:
//! - `VIRTIO_BLK_F_BLK_SIZE`: Custom sector size
//! - `VIRTIO_BLK_F_RO`: Read-only device detection
//!
//! ## Implementation Details
//!
//! The driver uses a single virtqueue for processing block I/O requests. Each request
//! consists of three parts:
//! 1. Request header (specifying operation type and sector)
//! 2. Data buffer (for read/write content)
//! 3. Status byte (for operation result)
//!
//! The queue lock covers only submission and collection, never the time the
//! device takes, so CPUs have requests in flight at the same time. The used ring
//! is shared by all of them and completes in any order: whoever reads it, the
//! interrupt handler or a polling submitter, hands each entry to the
//! [`Transfer`] it belongs to. A transfer owns its DMA memory, and the queue
//! keeps it until the device is done with it.

use crate::sync::{IrqRwSpinLock, IrqSpinLock};
use alloc::vec;
use alloc::{boxed::Box, collections::VecDeque, sync::Arc, vec::Vec};

use core::sync::atomic::{AtomicBool, Ordering};
use core::{mem, ptr};

use crate::device::events::InterruptCapableDevice;
use crate::device::{Device, DeviceType};
use crate::drivers::virtio::features::{
    VIRTIO_F_ANY_LAYOUT, VIRTIO_RING_F_EVENT_IDX, VIRTIO_RING_F_INDIRECT_DESC,
};
use crate::environment::PAGE_SIZE;
use crate::interrupt::{InterruptClaim, InterruptId, InterruptResult};
use crate::mem::page::ContiguousPages;
use crate::object::capability::{MemoryMappingOps, Selectable};
use crate::sync::waker::Waker;
use crate::vm::addr::virt_to_phys;
use crate::{
    device::block::{
        BlockDevice,
        request::{BlockIORequest, BlockIORequestType, BlockIOResult},
    },
    drivers::virtio::{
        device::{DeviceStatus, Register, VirtioDevice},
        pci::VirtioPciTransport,
        queue::{DescriptorFlag, VirtQueue},
    },
    object::capability::ControlOps,
};

// VirtIO Block Request Type
const VIRTIO_BLK_T_IN: u32 = 0; // Read
const VIRTIO_BLK_T_OUT: u32 = 1; // Write
// const VIRTIO_BLK_T_FLUSH: u32 = 4;  // Flush

// VirtIO Block Status Codes
const VIRTIO_BLK_S_OK: u8 = 0;
const VIRTIO_BLK_S_IOERR: u8 = 1;
const VIRTIO_BLK_S_UNSUPP: u8 = 2;

// Device Feature bits
// const VIRTIO_BLK_F_SIZE_MAX: u32 = 1;
// const VIRTIO_BLK_F_SEG_MAX: u32 = 2;
// const VIRTIO_BLK_F_GEOMETRY: u32 = 4;
const VIRTIO_BLK_F_RO: u32 = 5;
const VIRTIO_BLK_F_BLK_SIZE: u32 = 6;
const VIRTIO_BLK_F_SCSI: u32 = 7;
// const VIRTIO_BLK_F_FLUSH: u32 = 9;
const VIRTIO_BLK_F_CONFIG_WCE: u32 = 11;
const VIRTIO_BLK_F_MQ: u32 = 12;

// #define VIRTIO_BLK_F_RO              5	/* Disk is read-only */
// #define VIRTIO_BLK_F_SCSI            7	/* Supports scsi command passthru */
// #define VIRTIO_BLK_F_CONFIG_WCE     11	/* Writeback mode available in config */
// #define VIRTIO_BLK_F_MQ             12	/* support more than one vq */
// #define VIRTIO_F_ANY_LAYOUT         27
// #define VIRTIO_RING_F_INDIRECT_DESC 28
// #define VIRTIO_RING_F_EVENT_IDX     29

#[repr(C)]
pub struct VirtioBlkConfig {
    pub capacity: u64,
    pub size_max: u32,
    pub seg_max: u32,
    pub geometry: VirtioBlkGeometry,
    pub blk_size: u32,
    pub topology: VirtioBlkTopology,
    pub writeback: u8,
}

#[repr(C)]
pub struct VirtioBlkGeometry {
    pub cylinders: u16,
    pub heads: u8,
    pub sectors: u8,
}

#[repr(C)]
pub struct VirtioBlkTopology {
    pub physical_block_exp: u8,
    pub alignment_offset: u8,
    pub min_io_size: u16,
    pub opt_io_size: u32,
}

#[repr(C)]
pub struct VirtioBlkReqHeader {
    pub type_: u32,
    pub reserved: u32,
    pub sector: u64,
}

/// Descriptors in the queue. Each request takes [`DESCRIPTORS_PER_REQUEST`].
const QUEUE_SIZE: usize = 128;
const DESCRIPTORS_PER_REQUEST: usize = 3;

/// How long a submitter sleeps before it looks at the queue by itself, in case
/// an interrupt was lost.
const COMPLETION_RECHECK_NS: u64 = 50_000_000;
/// How long a submitter polls before it sleeps. Many requests complete sooner
/// than a task can be switched out and woken again.
const POLL_BEFORE_SLEEP_US: u64 = 50;
/// Polls between two reads of the device status register, which is an exit to
/// the hypervisor.
const POLLS_PER_STATUS_CHECK: u32 = 1 << 16;

/// Offset of the status byte in [`Transfer::control`], after the header.
const STATUS_OFFSET: usize = mem::size_of::<VirtioBlkReqHeader>();

/// One request and the memory the device accesses for it.
struct Transfer {
    /// The request header, then the status byte.
    control: ContiguousPages,
    data: ContiguousPages,
    data_len: usize,
    device_writes_data: bool,
    done: AtomicBool,
}

impl Transfer {
    fn new(request: &BlockIORequest) -> Result<Self, &'static str> {
        let data_len = request.buffer.len();
        let data = ContiguousPages::new(data_len.div_ceil(PAGE_SIZE))
            .ok_or("Failed to allocate data buffer")?;
        let control = ContiguousPages::new(1).ok_or("Failed to allocate request header")?;
        let device_writes_data = matches!(request.request_type, BlockIORequestType::Read);
        let header = VirtioBlkReqHeader {
            type_: if device_writes_data {
                VIRTIO_BLK_T_IN
            } else {
                VIRTIO_BLK_T_OUT
            },
            reserved: 0,
            sector: request.sector as u64,
        };
        // SAFETY: both allocations are exclusively owned here and large enough:
        // the page holds the header, and `data` was sized from the buffer.
        unsafe {
            ptr::write(control.as_ptr().cast::<VirtioBlkReqHeader>(), header);
            if !device_writes_data {
                ptr::copy_nonoverlapping(
                    request.buffer.as_ptr(),
                    data.as_ptr().cast::<u8>(),
                    data_len,
                );
            }
        }
        Ok(Self {
            control,
            data,
            data_len,
            device_writes_data,
            done: AtomicBool::new(false),
        })
    }

    fn is_done(&self) -> bool {
        self.done.load(Ordering::Acquire)
    }

    /// Take the result of a completed transfer into `request`.
    fn finish(&self, request: &mut BlockIORequest) -> Result<(), &'static str> {
        debug_assert!(self.is_done());
        // SAFETY: the device wrote the status before it returned the transfer
        // and does not access its memory again.
        let status =
            unsafe { ptr::read_volatile(self.control.as_ptr().cast::<u8>().add(STATUS_OFFSET)) };
        match status {
            VIRTIO_BLK_S_OK => {
                if self.device_writes_data {
                    // SAFETY: as above; `data` holds `data_len` bytes.
                    let data = unsafe {
                        core::slice::from_raw_parts(self.data.as_ptr().cast::<u8>(), self.data_len)
                    };
                    request.buffer.clear();
                    request.buffer.extend_from_slice(data);
                }
                Ok(())
            }
            VIRTIO_BLK_S_IOERR => Err("I/O error"),
            VIRTIO_BLK_S_UNSUPP => Err("Unsupported request"),
            _ => Err("Unknown error"),
        }
    }
}

/// The virtqueue and the transfers the device holds.
struct RequestQueue {
    ring: VirtQueue<'static>,
    /// Transfers by the first descriptor of their chain.
    in_flight: Vec<Option<Arc<Transfer>>>,
}

impl RequestQueue {
    fn new(size: usize) -> Self {
        Self {
            ring: VirtQueue::new(size),
            in_flight: vec![None; size],
        }
    }

    fn has_room(&self) -> bool {
        self.ring.free_descriptors.len() >= DESCRIPTORS_PER_REQUEST
    }

    /// Give a transfer to the device, which still has to be notified. Returns
    /// `false` when the queue has no room for it.
    fn submit(&mut self, transfer: &Arc<Transfer>) -> bool {
        if !self.has_room() {
            return false;
        }
        let ring = &mut self.ring;
        let mut next = || ring.alloc_desc().expect("free descriptors were counted");
        let (header, data, status) = (next(), next(), next());

        let control = transfer.control.as_paddr();
        ring.desc[header].addr = control;
        ring.desc[header].len = STATUS_OFFSET as u32;
        ring.desc[header].flags = DescriptorFlag::Next as u16;
        ring.desc[header].next = data as u16;

        ring.desc[data].addr = transfer.data.as_paddr();
        ring.desc[data].len = transfer.data_len as u32;
        ring.desc[data].flags = DescriptorFlag::Next as u16;
        if transfer.device_writes_data {
            DescriptorFlag::Write.set(&mut ring.desc[data].flags);
        }
        ring.desc[data].next = status as u16;

        ring.desc[status].addr = control + STATUS_OFFSET as u64;
        ring.desc[status].len = 1;
        ring.desc[status].flags = DescriptorFlag::Write as u16;

        self.in_flight[header] = Some(transfer.clone());
        ring.push(header)
            .expect("the descriptor came from this queue");
        true
    }

    /// Complete every transfer the device has returned, whoever submitted it.
    ///
    /// Returns whether there was any; its submitter then has to be woken.
    fn collect(&mut self) -> bool {
        let mut any = false;
        while let Some(head) = self.ring.pop() {
            let Some(transfer) = self.in_flight.get_mut(head).and_then(Option::take) else {
                crate::println!("[virtio-blk] Unexpected descriptor completion: {}", head);
                continue;
            };
            self.ring.free_desc_chain(head);
            transfer.done.store(true, Ordering::Release);
            any = true;
        }
        any
    }
}

pub struct VirtioBlockDevice {
    base_addr: usize,
    pci_transport: Option<VirtioPciTransport>,
    queue: IrqSpinLock<RequestQueue>,
    /// Submitters waiting for a completion or for room in the queue.
    completion: Arc<Waker>,
    interrupt_id: IrqSpinLock<Option<InterruptId>>,
    /// Whether completions raise an interrupt that is handled.
    interrupts_enabled: AtomicBool,
    capacity: IrqRwSpinLock<u64>,
    sector_size: IrqRwSpinLock<u32>,
    features: IrqRwSpinLock<u64>,
    read_only: IrqRwSpinLock<bool>,
    request_queue: IrqSpinLock<VecDeque<Box<BlockIORequest>>>,
}

impl VirtioBlockDevice {
    pub fn new(base_addr: usize) -> Self {
        Self::new_with_transport(base_addr, None)
    }

    /// Create a VirtIO block device backed by the PCI transport.
    ///
    /// # Arguments
    ///
    /// * `transport` - Mapped VirtIO PCI configuration regions
    ///
    /// # Returns
    ///
    /// A new initialized block device.
    pub fn new_pci(transport: VirtioPciTransport) -> Self {
        Self::new_with_transport(transport.common_cfg, Some(transport))
    }

    fn new_with_transport(base_addr: usize, pci_transport: Option<VirtioPciTransport>) -> Self {
        let mut device = Self {
            base_addr,
            pci_transport,
            queue: IrqSpinLock::new(RequestQueue::new(QUEUE_SIZE)),
            completion: Arc::new(Waker::new_uninterruptible("virtio-blk")),
            interrupt_id: IrqSpinLock::new(None),
            interrupts_enabled: AtomicBool::new(false),
            capacity: IrqRwSpinLock::new(0),
            sector_size: IrqRwSpinLock::new(512), // Default sector size
            features: IrqRwSpinLock::new(0),
            read_only: IrqRwSpinLock::new(false),
            request_queue: IrqSpinLock::new(VecDeque::new()),
        };

        // Initialize the device
        let negotiated_features = match device.init() {
            Ok(features) => features,
            Err(e) => panic!("Failed to initialize Virtio Block Device: {}", e),
        };

        // Read device configuration
        *device.capacity.write() = device.read_config::<u64>(0); // Capacity at offset 0

        // Store negotiated features
        *device.features.write() = negotiated_features;

        // Debug: Check actual negotiated features after init
        #[cfg(test)]
        {
            use crate::println;
            println!(
                "[virtio-blk] Final negotiated features (after init): 0x{:x}",
                negotiated_features
            );
        }

        // Check if block size feature is supported
        if negotiated_features & (1u64 << VIRTIO_BLK_F_BLK_SIZE) != 0 {
            *device.sector_size.write() = device.read_config::<u32>(20); // blk_size at offset 20
        }

        // Check if device is read-only
        *device.read_only.write() = negotiated_features & (1u64 << VIRTIO_BLK_F_RO) != 0;

        device
    }

    /// Let submitters sleep until the device interrupts.
    ///
    /// # Arguments
    ///
    /// * `interrupt_id` - The interrupt this device was registered for.
    pub fn enable_interrupts(&self, interrupt_id: InterruptId) {
        *self.interrupt_id.lock() = Some(interrupt_id);
        self.interrupts_enabled.store(true, Ordering::Release);
    }

    /// Collect completed transfers and wake their submitters.
    fn complete_transfers(&self) {
        let any = self.queue.lock().collect();
        if any {
            self.completion.wake_all();
        }
    }

    /// Whether the caller can sleep until an interrupt: it holds no spin lock
    /// and there is a scheduler to switch to another task.
    #[cfg(scheduler)]
    fn can_sleep(&self) -> bool {
        self.interrupts_enabled.load(Ordering::Acquire)
            && crate::sync::preemptible()
            && crate::sched::scheduler::scheduler_ready(crate::arch::get_cpu().get_cpuid())
    }

    #[cfg(not(scheduler))]
    fn can_sleep(&self) -> bool {
        false
    }

    /// Look for completions until `ready`, at most `polls` times or until
    /// `deadline_us`. Returns whether it became ready.
    fn poll_until(&self, ready: &impl Fn() -> bool, polls: u32, deadline_us: Option<u64>) -> bool {
        for _ in 0..polls {
            self.complete_transfers();
            if ready() {
                return true;
            }
            if deadline_us.is_some_and(|deadline| crate::time::current_time() >= deadline) {
                return false;
            }
            // Leave the queue to other CPUs between two looks at it.
            for _ in 0..32 {
                core::hint::spin_loop();
            }
        }
        false
    }

    /// Wait until `ready`, which may be reported early.
    fn wait_for_progress(&self, ready: impl Fn() -> bool) -> Result<(), &'static str> {
        let progressed = if self.can_sleep()
            && let Some(task) = crate::task::mytask()
        {
            let deadline = crate::time::current_time() + POLL_BEFORE_SLEEP_US;
            self.poll_until(&ready, u32::MAX, Some(deadline))
                || self.completion.clone().wait_with_timeout_until_owned(
                    task.get_id(),
                    task.get_trapframe(),
                    COMPLETION_RECHECK_NS,
                    &ready,
                )
        } else {
            self.poll_until(&ready, POLLS_PER_STATUS_CHECK, None)
        };
        if progressed || ready() {
            return Ok(());
        }
        let status = self.read32_register(Register::Status);
        if DeviceStatus::DeviceNeedReset.is_set(status) || DeviceStatus::Failed.is_set(status) {
            crate::println!("[virtio-blk] Device failed, status={:#x}", status);
            return Err("Block device failed");
        }
        Ok(())
    }

    /// Process several requests, which the device may work on together and
    /// complete in any order.
    fn process_requests_batch(
        &self,
        requests: &mut [Box<BlockIORequest>],
    ) -> Vec<Result<(), &'static str>> {
        crate::profile_scope!("virtio_blk::process_requests_batch");

        let transfers: Vec<_> = requests
            .iter()
            .map(|request| Transfer::new(request).map(Arc::new))
            .collect();
        let mut unsubmitted = transfers.iter().flatten().peekable();
        let mut failure = None;

        while failure.is_none() {
            let (submitted, collected) = {
                let mut queue = self.queue.lock();
                let collected = queue.collect();
                let mut submitted = false;
                while let Some(transfer) = unsubmitted.peek()
                    && queue.submit(transfer)
                {
                    unsubmitted.next();
                    submitted = true;
                }
                (submitted, collected)
            };
            if submitted {
                self.notify(0);
            }
            if collected {
                self.completion.wake_all();
            }

            let waiting_for_room = unsubmitted.peek().is_some();
            let Some(pending) = transfers.iter().flatten().find(|t| !t.is_done()) else {
                break;
            };
            failure = self
                .wait_for_progress(|| {
                    pending.is_done() || (waiting_for_room && self.queue.lock().has_room())
                })
                .err();
        }

        // After a failure the queue keeps the transfers the device did not
        // return, since it may still access their memory.
        transfers
            .iter()
            .zip(requests)
            .map(|(transfer, request)| match transfer {
                Ok(transfer) if transfer.is_done() => transfer.finish(request),
                Ok(_) => Err(failure.unwrap_or("Block request not completed")),
                Err(error) => Err(*error),
            })
            .collect()
    }
}

impl Drop for VirtioBlockDevice {
    fn drop(&mut self) {
        // The device may still write the ring after the last completion, for
        // example the event index. Reset must complete before the ring is freed.
        if self.reset().is_err() {
            crate::println!("[virtio-blk] reset failed; retaining device-owned DMA storage");
            let queue = mem::replace(&mut *self.queue.lock(), RequestQueue::new(1));
            mem::forget(queue);
        }
    }
}

impl MemoryMappingOps for VirtioBlockDevice {
    fn get_mapping_info(
        &self,
        _offset: usize,
        _length: usize,
    ) -> Result<crate::object::capability::MemoryMappingInfo, &'static str> {
        Err("Memory mapping not supported by VirtIO block device")
    }

    fn on_mapped(&self, _vaddr: usize, _paddr: u64, _length: usize, _offset: usize) {
        // VirtIO block devices don't support memory mapping
    }

    fn on_unmapped(&self, _vaddr: usize, _length: usize) {
        // VirtIO block devices don't support memory mapping
    }

    fn supports_mmap(&self) -> bool {
        false
    }
}

impl Device for VirtioBlockDevice {
    fn device_type(&self) -> DeviceType {
        DeviceType::Block
    }

    fn name(&self) -> &'static str {
        "virtio-blk"
    }

    fn as_any(&self) -> &dyn core::any::Any {
        self
    }

    fn as_any_mut(&mut self) -> &mut dyn core::any::Any {
        self
    }

    fn as_block_device(&self) -> Option<&dyn crate::device::block::BlockDevice> {
        Some(self)
    }

    fn into_block_device(
        self: alloc::sync::Arc<Self>,
    ) -> Option<alloc::sync::Arc<dyn crate::device::block::BlockDevice>> {
        Some(self)
    }
}

impl InterruptCapableDevice for VirtioBlockDevice {
    fn handle_interrupt(&self) -> InterruptResult<()> {
        self.claim_interrupt().map(|_| ())
    }

    fn interrupt_id(&self) -> Option<InterruptId> {
        *self.interrupt_id.lock()
    }

    fn claim_interrupt(&self) -> InterruptResult<InterruptClaim> {
        let status = self.read32_register(Register::InterruptStatus);
        if status == 0 {
            // A completion between the read and the acknowledgement below is
            // collected with the earlier one, but its interrupt still comes.
            // Only a PCI line can be shared with another device.
            return Ok(if self.pci_transport.is_some() {
                InterruptClaim::NotMine
            } else {
                InterruptClaim::Handled
            });
        }
        // Acknowledge first: a transfer completed after this raises the
        // interrupt again.
        self.write32_register(Register::InterruptAck, status & 0x03);
        self.complete_transfers();
        Ok(InterruptClaim::Handled)
    }
}

impl Selectable for VirtioBlockDevice {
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

impl VirtioDevice for VirtioBlockDevice {
    fn pci_transport(&self) -> Option<VirtioPciTransport> {
        self.pci_transport
    }

    fn get_base_addr(&self) -> usize {
        self.base_addr
    }

    fn get_virtqueue_count(&self) -> usize {
        1 // We have one virtqueue
    }

    fn get_virtqueue_size(&self, queue_idx: usize) -> usize {
        if queue_idx >= 1 {
            panic!("Invalid queue index for VirtIO block device: {}", queue_idx);
        }

        self.queue.lock().ring.get_queue_size()
    }

    fn get_supported_features(&self, device_features: u64) -> u64 {
        // Accept most features but we might want to be selective
        let mut result = (device_features & u64::from(u32::MAX))
            & !(1u64 << VIRTIO_BLK_F_RO
                | 1u64 << VIRTIO_BLK_F_SCSI
                | 1u64 << VIRTIO_BLK_F_CONFIG_WCE
                | 1u64 << VIRTIO_BLK_F_MQ
                | 1u64 << VIRTIO_F_ANY_LAYOUT
                // The driver neither writes used_event, without which the
                // device would stop interrupting, nor uses indirect tables.
                | 1u64 << VIRTIO_RING_F_EVENT_IDX
                | 1u64 << VIRTIO_RING_F_INDIRECT_DESC);

        if self.pci_transport().is_some() {
            result |=
                device_features & (1u64 << crate::drivers::virtio::features::VIRTIO_F_VERSION_1);
        }

        result
    }

    fn get_queue_desc_addr(&self, queue_idx: usize) -> Option<u64> {
        if queue_idx >= 1 {
            return None;
        }

        let queue = self.queue.lock();
        Some(virt_to_phys(queue.ring.get_raw_ptr() as usize) as u64)
    }

    fn get_queue_driver_addr(&self, queue_idx: usize) -> Option<u64> {
        if queue_idx >= 1 {
            return None;
        }

        let queue = self.queue.lock();
        Some(virt_to_phys(queue.ring.avail.flags as *const _ as usize) as u64)
    }

    fn get_queue_device_addr(&self, queue_idx: usize) -> Option<u64> {
        if queue_idx >= 1 {
            return None;
        }

        let queue = self.queue.lock();
        Some(virt_to_phys(queue.ring.used.flags as *const _ as usize) as u64)
    }
}

impl BlockDevice for VirtioBlockDevice {
    fn get_disk_name(&self) -> &'static str {
        "virtio-blk"
    }

    fn get_disk_size(&self) -> usize {
        let capacity = *self.capacity.read();
        let sector_size = *self.sector_size.read();
        (capacity * sector_size as u64) as usize
    }

    fn get_sector_size(&self) -> usize {
        *self.sector_size.read() as usize
    }

    fn enqueue_request(&self, request: Box<BlockIORequest>) {
        // Enqueue the request
        self.request_queue.lock().push_back(request);
    }

    fn process_requests(&self) -> Vec<BlockIOResult> {
        crate::profile_scope!("virtio_blk::process_requests");
        let mut queue = self.request_queue.lock();

        // Collect all requests first
        let mut requests = Vec::new();
        while let Some(request) = queue.pop_front() {
            requests.push(request);
        }
        drop(queue); // Release the lock early

        self.submit_requests(requests)
    }

    fn submit_requests(&self, mut requests: Vec<Box<BlockIORequest>>) -> Vec<BlockIOResult> {
        crate::profile_scope!("virtio_blk::submit_requests");
        if requests.is_empty() {
            return Vec::new();
        }

        // Process all requests in true batch
        let batch_results = self.process_requests_batch(&mut requests);

        // Convert results back to the expected format
        requests
            .into_iter()
            .zip(batch_results.into_iter())
            .map(|(request, result)| BlockIOResult { request, result })
            .collect()
    }
}

impl ControlOps for VirtioBlockDevice {
    // VirtIO block devices don't support control operations by default
    fn control(&self, _command: u32, _arg: usize) -> Result<i32, &'static str> {
        Err("Control operations not supported")
    }
}

#[cfg(test)]
mod queue_tests {
    use super::*;

    fn read_transfer() -> Arc<Transfer> {
        Arc::new(
            Transfer::new(&BlockIORequest {
                request_type: BlockIORequestType::Read,
                sector: 0,
                sector_count: 1,
                head: 0,
                cylinder: 0,
                buffer: vec![0; 512],
            })
            .unwrap(),
        )
    }

    /// Return the chain at `head` as the device would, with `fill` as its data.
    fn complete(queue: &mut RequestQueue, head: usize, fill: u8) {
        let transfer = queue.in_flight[head].clone().unwrap();
        // SAFETY: the test stands in for the device, which owns this memory.
        unsafe {
            ptr::write_bytes(transfer.data.as_ptr().cast::<u8>(), fill, transfer.data_len);
        }
        let index = *queue.ring.used.idx;
        let slot = index as usize % queue.ring.get_queue_size();
        queue.ring.used.ring[slot].id = head as u32;
        *queue.ring.used.idx = index.wrapping_add(1);
    }

    fn head_of(queue: &RequestQueue, transfer: &Arc<Transfer>) -> usize {
        queue
            .in_flight
            .iter()
            .position(|t| t.as_ref().is_some_and(|t| Arc::ptr_eq(t, transfer)))
            .unwrap()
    }

    #[test_case]
    fn completions_reach_their_transfer_in_any_order() {
        let mut queue = RequestQueue::new(8);
        queue.ring.init();
        let (first, second) = (read_transfer(), read_transfer());
        assert!(queue.submit(&first) && queue.submit(&second));
        assert!(!queue.submit(&read_transfer()), "8 descriptors hold two");

        let (first_head, second_head) = (head_of(&queue, &first), head_of(&queue, &second));
        complete(&mut queue, second_head, 2);
        assert!(queue.collect());
        assert!(second.is_done() && !first.is_done());
        assert!(queue.has_room());

        complete(&mut queue, first_head, 1);
        assert!(queue.collect());
        assert!(first.is_done());
        assert!(!queue.collect());
        assert_eq!(queue.ring.free_descriptors.len(), 8);

        for (transfer, fill) in [(first, 1), (second, 2)] {
            let mut request = BlockIORequest {
                request_type: BlockIORequestType::Read,
                sector: 0,
                sector_count: 1,
                head: 0,
                cylinder: 0,
                buffer: Vec::new(),
            };
            assert!(transfer.finish(&mut request).is_ok());
            assert_eq!(request.buffer, vec![fill; 512]);
        }
    }
}

#[cfg(all(test, target_arch = "riscv64"))]
pub mod tests {
    use super::*;
    use alloc::vec;

    /// Physical address of the VirtIO Block device on QEMU RISC-V virt.
    const VIRTIO_BLK_PADDR: u64 = 0x10001000;

    /// Map the VirtIO Block MMIO region for use in tests.
    fn map_blk() -> usize {
        crate::vm::ioremap(VIRTIO_BLK_PADDR, crate::environment::PAGE_SIZE)
            .expect("ioremap should succeed for VirtIO Block test device")
    }

    #[test_case]
    fn test_virtio_block_device_init() {
        let vaddr = map_blk();
        let device = VirtioBlockDevice::new(vaddr);

        assert_eq!(device.get_disk_name(), "virtio-blk");
        assert_eq!(
            device.get_disk_size(),
            (*device.capacity.read() * *device.sector_size.read() as u64) as usize
        );
        drop(device);
        crate::vm::iounmap(vaddr);
    }

    #[test_case]
    fn test_virtio_block_device() {
        let vaddr = map_blk();
        let device = VirtioBlockDevice::new(vaddr);

        assert_eq!(device.get_disk_name(), "virtio-blk");
        assert_eq!(
            device.get_disk_size(),
            (*device.capacity.read() * *device.sector_size.read() as u64) as usize
        );

        // Test enqueue and process requests
        let sector_size = *device.sector_size.read();
        let request = BlockIORequest {
            request_type: BlockIORequestType::Read,
            sector: 0,
            sector_count: 1,
            head: 0,
            cylinder: 0,
            buffer: vec![0; sector_size as usize],
        };
        device.enqueue_request(Box::new(request));

        let results = device.process_requests();
        assert_eq!(results.len(), 1);

        let result = &results[0];
        assert!(result.result.is_ok());

        // Test that we can read data from the device (without assuming specific content)
        let buffer = &result.request.buffer;
        assert_eq!(buffer.len(), sector_size as usize);

        // For FAT32 filesystem, we should at least check the boot sector signature
        if buffer.len() >= 512 {
            // Check FAT32 boot sector signature at bytes 510-511
            assert_eq!(buffer[510], 0x55);
            assert_eq!(buffer[511], 0xAA);
        }
        drop(device);
        crate::vm::iounmap(vaddr);
    }
}
