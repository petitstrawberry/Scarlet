#![no_std]
#![no_main]

extern crate scarlet_modules;

// Placeholder to force the linker to emit the .scarlet_ksyms section with enough
// room for the post-link tool to inject the real symbol table via objcopy --update-section.
#[unsafe(link_section = ".scarlet_ksyms")]
#[used]
static _KSYM_PLACEHOLDER: [u64; 65536] = [0u64; 65536];

/// Limine starts the boot CPU here. It starts the others directly in the
/// kernel.
#[unsafe(link_section = ".init")]
#[unsafe(no_mangle)]
pub extern "C" fn arch_start_kernel() -> ! {
    scarlet_modules::force_link();
    scarlet_modules::scarlet::arch::x86_64::boot::limine::limine_entry()
}
