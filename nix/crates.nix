# Cargo packages of this repository that bundles install files from, by the
# name bundles use. Which binaries and libraries a package builds follows from
# the bundles and images that install them, so none are listed here. A package
# outside user/ names the further repository `paths` it builds from. An
# attribute named after an architecture holds settings for that one only.
{
  # The crosvm project's native init, which execs crosvm. The command line is
  # compiled in, so each fixture profile builds its own.
  crosvm-smoke-init = { dir = "projects/aarch64-limine-crosvm/init"; lock = "projects/aarch64-limine-crosvm/init/Cargo.lock"; paths = [ "/projects/aarch64-limine-crosvm/init" ]; };
  crosvm-smoke-init-linux = {
    dir = "projects/aarch64-limine-crosvm/init";
    lock = "projects/aarch64-limine-crosvm/init/Cargo.lock";
    package = "crosvm-smoke-init";
    paths = [ "/projects/aarch64-limine-crosvm/init" ];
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
  scarlet-containers = { dir = "user/containers"; lock = ".cargo/Cargo.lock"; };
  scarlet-bluetooth = { dir = "user/bluetooth"; lock = "user/bluetooth/Cargo.lock"; };
  scarlet-ld = { dir = "user/scarlet-ld"; lock = "user/scarlet-ld/Cargo.lock"; };
  scarlet-std-bin = { dir = "user/std-bin"; lock = ".cargo/Cargo.lock"; };
  scarlet-tonic-demo = { dir = "user/tonic-demo"; lock = ".cargo/Cargo.lock"; };
  scarlet-websocket-demo = { dir = "user/websocket-demo"; lock = ".cargo/Cargo.lock"; };
  scarlet-wpa-supplicant = { dir = "user/wpa-supplicant"; lock = "user/wpa-supplicant/Cargo.lock"; };
  sws-client-c = { dir = "user/lib/sws-client-c"; };
  userprogram = {
    dir = "user/bin";
    lock = ".cargo/Cargo.lock";
    # Its default `ui` feature needs SGFX, which has no 32-bit Scarlet API;
    # RV32 installs only its console programs, as x86-64 does without a desktop.
    riscv32.defaultFeatures = false;
    x86_64.defaultFeatures = false;
  };
  # Console programs alone, without the UI suite; the hosted Linux /init.
  userprogram-console = { dir = "user/bin"; lock = ".cargo/Cargo.lock"; package = "userprogram"; defaultFeatures = false; };
  # The same, position-independent; the /init of the iOS projects.
  userprogram-ios-init = { dir = "user/bin"; lock = ".cargo/Cargo.lock"; package = "userprogram"; features = [ "ios-init-pie" ]; defaultFeatures = false; };
  # The same with the hosted initramfs layout; the hosted macOS /init.
  userprogram-hosted = { dir = "user/bin"; lock = ".cargo/Cargo.lock"; package = "userprogram"; features = [ "hosted-init-layout" ]; defaultFeatures = false; };
  # The guest half of the macOS hosted SGFX driver.
  sgfx-hosted = {
    dir = "projects/aarch64-user-macos-full/bsp/sgfx-driver";
    lock = "projects/aarch64-user-macos-full/bsp/sgfx-driver/Cargo.lock";
    paths = [ "/projects/aarch64-user-macos-full/bsp/sgfx-driver" "/projects/shared/hosted/sgfx/protocol" ];
  };
  # The player with the stateless H.264 decoder as well.
  video-player-stateless = { dir = "user/video_player"; lock = ".cargo/Cargo.lock"; package = "video_player"; features = [ "av1-stateful-hw" "h264-stateful-hw" "h264-stateless-hw" "mp4-aac" ]; defaultFeatures = false; };
  video-player = { dir = "user/video_player"; lock = ".cargo/Cargo.lock"; package = "video_player"; features = [ "av1-stateful-hw" "h264-stateful-hw" "mp4-aac" ]; defaultFeatures = false; };
  vulkan-canvas-demo = { dir = "user/vulkan-canvas-demo"; lock = ".cargo/Cargo.lock"; };
}
