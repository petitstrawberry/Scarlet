fn main() {
    // The script lives in the BSP, which cargo-scarlet stages on its own.
    let script = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("lds/aarch64_linux.ld");
    println!("cargo:rustc-link-arg=-T{}", script.display());
    println!("cargo:rerun-if-changed={}", script.display());
}
