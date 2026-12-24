# Debian trixie Linux userspace from scarlet-bundle-debian v0.3.29.
# Producer manifest: 5bf2b629dec2e0afa3b2928e8cdb9b86b4656858.
# Only AArch64 artifacts are published for this pinned release.

s:
[
  (s.archive { url = "https://github.com/petitstrawberry/scarlet-bundle-debian/releases/download/v0.3.29/rootfs-{arch}-base-v0.3.29.tar.zst"; sha256 = { aarch64 = "sha256:8990c5e16b92d1a3fa6c0cbf5c102f1bc08831c8d244431d35722e8fd836a18d"; }; format = "tar-zst"; strip_components = 1; to = "/systems/linux-{arch}"; })

  # Runtime compatibility updates over the pinned Debian archive.
  { kind = "copy"; source = s.here + "/fs"; to = "/"; }
]
