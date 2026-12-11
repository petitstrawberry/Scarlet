# Scarlet Experimental Bundle
# Experimental features and applications for testing and development.
# Android remains opt-in through bundles/android while its runtime matures.

# SGFX has no 32-bit Scarlet API, so this is for 64-bit architectures only.
s:
s.only [ "aarch64" "riscv64" ] [
  # fs holds local files git does not track (media, programs that are not
  # redistributed), so Nix takes it from the flake input `local`
  # (docs/development/qemu.md).
  (s.local "fs" "/")
  (s.only [ "aarch64" ] (s.published "moonlight-scarlet/moonlight" "/bin/moonlight"))
  (s.bin "video-player-stateless" "video-player" "/bin/video-player")
  (s.only [ "aarch64" ] (s.published "yt-for-scarlet/yt" "/bin/yt"))
  (s.only [ "aarch64" ] (s.published "yt-for-scarlet/yt-gui" "/bin/yt-gui"))
  (s.bin "scarlet-std-bin" "axum-demo" "/bin/axum-demo")
  (s.bin "scarlet-std-bin" "reqwest-demo" "/bin/reqwest-demo")
  (s.bin "scarlet-tonic-demo" "tonic-server" "/bin/tonic-server")
  (s.bin "scarlet-tonic-demo" "tonic-client" "/bin/tonic-client")
  (s.bin "scarlet-websocket-demo" "ws-server" "/bin/ws-server")
  (s.bin "scarlet-websocket-demo" "ws-client" "/bin/ws-client")
  (s.only [ "aarch64" ] (s.published "blitz/apps/scarlet-browser/blitz" "/bin/blitz"))
  (s.only [ "aarch64" ] (s.published "resonara/platforms/scarlet" "/"))
  (s.only [ "aarch64" ] (s.published "easyrpg-player-scarlet" "/"))
  (s.only [ "aarch64" ] (s.published "scarlet-bundle-linux-games/bundles/openttd" "/"))
  (s.archive { url = "https://github.com/petitstrawberry/scarlet-bundle-lwjgl/releases/download/v0.2.10/lwjgl-3.4.3-aarch64-v0.2.10.tar.gz"; sha256 = "sha256:63fbba4dfd5bb4502ca52bca503755ba549d91219cf877f5f4a8e286f5bf34db"; format = "tar-gz"; strip_components = 1; to = "/"; })
  (s.archive { url = "https://github.com/petitstrawberry/scarlet-bundle-openjdk/releases/download/v0.1.23/openjdk-25-aarch64-v0.1.23.tar.gz"; sha256 = "sha256:121163b04de0b2caba9414e9a662fb022a9fe6fc7a4fab82d1a23d28accefe4d"; format = "tar-gz"; strip_components = 1; to = "/"; })
]
