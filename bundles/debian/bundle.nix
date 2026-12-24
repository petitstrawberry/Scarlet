# Debian trixie Linux userspace from scarlet-bundle-debian v0.3.32.
# Producer manifest: 47e625e35578df59c5072af2f41666d1996d83c9.
# Only AArch64 artifacts are published for this pinned release.

s:
[
  (s.archive { url = "https://github.com/petitstrawberry/scarlet-bundle-debian/releases/download/v0.3.32/rootfs-{arch}-base-v0.3.32.tar.zst"; sha256 = { aarch64 = "sha256:4739f972ff9776a9187e4c3e7299667e65e2801146799be1f1577a514f6e3c30"; }; format = "tar-zst"; strip_components = 1; to = "/systems/linux-{arch}"; })

  # Runtime compatibility updates over the pinned Debian archive.
  { kind = "copy"; source = s.here + "/fs"; to = "/"; }
]
