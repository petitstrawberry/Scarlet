//! Check how the kernel this runs on lets a thread enter another address space,
//! and measure what a trap out of one costs: `address-space-test [ROUND_TRIPS]`.
//!
//! In a hosted kernel it checks that kernel's own implementation, on top of
//! that of its host.

#[cfg(not(target_arch = "aarch64"))]
fn main() {
    eprintln!("address-space-test: only AArch64 kernels let a thread enter an address space");
    std::process::exit(1);
}

#[cfg(target_arch = "aarch64")]
fn main() {
    let count = std::env::args().nth(1).map_or(20_000, |count| {
        count.parse().expect("A number of round trips")
    });
    aarch64::run(count);
    println!("address-space-test: PASS");
}

#[cfg(target_arch = "aarch64")]
mod aarch64 {
    use scarlet_abi::{
        Syscall,
        address_space::{
            ADDRESS_SPACE_EXECUTE, ADDRESS_SPACE_READ, ADDRESS_SPACE_WRITE, AddressSpaceMapping,
            LEAVE_REQUESTED, LEAVE_TRAP, ThreadState,
        },
    };
    use scarlet_sys::{syscall0, syscall1, syscall2, syscall3, syscall6};
    use std::{
        sync::atomic::{AtomicUsize, Ordering},
        thread,
        time::{Duration, Instant},
    };

    // Runs in the other address space, so it uses no address of this program.
    core::arch::global_asm!(
        ".pushsection .rodata.inside_code, \"a\"",
        ".balign 4",
        "inside_code:",
        "1: ldr x1, [x0]",
        "add x1, x1, #1",
        "str x1, [x0]",
        "fmov d8, x1",
        "svc #7",
        "b 1b",
        "inside_spin:",
        "2: add x2, x2, #1",
        "b 2b",
        "inside_brk:",
        "brk #1",
        "inside_store:",
        "str x1, [x3]",
        "inside_code_end:",
        ".popsection",
    );

    unsafe extern "C" {
        static inside_code: u8;
        static inside_spin: u8;
        static inside_brk: u8;
        static inside_store: u8;
        static inside_code_end: u8;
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
        fn map(self, mapping: AddressSpaceMapping) -> usize {
            // SAFETY: the mapping lives across the call.
            unsafe {
                syscall3(
                    Syscall::AddressSpaceMap,
                    self.0,
                    (&raw const mapping).addr(),
                    1,
                )
            }
        }

        fn enter(self, state: &mut ThreadState) -> usize {
            // SAFETY: the state is borrowed across the call.
            unsafe { syscall2(Syscall::AddressSpaceEnter, self.0, (&raw mut *state).addr()) }
        }

        /// Enter until the next trap and return its ESR_EL1.EC.
        fn trap(self, state: &mut ThreadState) -> u64 {
            loop {
                assert_eq!(self.enter(state), 0);
                if state.reason == LEAVE_TRAP {
                    return state.syndrome >> 26;
                }
            }
        }
    }

    /// The calling thread, as the kernel names it.
    fn thread_id() -> usize {
        // SAFETY: no arguments.
        unsafe { syscall0(Syscall::Getpid) }
    }

    fn leave(thread: usize) -> usize {
        // SAFETY: no pointer arguments.
        unsafe { syscall1(Syscall::AddressSpaceLeave, thread) }
    }

    pub fn run(count: u64) {
        // Two pages to map, and one behind them that must stay out of reach.
        // SAFETY: no pointer arguments.
        let memory = unsafe { syscall2(Syscall::SharedMemoryCreate, 3 * PAGE as usize, 7) };
        assert_ne!(memory, FAILED);
        // SAFETY: the kernel chooses the address of a shared mapping.
        let alias = unsafe { syscall6(Syscall::MemoryMap, memory, 0, 3 * PAGE as usize, 3, 1, 0) };
        assert_ne!(alias, FAILED);
        let start = &raw const inside_code;
        let at = |label: *const u8| CODE + (label.addr() - start.addr()) as u64;
        // SAFETY: the code fits in the first page of the new mapping.
        unsafe {
            let len = (&raw const inside_code_end).offset_from_unsigned(start);
            core::ptr::copy_nonoverlapping(start, alias as *mut u8, len);
        }

        // SAFETY: no arguments.
        let space = Space(unsafe { syscall0(Syscall::AddressSpaceCreate) });
        assert_ne!(space.0, FAILED);
        let mapping = |address, offset, permissions| AddressSpaceMapping {
            address,
            length: PAGE,
            offset,
            memory: memory as u32,
            permissions,
        };
        let code = mapping(CODE, 0, ADDRESS_SPACE_READ | ADDRESS_SPACE_EXECUTE);
        let data = mapping(DATA, PAGE, ADDRESS_SPACE_READ | ADDRESS_SPACE_WRITE);
        assert_eq!((space.map(code), space.map(data)), (0, 0));

        let mut state = ThreadState::new();
        (state.pc, state.sp, state.tls) = (CODE, 0x1234_5670, 0xabc);
        state.x[0] = DATA;
        // A value this side keeps in an FP register the other uses too.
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
        // SAFETY: nothing else uses the page, which is mapped here.
        assert_eq!(unsafe { *((alias + PAGE as usize) as *const u64) }, count);
        println!("address-space-test: {count} traps, {nanoseconds} ns each");

        // A request ends the stay, whether it comes before the thread enters or
        // later, and whatever the thread does there.
        state.pc = at(&raw const inside_spin);
        let this = thread_id();
        for round in 0..20 {
            let request = thread::spawn(move || {
                if round % 2 == 0 {
                    thread::sleep(Duration::from_millis(5));
                }
                leave(this)
            });
            assert_eq!(space.enter(&mut state), 0);
            assert_eq!(state.reason, LEAVE_REQUESTED);
            assert_eq!(request.join().unwrap(), 0);
        }

        // It concerns that thread only: others in the address space stay.
        let ids = std::sync::Arc::new([const { AtomicUsize::new(0) }; 3]);
        let left = std::sync::Arc::new(AtomicUsize::new(0));
        let threads: Vec<_> = (0..ids.len())
            .map(|index| {
                let (ids, left) = (ids.clone(), left.clone());
                let mut state = state;
                thread::spawn(move || {
                    ids[index].store(thread_id(), Ordering::SeqCst);
                    assert_eq!(space.enter(&mut state), 0);
                    assert_eq!(state.reason, LEAVE_REQUESTED);
                    left.fetch_add(1, Ordering::SeqCst);
                })
            })
            .collect();
        for (index, thread) in threads.into_iter().enumerate() {
            while ids[index].load(Ordering::SeqCst) == 0 {
                thread::sleep(Duration::from_millis(1));
            }
            thread::sleep(Duration::from_millis(5));
            assert_eq!(left.load(Ordering::SeqCst), index);
            assert_eq!(leave(ids[index].load(Ordering::SeqCst)), 0);
            thread.join().unwrap();
        }

        state.pc = at(&raw const inside_brk);
        assert_eq!(space.trap(&mut state), BRK);

        // Beside a mapping there is nothing, though its object goes on there.
        for address in [DATA + PAGE + 8, 0x5000_0008] {
            state.pc = at(&raw const inside_store);
            state.x[3] = address;
            assert_eq!(space.trap(&mut state), DATA_ABORT);
            assert_eq!(state.address, address);
            assert_eq!(state.pc, at(&raw const inside_store));
        }

        // SAFETY: this address space stays as it is.
        let unmapped = unsafe {
            syscall3(
                Syscall::AddressSpaceUnmap,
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
        assert_eq!(Space(memory).enter(&mut state), FAILED);
        // The first process of the system, and no thread at all.
        assert_eq!((leave(1), leave(FAILED)), (FAILED, FAILED));
        // SAFETY: the kernel checks the address.
        assert_eq!(
            unsafe { syscall2(Syscall::AddressSpaceEnter, space.0, 0x10) },
            FAILED
        );
        assert_eq!(
            space.map(mapping(0x8000_0000_0000, 0, ADDRESS_SPACE_READ)),
            FAILED
        );
        assert_eq!(
            space.map(mapping(DATA, 3 * PAGE, ADDRESS_SPACE_READ)),
            FAILED
        );
    }
}
