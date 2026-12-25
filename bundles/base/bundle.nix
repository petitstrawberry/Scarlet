# Scarlet Base Bundle
# Essential system directories and binaries for boot and basic shell access.

s:
[
  { kind = "copy"; source = s.here + "/fs"; to = "/"; }

  # The OS trust store is an updateable file shared by TLS clients. Its source
  # is the pinned nixpkgs cacert derivation, not a compiler-embedded root list.
  { kind = "copy"; source = s.files.caCertificates; to = "/etc/ssl/certs/ca-certificates.crt"; }

  # Native ELF64 interpreter. RV32 skips this layer until scarlet-ld gains
  # 32-bit ELF support.
  (s.only [ "aarch64" "riscv64" "x86_64" ] (s.bin "scarlet-ld" "scarlet-ld" "/bin/scarlet-ld"))
  (s.bin "userprogram" "init" "/init")
  (s.bin "userprogram" "sh" "/bin/sh")
  (s.bin "userprogram" "run-as" "/bin/run-as")
  (s.bin "userprogram" "login" "/bin/login")
  (s.bin "userprogram" "console-job" "/bin/console-job")
  (s.bin "scarlet-std-bin" "stemd" "/bin/stemd")
  (s.bin "scarlet-std-bin" "logd" "/bin/logd")
  (s.bin "scarlet-std-bin" "logctl" "/bin/logctl")
  (s.bin "userprogram" "sbusd" "/bin/sbusd")
  (s.bin "scarlet-std-bin" "hello" "/bin/hello")
  (s.bin "scarlet-std-bin" "kernel-info" "/bin/kernel-info")
  (s.bin "userprogram" "ps" "/bin/ps")
  (s.bin "scarlet-std-bin" "shutdown" "/bin/shutdown")
  (s.bin "scarlet-std-bin" "reboot" "/bin/reboot")
  (s.bin "scarlet-std-bin" "top" "/bin/top")
  (s.bin "scarlet-std-bin" "kill" "/bin/kill")
  (s.bin "userprogram" "scpm" "/bin/scpm")
  (s.bin "userprogram" "netcfgd" "/bin/netcfgd")
  (s.bin "userprogram" "sshd" "/bin/sshd")
  (s.bin "scarlet-std-bin" "resolverd" "/bin/resolverd")
  (s.bin "scarlet-std-bin" "ntpd" "/bin/ntpd")
]
