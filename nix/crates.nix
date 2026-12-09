# Cargo packages of this repository that bundles install files from, by the
# name bundles use. Which binaries and libraries a package builds follows from
# the bundles and images that install them, so none are listed here.
{
  # The crosvm project's native init, which execs crosvm. The command line is
  # compiled in, so each fixture profile builds its own.
  crosvm-smoke-init = { dir = "projects/aarch64-limine-crosvm/init"; lock = "projects/aarch64-limine-crosvm/init/Cargo.lock"; };
  crosvm-smoke-init-linux = {
    dir = "projects/aarch64-limine-crosvm/init";
    lock = "projects/aarch64-limine-crosvm/init/Cargo.lock";
    package = "crosvm-smoke-init";
    env.SCARLET_CROSVM_ARGS = builtins.concatStringsSep "\n" [
      "/usr/bin/crosvm" "--no-syslog" "--log-level" "debug" "run"
      "--disable-sandbox" "--no-pmu" "--no-rng" "--no-usb" "--cpus" "1" "--mem" "512"
      "--initrd" "/guest/initramfs.cpio"
      "--params" "earlycon=uart8250,mmio,0x3f8 console=ttyS0 rdinit=/init nokaslr loglevel=7 panic=-1 scarlet.block_check=1"
      "--serial" "type=stdout,hardware=serial,num=1,console=true,stdin=false"
      "--block" "path=/guest/data.ext2,ro=false,lock=false"
      "/guest/Image"
    ];
  };
  scarlet-app-demo = { dir = "user/app-demo"; lock = ".cargo/Cargo.lock"; };
  scarlet-bluetooth = { dir = "user/bluetooth"; lock = "user/bluetooth/Cargo.lock"; };
  scarlet-ld = { dir = "user/scarlet-ld"; lock = "user/scarlet-ld/Cargo.lock"; };
  scarlet-std-bin = { dir = "user/std-bin"; lock = ".cargo/Cargo.lock"; };
  scarlet-tonic-demo = { dir = "user/tonic-demo"; lock = ".cargo/Cargo.lock"; };
  scarlet-websocket-demo = { dir = "user/websocket-demo"; lock = ".cargo/Cargo.lock"; };
  scarlet-wpa-supplicant = { dir = "user/wpa-supplicant"; lock = "user/wpa-supplicant/Cargo.lock"; };
  sws-client-c = { dir = "user/lib/sws-client-c"; };
  userprogram = { dir = "user/bin"; lock = ".cargo/Cargo.lock"; };
  # The player with the stateless H.264 decoder as well.
  video-player-stateless = { dir = "user/video_player"; lock = ".cargo/Cargo.lock"; package = "video_player"; features = [ "av1-stateful-hw" "h264-stateful-hw" "h264-stateless-hw" "mp4-aac" ]; defaultFeatures = false; };
  video-player = { dir = "user/video_player"; lock = ".cargo/Cargo.lock"; package = "video_player"; features = [ "av1-stateful-hw" "h264-stateful-hw" "mp4-aac" ]; defaultFeatures = false; };
  vulkan-canvas-demo = { dir = "user/vulkan-canvas-demo"; lock = ".cargo/Cargo.lock"; };
}
