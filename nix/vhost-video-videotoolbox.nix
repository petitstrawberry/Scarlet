# The macOS host's vhost-user video daemon, which decodes with VideoToolbox
# for the guest's virtio-video device (SCARLET_VHOST_USER_VIDEO=1). One Swift
# file against the system frameworks; `cargo make build-vhost-video-videotoolbox`
# builds the same file with Xcode's toolchain.
{ lib, stdenv, swift }:
stdenv.mkDerivation {
  name = "vhost-video-videotoolbox";
  src = lib.fileset.toSource {
    root = ../tools/vhost-video-videotoolbox/Sources/vhost-video-videotoolbox;
    fileset = ../tools/vhost-video-videotoolbox/Sources/vhost-video-videotoolbox/main.swift;
  };
  nativeBuildInputs = [ swift ];
  buildPhase = ''
    runHook preBuild
    swiftc -O -o vhost_video_videotoolbox main.swift
    runHook postBuild
  '';
  installPhase = ''
    runHook preInstall
    install -Dm755 vhost_video_videotoolbox $out/bin/vhost_video_videotoolbox
    runHook postInstall
  '';
  meta = {
    mainProgram = "vhost_video_videotoolbox";
    platforms = lib.platforms.darwin;
  };
}
