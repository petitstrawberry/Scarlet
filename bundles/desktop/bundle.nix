# Scarlet Desktop Bundle
# GUI and desktop environment components.
# Composes sgfx-native + base + cli-utils + desktop-specific packages.

# SGFX has no 32-bit Scarlet API, so this is for 64-bit architectures only.
s:
s.only [ "aarch64" "riscv64" "x86_64" ] [
  # Prepare SGFX sources, userspace Cargo configuration, and native drivers
  # before any userspace packages from this bundle are built.
  s.bundles.sgfx-native
  s.bundles.wireless
  s.bundles.bluetooth
  s.bundles.base
  s.bundles.cli-utils
  { kind = "copy"; source = s.here + "/fs"; to = "/"; }
  (s.bin "userprogram" "scarlet-session" "/bin/scarlet-session")
  (s.bin "userprogram" "scarlet-desktop" "/bin/scarlet-desktop")
  (s.bin "userprogram" "desktop-settings" "/bin/desktop-settings")
  (s.bin "scarlet-std-bin" "files" "/bin/files")
  (s.bin "scarlet-std-bin" "notepad" "/bin/notepad")
  (s.bin "scarlet-std-bin" "scarlet-shell" "/bin/scarlet-shell")
  (s.bin "scarlet-std-bin" "scarlet-seat" "/bin/scarlet-seat")
  (s.bin "scarlet-std-bin" "scarlet-shell-greeter" "/bin/scarlet-shell-greeter")
  (s.bin "userprogram" "terminal" "/bin/terminal")
  (s.bin "scarlet-std-bin" "sws" "/bin/sws")
  (s.bin "userprogram" "sas" "/bin/sas")
  (s.bin "scarlet-std-bin" "sasctl" "/bin/sasctl")
  (s.bin "userprogram" "mplayer" "/bin/mplayer")
  (s.bin "userprogram" "ui-demo" "/bin/ui-demo")
  (s.bin "userprogram" "ui-benchmark" "/bin/ui-benchmark")
  (s.only [ "aarch64" ] (s.published "scarlet-ui/examples/widget-factory/scarlet-ui-widget-factory" "/bin/widget-factory"))
  (s.only [ "aarch64" ] (s.published "scarlet-ui/examples/orbit/scarlet-ui-orbit" "/bin/orbit"))
  (s.bin "scarlet-std-bin" "ui-sgfx-showcase" "/bin/ui-sgfx-showcase")
  (s.bin "userprogram" "settings" "/bin/settings")
  (s.bin "scarlet-std-bin" "task-manager" "/bin/task-manager")
  (s.bin "userprogram" "scarlet-skk" "/bin/scarlet-skk")
  { kind = "copy"; source = s.files.skkDictionary; to = "/share/skk/SKK-JISYO.L"; }
  (s.bin "userprogram" "wayland-bridge" "/bin/wayland-bridge")
  (s.bin "scarlet-std-bin" "ansi-banner" "/bin/ansi-banner")
  (s.bin "video-player" "video-player" "/bin/video-player")
  (s.bin "scarlet-std-bin" "sgfx-probe" "/bin/sgfx-probe")
  (s.bin "scarlet-std-bin" "sgfx-cube" "/bin/sgfx-cube")
  (s.bin "scarlet-std-bin" "sgfx-texture" "/bin/sgfx-texture")
  (s.bin "scarlet-std-bin" "sgfx-showcase" "/bin/sgfx-showcase")
  (s.bin "vulkan-canvas-demo" "vulkan-canvas-demo" "/bin/vulkan-canvas-demo")
  (s.bin "scarlet-std-bin" "httpd" "/bin/httpd")
  (s.bin "userprogram" "ushv" "/bin/ushv")
  (s.bin "scarlet-std-bin" "lsm-list" "/bin/lsm-list")
  (s.bin "scarlet-std-bin" "clock" "/bin/clock")
  (s.bin "scarlet-std-bin" "lsm-load" "/bin/lsm-load")
  (s.bin "scarlet-std-bin" "lsm-unload" "/bin/lsm-unload")
  (s.bin "scarlet-std-bin" "input-dump" "/bin/input-dump")
  (s.bin "scarlet-std-bin" "displayctl" "/bin/displayctl")
  (s.bin "scarlet-std-bin" "sensor-dump" "/bin/sensor-dump")
  (s.bin "userprogram" "mozc-server" "/bin/mozc-server")
  (s.bin "userprogram" "scarlet-mozc" "/bin/scarlet-mozc")
  (s.bin "userprogram" "dcp-flip-test" "/bin/dcp-flip-test")
  (s.only [ "aarch64" ] (s.published "carmine/carmine" "/bin/carmine"))
  s.bundles.myrica
  (s.only [ "aarch64" ] (s.published "vellum/vellum" "/bin/vellum"))
  (s.only [ "aarch64" ] (s.published "boxcraft/boxcraft" "/bin/boxcraft"))
  (s.bin "scarlet-std-bin" "remote-desktop" "/bin/remote-desktop")

  # Cadence owns its app recipe and preserves the PIC build and final ELF audit.
  (s.only [ "aarch64" ] (s.published "cadence/platforms/scarlet" "/"))
  (s.bin "scarlet-std-bin" "soft-keyboard" "/bin/soft-keyboard")

  # Native app-format demo; source, metadata and resources live in user/app-demo.
  (s.only [ "aarch64" "riscv64" "x86_64" ] (s.app "user/app-demo/app.toml" "/applications/app-demo.app"))

  # Everyday desktop utilities.
  (s.app "user/std-bin/src/storage/app.toml" "/applications/storage.app")
  (s.bin "scarlet-std-bin" "calculator" "/bin/calculator")
  (s.bin "scarlet-std-bin" "calendar" "/bin/calendar")
  (s.bin "scarlet-std-bin" "characters" "/bin/characters")
  (s.bin "scarlet-std-bin" "screenshot" "/bin/screenshot")
  (s.bin "scarlet-std-bin" "log-viewer" "/bin/log-viewer")
  (s.bin "scarlet-std-bin" "applications" "/bin/applications")

  # Kureha Code distributes prebuilt app archives with a checksum-pinned bundle.
  (s.only [ "aarch64" "riscv64" ] (s.archive { url = "https://github.com/petitstrawberry/kureha-code/releases/download/v0.1.0-51.1/kureha-code-scarlet-{arch}-v0.1.0-51.1.tar.gz"; sha256 = { aarch64 = "sha256:37b2b1734f2d84b39a95e8e0290b166387d1896669af81b72629828d6be487c5"; riscv64 = "sha256:b14be23ac4f49d4d7e54a45e0c9feab6df29e87f805c950186c8c903ae4bc334"; }; format = "tar-gz"; to = "/"; }))
]
