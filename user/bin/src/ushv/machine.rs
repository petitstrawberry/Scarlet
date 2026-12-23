//! Puts the machine together, and runs its vCPUs.

use alloc::format;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use scarlet_std::hypervisor::{Vcpu, VcpuExit, VcpuExitReason, Vm, fast_path};
use scarlet_std::{println, thread};

use crate::arch;
use crate::console::Console;
use crate::device::MmioDevice;
use crate::devices::uart::{self, Uart};
use crate::devices::virtio::{self, VirtioDevice, VirtioMmio, block::Block, net::Net, rng::Rng};
use crate::dtb::{self, Description};
use crate::image::Source;
use crate::memory::GuestMemory;
use crate::options::{ConsoleKind, Options};

/// How the guest ends.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum End {
    Off,
    /// The machine does not start over: this is up to who started U-SHV.
    Reset,
}

/// Where the guest finds the devices.
#[derive(Default)]
pub struct Bus(Vec<(u64, u64, Arc<dyn MmioDevice>)>);

impl Bus {
    pub fn add(&mut self, base: u64, size: u64, device: Arc<dyn MmioDevice>) {
        self.0.push((base, size, device));
    }

    /// The device at an address, and the offset in it. The whole access has to be
    /// in its range.
    fn find(&self, address: u64, size: u8) -> Option<(&dyn MmioDevice, u64)> {
        self.0.iter().find_map(|(base, length, device)| {
            let offset = address.checked_sub(*base)?;
            let fits = offset < *length && *length - offset >= u64::from(size);
            fits.then_some((&**device, offset))
        })
    }

    fn read(&self, address: u64, size: u8) -> u64 {
        // As on most hardware, nothing answers.
        self.find(address, size)
            .map_or(u64::MAX, |(device, offset)| device.read(offset, size))
    }

    fn write(&self, address: u64, size: u8, data: u64) {
        if let Some((device, offset)) = self.find(address, size) {
            device.write(offset, size, data);
        }
    }
}

struct Machine {
    memory: Arc<GuestMemory>,
    bus: Bus,
    console: Arc<Console>,
}

/// The slots of the VIRTIO devices, of which the guest sees those in use.
struct Slots<'a> {
    bus: &'a mut Bus,
    interrupts: &'a arch::Interrupts,
    memory: &'a Arc<GuestMemory>,
    used: Vec<(u64, u32)>,
}

impl Slots<'_> {
    fn add<D: VirtioDevice + 'static>(&mut self, device: D) -> Result<Arc<VirtioMmio<D>>, String> {
        let index = self.used.len();
        if index == arch::VIRTIO_SLOTS {
            return Err(format!("there can be {} devices", arch::VIRTIO_SLOTS));
        }
        let base = arch::VIRTIO.0 + index as u64 * arch::VIRTIO_STRIDE;
        let irq = arch::VIRTIO.1 + index as u32;
        let line = self.interrupts.line(irq);
        let device = Arc::new(VirtioMmio::new(device, Arc::clone(self.memory), line));
        self.bus
            .add(base, arch::VIRTIO_STRIDE, Arc::clone(&device) as _);
        self.used.push((base, irq));
        Ok(device)
    }
}

/// Run a guest until it ends, which gives the exit status.
pub fn run(options: &Options) -> Result<i32, String> {
    // The kernel handles PSCI and SBI, and keeps the other vCPUs off until the
    // guest starts them.
    let vm = Arc::new(Vm::create().map_err(|()| "this machine cannot run guests")?);
    vm.set_fast_path(fast_path::FIRMWARE)
        .map_err(|()| "the kernel does not handle firmware calls")?;

    let memory = GuestMemory::new(arch::RAM_BASE, options.memory)
        .ok_or("there is not enough memory for the guest")?;
    let memory = Arc::new(memory);
    // SAFETY: the memory is mapped until the process ends, and only accessed as
    // memory that others change.
    unsafe { vm.add_memory_region(0, memory.base(), memory.size(), memory.host_address()) }
        .map_err(|()| "cannot give the guest its memory")?;

    let mut bus = Bus::default();
    let interrupts = arch::Interrupts::new(&vm, options.vcpus, &mut bus)?;
    let vcpus: Vec<Vcpu> = (0..options.vcpus)
        .map(|id| vm.create_vcpu(id))
        .collect::<Result<_, ()>>()
        .map_err(|()| "cannot create the vCPUs")?;

    let console = Arc::new(Console::new());
    let uart = Arc::new(Uart::new(
        Arc::clone(&console),
        options.console == ConsoleKind::Uart,
        interrupts.line(arch::UART.1),
    ));
    bus.add(arch::UART.0, uart::SIZE, Arc::clone(&uart) as _);

    let mut slots = Slots {
        bus: &mut bus,
        interrupts: &interrupts,
        memory: &memory,
        used: Vec::new(),
    };
    for disk in &options.disks {
        slots.add(Block::open(&disk.path, disk.read_only)?)?;
    }
    let mut nets = Vec::new();
    for net in &options.nets {
        nets.push(slots.add(Net::attach(&net.link, net.mac)?)?);
    }
    if let Some(rng) = Rng::new() {
        slots.add(rng)?;
    }
    let virtio_console = match options.console {
        ConsoleKind::Uart => None,
        ConsoleKind::Virtio => {
            Some(slots.add(virtio::console::Console::new(Arc::clone(&console)))?)
        }
    };
    let virtio = slots.used;

    // Linux wants the device tree within 2 MiB.
    const DTB_SPACE: u64 = 2 << 20;
    const PAGE: u64 = 4096;
    let image = Source::open(&options.image)?.load(&memory)?;
    let dtb = (memory.end() & !(DTB_SPACE - 1)) - DTB_SPACE;
    let mut free_end = dtb;
    let mut initramfs = None;
    if let Some(path) = &options.initramfs {
        let mut source = Source::open(path)?;
        let start = free_end
            .checked_sub(source.size())
            .map_or(0, |start| start & !(PAGE - 1));
        if start < image.end {
            return Err(format!("{} does not fit into the guest's memory", path));
        }
        source.copy_all(&memory, start)?;
        initramfs = Some((start, start + source.size()));
        free_end = start;
    }
    if free_end < image.end {
        return Err("the image leaves no memory for the device tree".into());
    }

    let mut command_line = String::from(match options.console {
        ConsoleKind::Uart => "console=ttyS0",
        ConsoleKind::Virtio => "console=hvc0",
    });
    if !options.append.is_empty() {
        command_line.push(' ');
        command_line.push_str(&options.append);
    }
    let blob = dtb::generate(&Description {
        memory: (memory.base(), memory.size()),
        vcpus: options.vcpus,
        timer_frequency: vm
            .timer_frequency()
            .map_err(|()| "the timer of the guest has no frequency")?,
        command_line: &command_line,
        initramfs,
        virtio: &virtio,
    })
    .map_err(|error| format!("cannot describe the machine: {:?}", error))?;
    memory
        .write(dtb, &blob)
        .ok()
        .filter(|()| blob.len() as u64 <= DTB_SPACE)
        .ok_or("the device tree is too large")?;

    println!(
        "[ushv] booting {} at {:#x}: {} vCPU(s), {} MiB, {} disk(s), {} network device(s)",
        options.image,
        image.entry,
        options.vcpus,
        options.memory >> 20,
        options.disks.len(),
        options.nets.len(),
    );
    arch::set_entry(&vcpus[0], image.entry, dtb).map_err(|()| "cannot start the first vCPU")?;

    let machine = Arc::new(Machine {
        memory,
        bus,
        console: Arc::clone(&console),
    });
    let quit = {
        let machine = Arc::clone(&machine);
        move || {
            machine.console.write(b"\r\n[ushv] ended by the user\r\n");
            machine.exit(0)
        }
    };
    match virtio_console {
        Some(device) => console.start_input(move || device.process(virtio::console::RECEIVE), quit),
        None => console.start_input(move || uart.receive(), quit),
    }

    for net in nets {
        thread::spawn(move || virtio::net::receive(&net));
    }

    // The first vCPU has this thread, and each other one its own.
    let mut vcpus = vcpus.into_iter();
    let first = vcpus.next().ok_or("there is no vCPU")?;
    for vcpu in vcpus {
        let machine = Arc::clone(&machine);
        thread::spawn(move || machine.run_to_end(&vcpu));
    }
    machine.run_to_end(&first)
}

impl Machine {
    /// End the process, and with it the threads of all vCPUs.
    fn exit(&self, code: i32) -> ! {
        self.console.restore();
        scarlet_std::task::exit_group(code)
    }

    fn run_to_end(&self, vcpu: &Vcpu) -> ! {
        match self.run_vcpu(vcpu) {
            Ok(End::Off) => {
                println!("\r\n[ushv] the guest has shut down");
                self.exit(0)
            }
            Ok(End::Reset) => {
                println!("\r\n[ushv] the guest has asked for a reset");
                self.exit(0)
            }
            Err(error) => {
                println!("\r\n[ushv] {}", error);
                self.exit(1)
            }
        }
    }

    fn run_vcpu(&self, vcpu: &Vcpu) -> Result<End, String> {
        const REGISTERS: &str = "cannot access the registers of a vCPU";
        loop {
            let exit = vcpu.run().map_err(|()| "cannot run a vCPU")?;
            match exit.reason {
                VcpuExitReason::MmioRead => {
                    let mmio = exit.mmio;
                    let data = self.bus.read(mmio.address, mmio.size);
                    arch::set_loaded(vcpu, mmio.reg, mmio.loaded(data)).map_err(|()| REGISTERS)?;
                }
                VcpuExitReason::MmioWrite => {
                    let mmio = exit.mmio;
                    self.bus.write(mmio.address, mmio.size, mmio.data);
                }
                VcpuExitReason::FirmwareCall => {
                    let end = arch::handle_firmware_call(vcpu, &self.memory, &self.console)
                        .map_err(|()| REGISTERS)?;
                    if let Some(end) = end {
                        return Ok(end);
                    }
                }
                VcpuExitReason::Shutdown => return Ok(End::Off),
                // The vCPU goes on after these.
                VcpuExitReason::Hlt | VcpuExitReason::VirtualInstruction | VcpuExitReason::Io => {}
                _ => return Err(describe(&exit)),
            }
        }
    }
}

fn describe(exit: &VcpuExit) -> String {
    format!(
        "a vCPU stopped at {:#x}: {:?}, code {:#x}",
        exit.epc, exit.reason, exit.fail_code
    )
}
