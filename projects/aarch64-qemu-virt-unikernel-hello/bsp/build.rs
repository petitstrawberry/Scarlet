//! Builds musl and the C application, and links both with the kernel.

use std::path::PathBuf;
use std::process::Command;

fn main() {
    let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let out = PathBuf::from(std::env::var("OUT_DIR").unwrap());
    let shim = manifest.join("../../../user/lib/scarlet-unikernel-shim");
    let cc = std::env::var("TARGET_CC").unwrap_or_else(|_| "clang".into());

    // musl, with its system calls turned into calls of the kernel's entries.
    let musl = out.join("musl");
    let script = shim.join("musl/build.sh");
    let status = Command::new(&script)
        .arg("aarch64")
        .arg(&musl)
        .status()
        .unwrap_or_else(|error| panic!("cannot run {}: {error}", script.display()));
    assert!(status.success(), "building musl failed");

    // The program is hello.c. HELLO_CHECKS replaces it with the checks of the
    // libc API and of the kernel's entries. HELLO_THREADS, HELLO_FILES and
    // HELLO_SOCKETS add checks to those; they are separate because each needs
    // a component of the kernel.
    let optional = [
        ("HELLO_THREADS", "threads", "musl/threads.c"),
        ("HELLO_FILES", "files", "musl/files.c"),
        ("HELLO_SOCKETS", "sockets", "musl/sockets.c"),
    ];
    let selected: Vec<_> = optional
        .iter()
        .filter(|(variable, ..)| {
            println!("cargo:rerun-if-env-changed={variable}");
            std::env::var_os(variable).is_some()
        })
        .collect();
    let checks = !selected.is_empty() || std::env::var_os("HELLO_CHECKS").is_some();
    println!("cargo:rerun-if-env-changed=HELLO_CHECKS");
    let mut sources = vec![("start", "musl/start.c")];
    if checks {
        sources.push(("checks", "musl/checks.c"));
        sources.push(("entries", "c/entries.c"));
    } else {
        sources.push(("hello", "musl/hello.c"));
    }
    for (_, name, path) in &selected {
        sources.push((name, path));
    }

    for (name, path) in sources {
        let source = shim.join(path);
        let object = out.join(format!("{name}.o"));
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
                "-isystem",
            ])
            .arg(musl.join("include"))
            .arg("-I")
            .arg(shim.join("c"))
            .args(
                selected
                    .iter()
                    .map(|(variable, ..)| format!("-D{variable}")),
            )
            .arg(&source)
            .arg("-o")
            .arg(&object)
            .status()
            .unwrap_or_else(|error| panic!("cannot run {cc}: {error}"));
        assert!(status.success(), "compiling {} failed", source.display());
        println!("cargo:rustc-link-arg={}", object.display());
    }
    println!("cargo:rustc-link-arg={}", musl.join("lib/libc.a").display());

    for input in ["musl", "c"] {
        println!("cargo:rerun-if-changed={}", shim.join(input).display());
    }
    println!("cargo:rerun-if-env-changed=TARGET_CC");
    println!("cargo:rerun-if-env-changed=SCARLET_MUSL_TARBALL");
    let script = manifest.join("lds/aarch64_qemu_virt.ld");
    println!("cargo:rustc-link-arg=-T{}", script.display());
    println!("cargo:rerun-if-changed={}", script.display());
}
