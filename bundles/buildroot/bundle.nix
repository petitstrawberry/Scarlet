# Buildroot Linux userspace artifacts from scarlet-bundle-linux v0.1.0.
# Scarlet chooses their backing layout; artifact bytes/hashes are unchanged.
# Producer manifests: 8316aebb2ddcf7032120090fbac6a98d22b437f9.

s:
[
  (s.archive { url = "https://github.com/petitstrawberry/scarlet-bundle-linux/releases/download/v0.1.0/rootfs-{arch}-v0.1.0.tar.zst"; sha256 = { aarch64 = "sha256:4d94a1870a9be510987c61eb7371d35a7d31415ca49a56ecb8df74791a4e2eb0"; riscv64 = "sha256:b5911d2128a83d9bac7f79291a9e0ea2c5106b8fdfbb92d6b0e2177eee83ac4d"; }; format = "tar-zst"; strip_components = 1; to = "/systems/linux-{arch}"; })
  (s.archive { url = "https://github.com/petitstrawberry/scarlet-bundle-linux/releases/download/v0.1.0/mozc-{arch}-v0.1.0.tar.zst"; sha256 = { aarch64 = "sha256:727f20be6a009329e0be7c627f4dd07904588825077e4c431c943d9555499c26"; riscv64 = "sha256:72458aa767224fa7bd87a324a47faeeb524aad109b8c98aaaf83d304829eb5eb"; }; format = "tar-zst"; strip_components = 1; to = "/systems/linux-{arch}"; })
]
