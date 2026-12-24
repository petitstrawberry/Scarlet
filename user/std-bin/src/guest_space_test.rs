//! Check the guest address spaces of the kernel this runs on, and measure what
//! a trap out of one costs: `guest-space-test [ROUND_TRIPS]`.
//!
//! In a hosted kernel it checks that kernel's own implementation, on top of
//! that of its host.

#[cfg(not(target_arch = "aarch64"))]
fn main() {
    eprintln!("guest-space-test: only AArch64 kernels have guest address spaces");
    std::process::exit(1);
}

#[cfg(target_arch = "aarch64")]
fn main() {
    let count = std::env::args().nth(1).map_or(20_000, |count| {
        count.parse().expect("A number of round trips")
    });
    aarch64::run(count);
    println!("guest-space-test: PASS");
}

#[cfg(target_arch = "aarch64")]
mod aarch64 {
    use scarlet_abi::{
        Syscall,
        guest_space::{
            GUEST_EXIT_INTERRUPTED, GUEST_EXIT_TRAP, GUEST_MAP_EXECUTE, GUEST_MAP_READ,
            GUEST_MAP_WRITE, GUEST_SPACE_SLOTS, GuestMapping, GuestState,
        },
    };
    use scarlet_sys::{syscall0, syscall2, syscall3, syscall6};
    use std::{
        thread,
        time::{Duration, Instant},
    };

    // Runs in the guest, so it uses no address of this program.
    core::arch::global_asm!(
        ".pushsection .rodata.guest_code, \"a\"",
        ".balign 4",
        "guest_code:",
        "1: ldr x1, [x0]",
        "add x1, x1, #1",
        "str x1, [x0]",
        "fmov d8, x1",
        "svc #7",
        "b 1b",
        "guest_spin:",
        "2: add x2, x2, #1",
        "b 2b",
        "guest_brk:",
        "brk #1",
        "guest_store:",
        "str x1, [x3]",
        "guest_code_end:",
        ".popsection",
    );

    unsafe extern "C" {
        static guest_code: u8;
        static guest_spin: u8;
        static guest_brk: u8;
        static guest_store: u8;
        static guest_code_end: u8;
    }

    const PAGE: u64 = 4096;
    const CODE: u64 = 0x1_0000;
    const DATA: u64 = 0x7000_0000;
    const FAILED: usize = usize::MAX;

    const SVC: u64 = 0x15;
    const DATA_ABORT: u64 = 0x24;
    const BRK: u64 = 0x3c;

    #[derive(Clone, Copy)]
    struct Space(usize);

    impl Space {
        fn map(self, mapping: GuestMapping) -> usize {
            // SAFETY: the mapping lives across the call.
            unsafe {
                syscall3(
                    Syscall::GuestSpaceMap,
                    self.0,
                    (&raw const mapping).addr(),
                    1,
                )
            }
        }

        fn run(self, slot: usize, state: &mut GuestState) -> usize {
            // SAFETY: the state is borrowed across the call.
            unsafe {
                syscall3(
                    Syscall::GuestSpaceRun,
                    self.0,
                    slot,
                    (&raw mut *state).addr(),
                )
            }
        }

        /// Run to the next trap and return its ESR_EL1.EC.
        fn trap(self, state: &mut GuestState) -> u64 {
            loop {
                assert_eq!(self.run(0, state), 0);
                if state.exit == GUEST_EXIT_TRAP {
                    return state.syndrome >> 26;
                }
            }
        }
    }

    pub fn run(count: u64) {
        // Two pages for the guest, and one behind them that it must not see.
        // SAFETY: no pointer arguments.
        let memory = unsafe { syscall2(Syscall::SharedMemoryCreate, 3 * PAGE as usize, 7) };
        assert_ne!(memory, FAILED);
        // SAFETY: the kernel chooses the address of a shared mapping.
        let alias = unsafe { syscall6(Syscall::MemoryMap, memory, 0, 3 * PAGE as usize, 3, 1, 0) };
        assert_ne!(alias, FAILED);
        let start = &raw const guest_code;
        let at = |label: *const u8| CODE + (label.addr() - start.addr()) as u64;
        // SAFETY: the code fits in the first page of the new mapping.
        unsafe {
            let len = (&raw const guest_code_end).offset_from_unsigned(start);
            core::ptr::copy_nonoverlapping(start, alias as *mut u8, len);
        }

        // SAFETY: no arguments.
        let space = Space(unsafe { syscall0(Syscall::GuestSpaceCreate) });
        assert_ne!(space.0, FAILED);
        let mapping = |address, offset, permissions| GuestMapping {
            address,
            length: PAGE,
            offset,
            memory: memory as u32,
            permissions,
        };
        let code = mapping(CODE, 0, GUEST_MAP_READ | GUEST_MAP_EXECUTE);
        let data = mapping(DATA, PAGE, GUEST_MAP_READ | GUEST_MAP_WRITE);
        assert_eq!((space.map(code), space.map(data)), (0, 0));

        let mut state = GuestState::new();
        (state.pc, state.sp, state.tls) = (CODE, 0x1234_5670, 0xabc);
        state.x[0] = DATA;
        // A value this side keeps in an FP register the guest uses too.
        let mut kept: f64 = std::hint::black_box(0.5);
        let begin = Instant::now();
        for trip in 1..=count {
            assert_eq!(space.trap(&mut state), SVC, "{state:x?}");
            assert_eq!(state.syndrome & 0xffff, 7);
            assert_eq!((state.x[1], state.q[8]), (trip, u128::from(trip)));
            assert_eq!((state.sp, state.tls), (0x1234_5670, 0xabc));
            kept += 1.0;
        }
        let nanoseconds = begin.elapsed().as_nanos() as u64 / count.max(1);
        assert_eq!(kept, 0.5 + count as f64);
        // SAFETY: the guest stopped, and the page is mapped here.
        assert_eq!(unsafe { *((alias + PAGE as usize) as *const u64) }, count);
        println!("guest-space-test: {count} traps, {nanoseconds} ns each");

        // Requests before and during a run stop it, whatever the guest does.
        state.pc = at(&raw const guest_spin);
        for round in 0..20 {
            let request = thread::spawn(move || {
                if round % 2 == 0 {
                    thread::sleep(Duration::from_millis(5));
                }
                // SAFETY: no pointer arguments.
                unsafe { syscall2(Syscall::GuestSpaceInterrupt, space.0, 3) }
            });
            assert_eq!(space.run(3, &mut state), 0);
            assert_eq!(state.exit, GUEST_EXIT_INTERRUPTED);
            assert_eq!(request.join().unwrap(), 0);
        }

        state.pc = at(&raw const guest_brk);
        assert_eq!(space.trap(&mut state), BRK);

        // Beside a mapping there is nothing, though its object goes on there.
        for address in [DATA + PAGE + 8, 0x5000_0008] {
            state.pc = at(&raw const guest_store);
            state.x[3] = address;
            assert_eq!(space.trap(&mut state), DATA_ABORT);
            assert_eq!(state.address, address);
            assert_eq!(state.pc, at(&raw const guest_store));
        }

        // SAFETY: only the guest's address space changes.
        let unmapped = unsafe {
            syscall3(
                Syscall::GuestSpaceUnmap,
                space.0,
                DATA as usize,
                PAGE as usize,
            )
        };
        assert_eq!(unmapped, 0);
        state.pc = CODE;
        assert_eq!(space.trap(&mut state), DATA_ABORT);
        assert_eq!((state.address, state.pc), (DATA, CODE));

        // Arguments the kernel must refuse.
        assert_eq!(space.run(GUEST_SPACE_SLOTS, &mut state), FAILED);
        assert_eq!(Space(memory).run(0, &mut state), FAILED);
        // SAFETY: the kernel checks the address.
        assert_eq!(
            unsafe { syscall3(Syscall::GuestSpaceRun, space.0, 0, 0x10) },
            FAILED
        );
        assert_eq!(
            space.map(mapping(0x8000_0000_0000, 0, GUEST_MAP_READ)),
            FAILED
        );
        assert_eq!(space.map(mapping(DATA, 3 * PAGE, GUEST_MAP_READ)), FAILED);
    }
}
