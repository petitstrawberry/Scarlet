fn main() {
    let rustc_version = std::env::var("RUSTC").unwrap_or_else(|_| "rustc".to_string());
    let output = std::process::Command::new(rustc_version)
        .arg("--version")
        .output()
        .expect("failed to run rustc --version");
    let version = String::from_utf8_lossy(&output.stdout).trim().to_string();
    println!("cargo:rustc-env=RUSTC_VERSION={version}");

    let target = std::env::var("TARGET").unwrap_or_else(|_| "unknown".to_string());
    println!("cargo:rustc-env=TARGET={target}");

    // `scheduler`: there can be more than one task, switched by the scheduler.
    // Everything that only exists between tasks belongs to it, such as
    // preemption and resource groups; waiting for an interrupt does not. Only a unikernel built without its
    // scheduler component runs one execution context.
    println!("cargo::rustc-check-cfg=cfg(scheduler)");
    let feature = |name: &str| std::env::var_os(format!("CARGO_FEATURE_{name}")).is_some();
    if !feature("UNIKERNEL") || feature("UNIKERNEL_SCHEDULER") {
        println!("cargo:rustc-cfg=scheduler");
    }

    // `guest_spaces`: a task can run guest code in another address space, and
    // the kernel hands the guest's traps back to it (`guest_space`). A hosted
    // kernel whose guests live in worker processes, or in its own, has no
    // second address space to give a task.
    println!("cargo::rustc-check-cfg=cfg(guest_spaces)");
    let arch = std::env::var("CARGO_CFG_TARGET_ARCH").unwrap_or_default();
    let os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    let one_space = feature("HOSTED") && matches!(os.as_str(), "linux" | "ios");
    if arch == "aarch64" && !feature("UNIKERNEL") && !one_space {
        println!("cargo:rustc-cfg=guest_spaces");
    }

    // `terminal`: objects can be terminals (line discipline, controlling
    // terminal, job control). A unikernel console is a plain stream unless the
    // image selects its terminal component.
    println!("cargo::rustc-check-cfg=cfg(terminal)");
    if !feature("UNIKERNEL") || feature("UNIKERNEL_TERMINAL") {
        println!("cargo:rustc-cfg=terminal");
    }

    // `procfs`: `open` synthesizes the files of `/proc` and `/sys` that
    // describe processes, mounts and resource pressure. A unikernel is one
    // program, so its file component leaves them out unless the image asks.
    println!("cargo::rustc-check-cfg=cfg(procfs)");
    if !feature("UNIKERNEL") || feature("UNIKERNEL_PROCFS") {
        println!("cargo:rustc-cfg=procfs");
    }

    // `local_sockets`: AF_UNIX sockets and socket pairs. A unikernel's
    // network component is the Internet protocols unless the image asks.
    println!("cargo::rustc-check-cfg=cfg(local_sockets)");
    if !feature("UNIKERNEL") || feature("UNIKERNEL_LOCAL_SOCKETS") {
        println!("cargo:rustc-cfg=local_sockets");
    }

    // File systems on a device. The full kernel registers every driver; a
    // unikernel image names the ones its disks hold, since nothing in the
    // application says which.
    println!("cargo::rustc-check-cfg=cfg(fs_ext2)");
    if !feature("UNIKERNEL") || feature("UNIKERNEL_EXT2") {
        println!("cargo:rustc-cfg=fs_ext2");
    }
    println!("cargo::rustc-check-cfg=cfg(fs_fat32)");
    if !feature("UNIKERNEL") || feature("UNIKERNEL_FAT32") {
        println!("cargo:rustc-cfg=fs_fat32");
    }

    // `ip_forwarding`: the network routes packets between interfaces. Only
    // management calls turn it on, and a unikernel has none, so it is an end
    // host and the router is not linked.
    println!("cargo::rustc-check-cfg=cfg(ip_forwarding)");
    if !feature("UNIKERNEL") {
        println!("cargo:rustc-cfg=ip_forwarding");
    }
}
