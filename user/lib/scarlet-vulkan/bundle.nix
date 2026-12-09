# SGFX has no 32-bit Scarlet API, so this is for 64-bit architectures only.
s:
s.only [ "aarch64" "riscv64" ] [
  # Native Vulkan package: this repository's libraries and runtime resources.
  # GLFW and the ICD must share this SWS client connection.
  (s.only [ "aarch64" ] (s.lib "sws-client-c" "sws_client_c" "/lib/libsws_client_c.so"))

  # Standard Window chrome for native hosts with externally rendered content.
  (s.only [ "aarch64" ] (s.published "scarlet-ui/libscarlet_ui_window.so" "/lib/libscarlet_ui_window.so"))
  (s.published "Vulkan-Loader/native" "/")

  (s.only [ "aarch64" "riscv64" ] (s.published "sgfx/libvulkan_sgfx.so" "/lib/libvulkan_sgfx.so"))
  { kind = "copy"; source = s.files.vulkanRuntime; to = "/"; }
]
