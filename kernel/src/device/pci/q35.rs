//! Legacy interrupt routing of QEMU's Q35 machine.
//!
//! On a PC, only ACPI's AML code tells which interrupt a PCI pin is wired to,
//! and the kernel cannot run AML. The configuration register that names an
//! interrupt line is for the 8259 controllers, which the kernel does not use.
//! The wiring of this one virtual machine is fixed, so it is known here.

use super::PciAddress;
use super::config::{PciConfig, offset, vendor};

const HOST_BRIDGE_VENDOR: u16 = 0x8086;
const HOST_BRIDGE_DEVICE: u16 = 0x29c0;

/// The bridge whose secondary bus is `bus`.
fn parent_bridge(config: &PciConfig, bus: u8) -> Option<PciAddress> {
    const PCI_BRIDGE: u32 = 0x0604;
    const MULTI_FUNCTION: u8 = 0x80;
    for parent_bus in 0..bus {
        for device in 0..32 {
            for function in 0..8 {
                let addr = PciAddress::new(0, parent_bus, device, function);
                if config.read_vendor_id(&addr) == vendor::INVALID {
                    if function == 0 {
                        break;
                    }
                    continue;
                }
                if config.read_class_code(&addr) >> 8 == PCI_BRIDGE
                    && config.read_u8(&addr, offset::SECONDARY_BUS_NUMBER) == bus
                {
                    return Some(addr);
                }
                if function == 0 && config.read_u8(&addr, offset::HEADER_TYPE) & MULTI_FUNCTION == 0
                {
                    break;
                }
            }
        }
    }
    None
}

/// The pin that a device's interrupt has on the other side of its bridge.
fn swizzle(device: u8, pin: u8) -> u8 {
    (pin - 1 + device) % 4 + 1
}

/// The global system interrupt of a pin of a device on the root bus.
fn root_interrupt(device: u8, pin: u8) -> u32 {
    let pin = pin as u32 - 1;
    match device {
        0..=24 => 20 + (device as u32 + pin) % 4,
        30 => 20 + pin,
        _ => 16 + pin,
    }
}

/// The global system interrupt of `pin` (1 to 4) of a function, if this is a
/// Q35 machine.
pub(super) fn interrupt_for(config: &PciConfig, addr: &PciAddress, pin: u8) -> Option<u32> {
    let host_bridge = PciAddress::new(0, 0, 0, 0);
    if !(1..=4).contains(&pin)
        || config.read_vendor_id(&host_bridge) != HOST_BRIDGE_VENDOR
        || config.read_device_id(&host_bridge) != HOST_BRIDGE_DEVICE
    {
        return None;
    }
    let (mut bus, mut device, mut pin) = (addr.bus, addr.device, pin);
    // Every bridge is on a lower bus than its secondary one, so this ends.
    while bus != 0 {
        let bridge = parent_bridge(config, bus)?;
        pin = swizzle(device, pin);
        (bus, device) = (bridge.bus, bridge.device);
    }
    Some(root_interrupt(device, pin))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test_case]
    fn pins_map_to_the_wired_interrupts() {
        assert_eq!(root_interrupt(1, 1), 21);
        assert_eq!(root_interrupt(2, 3), 20);
        assert_eq!(root_interrupt(24, 1), 20);
        assert_eq!(root_interrupt(25, 1), 16);
        assert_eq!(root_interrupt(30, 4), 23);
        assert_eq!(root_interrupt(31, 2), 17);
    }

    #[test_case]
    fn bridges_rotate_pins() {
        assert_eq!(swizzle(0, 1), 1);
        assert_eq!(swizzle(3, 1), 4);
        assert_eq!(swizzle(1, 4), 1);
    }
}
