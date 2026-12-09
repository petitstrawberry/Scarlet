//! Deliver the host's hardware keyboard to Scarlet Desktop.
use scarlet::{
    device::{
        input::{
            event_device::{
                EventDevice, INPUT_CAP_INTERNAL, INPUT_CAP_KEY, InputDeviceKind,
                InputDeviceMetadata,
            },
            event_types::{EV_KEY, EV_SYN},
            key_values::{KEY_PRESS, KEY_RELEASE},
            syn_codes::SYN_REPORT,
        },
        manager::DeviceManager,
    },
    drivers::usb::hid::boot::translate_boot_key,
    hosted,
    interrupt::{InterruptClaim, InterruptId, InterruptManager, InterruptResult, InterruptSource},
    sync::IrqSpinLock,
};
use std::{
    collections::{BTreeSet, VecDeque},
    sync::{Arc, Mutex, OnceLock},
};

const KEYBOARD_IRQ: InterruptId = 22;
const MAX_PENDING: usize = 256;
const BATCH: usize = 32;
const SYNC: (u16, u16, i32) = (EV_SYN, SYN_REPORT, 0);

static KEYBOARD: OnceLock<Arc<HostKeyboard>> = OnceLock::new();

#[derive(Clone, Copy)]
enum Event {
    /// A USB HID keyboard usage changed state.
    Key(u8, bool),
    /// The host lost track of held keys.
    ReleaseAll,
}

struct HostKeyboard {
    device: Arc<EventDevice>,
    queue: Mutex<VecDeque<Event>>,
    held: IrqSpinLock<BTreeSet<u16>>,
}

impl HostKeyboard {
    fn send(&self, event: Event) {
        let mut queue = self.queue.lock().unwrap();
        let wake = queue.is_empty();
        if queue.len() >= MAX_PENDING {
            queue.clear();
            queue.push_back(Event::ReleaseAll);
        }
        queue.push_back(event);
        drop(queue);
        if wake {
            let _ = hosted::raise_external_interrupt(0, KEYBOARD_IRQ);
        }
    }

    fn apply(&self, held: &mut BTreeSet<u16>, event: Event) {
        match event {
            Event::Key(usage, down) => {
                let Some(code) = translate_boot_key(usage) else {
                    return;
                };
                // iOS reports each press once; the compositor repeats held keys.
                let changed = if down {
                    held.insert(code)
                } else {
                    held.remove(&code)
                };
                if changed {
                    let value = if down { KEY_PRESS } else { KEY_RELEASE };
                    self.device.push_events(&[(EV_KEY, code, value), SYNC]);
                }
            }
            Event::ReleaseAll => {
                for code in std::mem::take(held) {
                    self.device
                        .push_events(&[(EV_KEY, code, KEY_RELEASE), SYNC]);
                }
            }
        }
    }
}

pub(super) fn register(devices: &DeviceManager) -> Result<(), &'static str> {
    // The keyboard stays registered whether or not one is attached, so it does
    // not claim an external keyboard and keeps the soft keyboard available.
    let device = Arc::new(EventDevice::new_with_metadata(
        "keyboard",
        InputDeviceMetadata::new(
            InputDeviceKind::Keyboard,
            INPUT_CAP_INTERNAL | INPUT_CAP_KEY,
        ),
    ));
    let keyboard = Arc::new(HostKeyboard {
        device: device.clone(),
        queue: Mutex::new(VecDeque::new()),
        held: IrqSpinLock::new(BTreeSet::new()),
    });
    let interrupts = InterruptManager::global();
    let source: Arc<dyn InterruptSource> = keyboard.clone();
    interrupts
        .register_interrupt_source(KEYBOARD_IRQ, source.clone())
        .map_err(|_| "Cannot register the iOS keyboard IRQ")?;
    if interrupts
        .enable_external_interrupt(KEYBOARD_IRQ, 0)
        .is_err()
    {
        interrupts.unregister_interrupt_source(KEYBOARD_IRQ, &source);
        return Err("Cannot enable the iOS keyboard IRQ");
    }
    KEYBOARD
        .set(keyboard)
        .map_err(|_| "iOS keyboard is already registered")?;
    devices.register_device_with_name(device.get_name().into(), device);
    Ok(())
}

impl InterruptSource for HostKeyboard {
    fn interrupt_id(&self) -> Option<InterruptId> {
        Some(KEYBOARD_IRQ)
    }

    fn claim_interrupt(&self) -> InterruptResult<InterruptClaim> {
        let (events, more) = {
            let mut queue = self.queue.lock().unwrap();
            if queue.is_empty() {
                return Ok(InterruptClaim::NotMine);
            }
            let count = queue.len().min(BATCH);
            let mut events = [None; BATCH];
            for (slot, event) in events.iter_mut().zip(queue.drain(..count)) {
                *slot = Some(event);
            }
            (events, !queue.is_empty())
        };
        {
            let mut held = self.held.lock();
            for event in events.into_iter().flatten() {
                self.apply(&mut held, event);
            }
        }
        if more {
            hosted::raise_external_interrupt(0, KEYBOARD_IRQ)?;
        }
        Ok(InterruptClaim::Handled)
    }
}

/// Report a USB HID keyboard usage from the host.
#[unsafe(no_mangle)]
pub extern "C" fn scarlet_ios_desktop_key(usage: u16, down: bool) {
    let (Some(keyboard), Ok(usage)) = (KEYBOARD.get(), u8::try_from(usage)) else {
        return;
    };
    keyboard.send(Event::Key(usage, down));
}

/// Release every key the host reported as held.
#[unsafe(no_mangle)]
pub extern "C" fn scarlet_ios_desktop_keys_released() {
    if let Some(keyboard) = KEYBOARD.get() {
        keyboard.send(Event::ReleaseAll);
    }
}
