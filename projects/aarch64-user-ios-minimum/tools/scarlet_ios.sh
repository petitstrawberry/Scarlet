#!/bin/sh
# Build the iOS app of an iOS project, and run it in Simulator.
#
#     scarlet_ios.sh image [--target TARGET] [--release] [--locked]
#     scarlet_ios.sh run [--release] [--locked] [-- APP-ARGUMENTS...]
#
# The BSP builds here with Xcode. Everything the app carries besides it comes
# from the flake's scarlet-ios-inputs-<project> output, which Nix builds with
# the iOS userspace ABI: the images, the scheduler fixture and the signed
# catalog's ELF objects. SCARLET_IOS_INPUTS names another such directory.
set -eu

shared=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
project=$(CDPATH= cd -- "${SCARLET_IOS_PROJECT:-$shared}" && pwd)
repository=$(git -C "$shared" rev-parse --show-toplevel)
export SCARLET_IOS_PROJECT="$project"
export DEVELOPER_DIR=${SCARLET_IOS_DEVELOPER_DIR:-$(env -u DEVELOPER_DIR /usr/bin/xcode-select -p)}
unset SDKROOT
export IPHONEOS_DEPLOYMENT_TARGET=16.0

usage() {
    echo "usage: $0 image|run [--target TARGET] [--release] [--locked] [-- APP-ARGUMENTS...]" >&2
    exit 2
}

[ $# -gt 0 ] || usage
operation=$1
shift
case "$operation" in
    image|run) ;;
    *) usage ;;
esac

target=aarch64-apple-ios-sim
profile=debug
release=
locked=
while [ $# -gt 0 ]; do
    case "$1" in
        --) shift; break ;;
        --target) [ $# -gt 1 ] || usage; target=$2; shift ;;
        --target=*) target=${1#--target=} ;;
        --release) release=--release; profile=release ;;
        --locked) locked=--locked ;;
        *) usage ;;
    esac
    shift
done
case "$target" in
    aarch64-apple-ios-sim) sdk=iphonesimulator ;;
    aarch64-apple-ios)
        if [ "$operation" = run ]; then
            echo "The iOS runner uses Simulator. Use image for device packaging." >&2
            exit 2
        fi
        sdk=iphoneos
        ;;
    *) echo "Unsupported iOS BSP target: $target" >&2; exit 2 ;;
esac

cargo scarlet build --project "$project" --target "$target" $release $locked
executable=${CARGO_TARGET_DIR:-$shared/bsp/target}/$target/$profile/scarlet

inputs=${SCARLET_IOS_INPUTS:-$(nix build --no-link --print-out-paths \
    "$repository#scarlet-ios-inputs-$(basename "$project")")}

images="$project/.scarlet/images"
mkdir -p "$images"
path="$images/$sdk-$profile.app-path"
SCARLET_IOS_INPUTS=$inputs SCARLET_IOS_EXECUTABLE=$executable \
    "$shared/tools/build_app.sh" "$sdk" "$images/$sdk" > "$path.tmp"
mv "$path.tmp" "$path"
cat "$path"

if [ "$operation" = run ]; then
    if [ "$profile" = release ]; then
        export SCARLET_RELEASE=1
    else
        export SCARLET_RELEASE=0
    fi
    exec "$shared/tools/run_ios.sh" "$@"
fi
