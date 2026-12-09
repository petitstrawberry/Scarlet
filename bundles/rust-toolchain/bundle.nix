s:
[
  # Native Rust v0.1.0-dev.79f356924d1a; requires /bin/scarlet-ld from Scarlet 0029eddc427898c1d15c3a19cda985d1b0632afc.
  # Select this release explicitly when building a Scarlet image.
  (s.archive { url = "https://github.com/petitstrawberry/scarlet-rust-nix/releases/download/v0.1.0-dev.79f356924d1a/native-rust-{arch}-v0.1.0-dev.79f356924d1a.tar.zst"; sha256 = { aarch64 = "sha256:1e4bb3bb2a335fe6fe728319f624abf320d62b2cccce16f9f8e57a5327d13dc7"; riscv64 = "sha256:5bcc0e6810e2be08ab653662030dbc1bf05a4c66a1abd6472e0686da2f2526a5"; }; format = "tar-zst"; strip_components = 1; to = "/opt/scarlet/toolchains/rust/v0.1.0-dev.79f356924d1a"; })
  { kind = "copy"; source = s.here + "/fs"; to = "/"; }
]
