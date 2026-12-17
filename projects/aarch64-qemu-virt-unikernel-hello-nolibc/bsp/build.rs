//! Builds the C program and links it with the kernel. There is no C library.

use std::path::PathBuf;
use std::process::Command;

fn main() {
    let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let out = PathBuf::from(std::env::var("OUT_DIR").unwrap());
    let shim = manifest.join("../../../user/lib/scarlet-unikernel-shim/c");
    let cc = std::env::var("TARGET_CC").unwrap_or_else(|_| "clang".into());

    let source = shim.join("hello.c");
    let object = out.join("hello.o");
    let status = Command::new(&cc)
        .args([
            "--target=aarch64-unknown-none-elf",
            "-mgeneral-regs-only",
            "-mabi=aapcs-soft",
            "-mstrict-align",
            "-nostdinc",
            "-ffreestanding",
            "-fno-stack-protector",
            "-fno-pic",
            "-O2",
            "-Wall",
            "-c",
        ])
        .arg("-I")
        .arg(&shim)
        .arg(&source)
        .arg("-o")
        .arg(&object)
        .status()
        .unwrap_or_else(|error| panic!("cannot run {cc}: {error}"));
    assert!(status.success(), "compiling {} failed", source.display());
    println!("cargo:rustc-link-arg={}", object.display());

    println!("cargo:rerun-if-changed={}", shim.display());
    println!("cargo:rerun-if-env-changed=TARGET_CC");
    let script = manifest.join("lds/aarch64_qemu_virt.ld");
    println!("cargo:rustc-link-arg=-T{}", script.display());
    println!("cargo:rerun-if-changed={}", script.display());
}
