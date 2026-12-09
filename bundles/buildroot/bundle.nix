# Buildroot Linux userspace artifacts from scarlet-bundle-linux v0.2.0.
# Scarlet chooses their backing layout; artifact bytes/hashes are unchanged.
# Producer manifests: cb987e1c4a1bcbca3b70023e97d3afc294e54e6b.

s:
[
  (s.archive { url = "https://github.com/petitstrawberry/scarlet-bundle-linux/releases/download/v0.2.0/rootfs-{arch}-v0.2.0.tar.zst"; sha256 = { aarch64 = "sha256:2842c9352bc6cc9df9807867bdedd43d548095a9bdfec72220cf5d2de77f1c24"; riscv64 = "sha256:7fb0a78a337515394bf7c5240da6a0a4bd85c26e4a44e35d84ed3e529a3a7b3f"; }; format = "tar-zst"; strip_components = 1; to = "/systems/linux-{arch}"; })
  (s.archive { url = "https://github.com/petitstrawberry/scarlet-bundle-linux/releases/download/v0.2.0/mozc-{arch}-v0.2.0.tar.zst"; sha256 = { aarch64 = "sha256:0980daf8225a7b24c1975d52749f1a9f7fce7a5358c48b26e0c027739a932aac"; riscv64 = "sha256:fe1e0eb395916db8a594a7f7f39130d3f5efa504a50c8039551f2436ef4732c9"; }; format = "tar-zst"; strip_components = 1; to = "/systems/linux-{arch}"; })
]
