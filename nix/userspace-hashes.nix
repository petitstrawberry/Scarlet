# Fixed-output hashes for nix/userspace.nix. Update an entry when its source
# changes; a missing lock entry builds with a fake hash and prints the real one.
{
  skkDictionary = "sha256-x5H1eNG0BA/OKC2ym8IrLMfqRvg+Jp+rLg+neeKWfkA=";
  # Vendored crates per Cargo.lock of this repository.
  locks = {
    ".cargo/Cargo.lock" = "sha256-SVlHpmgZL8ZruWZCcyDl4Tf9VvLnYzzivOXEbATFXso=";
    "user/scarlet-ld/Cargo.lock" = "sha256-7E6lI4MB1vBES6HNWiLirSu0xLwIZ8SZCzmgwaBHhUw=";
    "user/bluetooth/Cargo.lock" = "sha256-H9gRNqzNp/v/Ht+bxsyBTLlTY/Vdu83P5xR4c9llhe4=";
    "user/wpa-supplicant/Cargo.lock" = "sha256-j3bm1kiGRWRYX1VLCgnNGlwkcsK9ZnNTxDPe5mBYjW0=";
    "projects/aarch64-user-macos-full/bsp/sgfx-driver/Cargo.lock" = "sha256-KTwPl2RIrP/n9KIGIOPqgAPHJIO0lznKenV9mFJA8pU=";
    "projects/aarch64-limine-crosvm/init/Cargo.lock" = "sha256-qKjqNBME8zwL03AcjajkqTibJ1nyf3zoVCefT5ax5EE=";
  };
}
