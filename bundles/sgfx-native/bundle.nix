# SGFX has no 32-bit Scarlet API, so this is for 64-bit architectures only.
s:
s.only [ "aarch64" "riscv64" "x86_64" ] [
  # Native graphics packages own their builds; SGFX publishes its own tree.
  (s.published "sgfx/platforms/scarlet" "/")
  s.bundles.scarlet-vulkan
]
