use core::panic::PanicInfo;

use crate::arch;
use crate::println;

pub trait TestableFn {
    fn run(&self) -> ();
}

impl<T> TestableFn for T
where
    T: Fn(),
{
    fn run(&self) {
        println!("[Test Runner] test name={}", core::any::type_name::<T>());
        self();
    }
}

#[panic_handler]
fn panic(info: &PanicInfo) -> ! {
    println!("[Scarlet Kernel] panic: {}", info);
    println!("[Test Runner] Test failed");

    #[cfg(feature = "profiler")]
    {
        use crate::profiler;
        profiler::print_profiling_results();
    }

    crate::arch::shutdown_with_code(1);
}

/// User instruction memory for tests that enter syscall handlers directly.
#[cfg(test)]
pub(crate) fn syscall_frame(task: &crate::task::Task) -> crate::arch::Trapframe {
    use crate::environment::PAGE_SIZE;

    const CODE: usize = 0x10000;
    assert!(task.vm_manager.translate_to_kva(CODE).is_none());
    task.allocate_stack_pages(CODE, 1).unwrap();
    #[cfg(any(target_arch = "riscv32", target_arch = "riscv64"))]
    let instruction = 0x0000_0073u32; // ECALL
    #[cfg(target_arch = "aarch64")]
    let instruction = 0xd400_0001u32; // SVC #0
    #[cfg(target_arch = "x86_64")]
    let instruction = 0x050f_050fu32; // SYSCALL, twice
    // Each syscall advances the saved PC. Populate a full page for fixtures
    // that invoke several handlers using the same frame.
    let mut code = [0u8; PAGE_SIZE];
    for word in code.chunks_exact_mut(4) {
        word.copy_from_slice(&instruction.to_ne_bytes());
    }
    crate::library::std::usercopy::copy_to_user(task, CODE, &code).unwrap();
    let mut frame = crate::arch::Trapframe::new();
    frame.set_pc(CODE as u64);
    frame
}

#[cfg(test)]
pub fn test_runner(tests: &[&dyn TestableFn]) {
    println!("[Test Runner] Running {} tests", tests.len());
    for test in tests {
        // println!("[Test Runner] Running test: {:?}", test as *const _);
        test.run();
    }

    println!("[Test Runner] All {} tests passed", tests.len());

    #[cfg(feature = "profiler")]
    {
        use crate::profiler;
        crate::println!("[Profiler] Printing profiling results:");
        profiler::print_profiling_results();
    }
    crate::arch::shutdown_with_code(0);
}
