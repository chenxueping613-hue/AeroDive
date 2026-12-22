#!/bin/bash
set -euo pipefail
cd "$(dirname "$0")/.."
[[ "$(uname -s)" == Darwin ]] || { echo 'Requires macOS and Xcode' >&2; exit 1; }
export MACOSX_DEPLOYMENT_TARGET=14.0
export CARGO_TARGET_DIR="$PWD/target"
case "$(uname -m)" in
  arm64) host=aarch64-apple-darwin ;;
  x86_64) host=x86_64-apple-darwin ;;
  *) exit 1 ;;
esac
# The Windows checkout has a gnullvm build default. Always set the target.
cargo test --locked --target "$host"
dest="$PWD/dist/AeroDive.app"
bin="$dest/Contents/MacOS"
mkdir -p "$bin"
cp native/Info.plist "$dest/Contents/Info.plist"
plutil -lint "$dest/Contents/Info.plist"
arches="$(uname -m)"
if [[ "${1:-}" == "--universal" ]]; then
    arches="arm64 x86_64"
    rustup target add aarch64-apple-darwin x86_64-apple-darwin
fi
rust=()
swift=()
for arch in $arches; do
    target="$arch-apple-darwin"
    if [[ "$arch" == arm64 ]]; then target=aarch64-apple-darwin; fi
    dir="$CARGO_TARGET_DIR/$target/release"
    mkdir -p "$dir"
    xcrun swiftc -swift-version 5 -O -parse-as-library -target "$arch-apple-macos14.0" \
      native/*.swift -o "$dir/aerodive-native" \
      -Xlinker -sectcreate -Xlinker __TEXT -Xlinker __info_plist -Xlinker "$PWD/native/Info.plist"
    cargo build --release --locked --target "$target"
    rust+=("$dir/aerodive")
    swift+=("$dir/aerodive-native")
done
if [[ "${#rust[@]}" == 2 ]]; then
    xcrun lipo -create "${rust[@]}" -output "$bin/aerodive"
    xcrun lipo -create "${swift[@]}" -output "$bin/aerodive-native"
else
    cp "${rust[0]}" "${swift[0]}" "$bin/"
fi
codesign -f -s - "$bin/aerodive-native"
codesign -f -s - "$dest"
codesign --verify --strict --deep "$dest"
"$bin/aerodive" --version
echo '{}' | "$bin/aerodive-native" selftest
python3 scripts/smoke-macos.py "$bin" --headless
ditto -c -k --keepParent "$dest" "$PWD/dist/AeroDive-macOS.zip"
