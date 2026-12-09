# Scarlet Native Vulkan integration

The Rust API owns an `ash::Entry` and the native handle to the installed Khronos
loader. It must outlive all Vulkan objects created through that entry.

`bundle.nix` is this package's installation recipe: it installs the native
Khronos loader and the SGFX ICD that the Vulkan-Loader fork and SGFX publish
in their flakes, then the ICD manifest and licenses from `files/`.
Build definitions remain with their owners: Khronos loader CMake/CRT
integration in its fork, and ICD linking in SGFX; the Scarlet flake pins both.
This recipe is included by the SGFX bundle, on 64-bit architectures only.

The installed loader is currently verified on AArch64; the SWS client library
and the scarlet-ui window chrome are installed there only. Myrica/WebKit's
Vulkan rasterization is separate unfinished work; installing this runtime does
not accelerate its current Cairo rendering.
