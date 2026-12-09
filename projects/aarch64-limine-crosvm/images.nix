# Images of the crosvm bring-up project: Scarlet runs upstream crosvm in its
# Linux AArch64 environment, and crosvm boots a guest. Each fixture profile
# is an initramfs (native init and loader), an ext2 root filesystem (crosvm,
# its glibc runtime and the guest) and a Limine ESP; see README.md.
#
#   base   the minimal guest of fixtures/guest.S (SCARLET_CROSVM_GUEST_OK)
#   linux  Linux 6.12 with a BusyBox initramfs and a virtio-block disk
#          (SCARLET_CROSVM_LINUX_BLOCK_OK)
#
# The Android and Cuttlefish profiles need system images downloaded by hand
# and stay with the tools/prepare-*.py scripts.
s:
let
  inherit (s) pkgs;

  # crosvm and the Linux guest are built and published by scarlet-bundle-linux.
  # PLACEHOLDER: no published release contains them yet. Set `version` to the
  # first release that does, and both hashes to its assets'. The hashes below
  # are those of the archives scarlet-bundle-linux#4's check built.
  release = {
    version = "v0.3.0";
    crosvm = "22248847789e57efac385507845bdbedc97cf5bb67c36c8b379179ae71bbd9e4";
    linuxGuest = "3efd54cdab3a3f2d194c2bb114f0dcdb0f1d88ea8e91067aeefda04de69e4234";
  };
  url =
    name:
    "https://github.com/petitstrawberry/scarlet-bundle-linux/releases/download/${release.version}/${name}-aarch64-${release.version}.tar.zst";

  # Upstream crosvm with every glibc library it loads, at their paths below
  # the Linux AArch64 environment.
  crosvm = s.archive {
    url = url "crosvm";
    sha256 = release.crosvm;
    format = "tar-zst";
    strip_components = 1;
    to = "/systems/linux-aarch64";
  };
  linuxGuest = pkgs.runCommand "crosvm-linux-guest-aarch64" { nativeBuildInputs = [ pkgs.zstd ]; } ''
    mkdir -p $out
    tar --zstd -xf ${
      pkgs.fetchurl {
        url = url "crosvm-linux-guest";
        sha256 = release.linuxGuest;
      }
    } --strip-components=1 -C $out
  '';

  copy = source: to: {
    kind = "copy";
    inherit source to;
  };
  directories =
    name: paths:
    pkgs.runCommand name { } ''
      mkdir -p ${pkgs.lib.concatMapStringsSep " " (path: "$out/${path}") paths}
    '';

  # What the native init and the loader need at boot, and what crosvm needs
  # in the Linux environment.
  boot = directories "crosvm-boot-directories" [
    "bin"
    "dev"
    "mnt/newroot"
    "home"
    "shared"
    "tmp"
    "root"
  ];
  linuxDirectories = directories "crosvm-linux-directories" [
    "usr/bin"
    "lib"
    "guest"
    "root"
    "tmp"
    "dev"
    "proc"
    "sys"
  ];

  # The minimal guest: one page of code that prints its marker over MMIO.
  baseGuest = pkgs.runCommand "crosvm-base-guest" {
    nativeBuildInputs = [
      pkgs.llvmPackages_21.clang-unwrapped
      pkgs.llvmPackages_21.lld
    ];
  } ''
    clang --target=aarch64-unknown-none-elf -c ${s.here}/fixtures/guest.S -o guest.o
    mkdir -p $out
    ld.lld -Ttext=0x80080000 --oformat=binary guest.o -o $out/Image
  '';

  # Linux with an initramfs of BusyBox and the fixture's init script, and a
  # private disk the script reads, writes and reads back.
  linuxGuestFiles =
    pkgs.runCommand "crosvm-linux-guest-files"
      {
        nativeBuildInputs = [
          pkgs.cpio
          pkgs.e2fsprogs
        ];
      }
      ''
        root=$PWD/initramfs
        mkdir -p $root/bin $root/dev $root/proc $root/sys $root/tmp $root/mnt
        install -m755 ${linuxGuest}/guest/busybox $root/bin/busybox
        ln -s busybox $root/bin/sh
        install -m755 ${s.here}/fixtures/linux-init.sh $root/init
        mkdir -p $out
        cp ${linuxGuest}/guest/Image $out/Image
        (cd $root && find . | LC_ALL=C sort | cpio --quiet -o -H newc -R 0:0 --reproducible) > $out/initramfs.cpio

        mkdir block-input
        printf 'virtio-input\n' > block-input/input
        truncate -s 16M $out/data.ext2
        E2FSPROGS_FAKE_TIME=1 mkfs.ext2 -q -F -U clear \
          -E hash_seed=00000000-0000-0000-0000-000000000000 -d block-input $out/data.ext2
      '';

  # A profile's images, from its init (an `s.bin` layer installing /init) and
  # the guest files crosvm boots.
  profile =
    prefix: init: guest: {
      "${prefix}initramfs" = {
        format = "newc";
        output = ".scarlet/images/${prefix}initramfs.cpio";
        layers = [
          s.bundles.sgfx-native
          (copy boot "/")
          init
          (s.bin "scarlet-ld" "scarlet-ld" "/bin/scarlet-ld")
        ];
      };
      # crosvm and the guest's images are mapped, which needs ext2 backing.
      "${prefix}rootfs" = {
        console-root = true;
        format = "ext2";
        output = ".scarlet/images/${prefix}rootfs.ext2";
        layers = [
          s.bundles.sgfx-native
          (copy boot "/")
          init
          (s.bin "scarlet-ld" "scarlet-ld" "/bin/scarlet-ld")
          (copy linuxDirectories "/systems/linux-aarch64")
          crosvm
          (copy guest "/systems/linux-aarch64/guest")
        ];
      };
      "${prefix}boot" = {
        format = "limine-uefi";
        output = ".scarlet/images/${prefix}boot.img";
        cmdline = "console=ttyAMA0 init=/init";
        deps = [ "${prefix}initramfs" ];
        layers = [
          {
            kind = "image";
            source = "${prefix}initramfs";
            to = "/boot/initramfs";
          }
        ];
      };
    };
in
profile "" (s.bin "crosvm-smoke-init" "crosvm-smoke-init" "/init") baseGuest
// profile "linux-" (s.bin "crosvm-smoke-init-linux" "crosvm-smoke-init" "/init") linuxGuestFiles
