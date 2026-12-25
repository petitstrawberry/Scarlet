# Debian trixie Linux userspace from scarlet-bundle-debian v0.3.35.
# Producer manifest: e48e113884c73162f28593da265ece54c632380b.
# Only AArch64 artifacts are published for this pinned release.

s:
[
  (s.archive { url = "https://github.com/petitstrawberry/scarlet-bundle-debian/releases/download/v0.3.35/rootfs-{arch}-base-v0.3.35.tar.zst"; sha256 = { aarch64 = "sha256:1b5aa5904b1f67b25ba0e508ef2f9fd60705940ab5195d501848268368120ef2"; }; format = "tar-zst"; strip_components = 1; to = "/systems/linux-{arch}"; })

  # Runtime compatibility updates over the pinned Debian archive.
  { kind = "copy"; source = s.here + "/fs"; to = "/"; }
]
