#!/usr/bin/env bash
# Package cargo-ndk output into a signed installable APK.
#
# Usage: scripts/package-android-apk.sh <cargo-ndk-output-dir> <output.apk>
# The ndk output dir must contain <abi>/libandroid_demo.so per ABI.
# Requires Android SDK (build-tools, platforms) and a JDK.
set -euo pipefail

ndk_out="$1"
out_apk="$2"
mkdir -p "$(dirname "$out_apk")"
repo_root="$(cd "$(dirname "$0")/.." && pwd)"
manifest="$repo_root/mobile/android-demo/AndroidManifest.xml"

: "${ANDROID_HOME:?ANDROID_HOME must be set}"
build_tools="$(ls -d "$ANDROID_HOME"/build-tools/* | sort -V | tail -1)"
platform_jar="$(ls -d "$ANDROID_HOME"/platforms/android-* | sort -V | tail -1)/android.jar"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT

echo "build-tools: $build_tools"
echo "android.jar: $platform_jar"

# 1. Stub classes.dex — modern Android rejects APKs with no dex.
mkdir -p "$work/dexsrc"
printf 'public class Stub {}\n' > "$work/dexsrc/Stub.java"
javac -d "$work/dexsrc" "$work/dexsrc/Stub.java"
mkdir -p "$work/dex"
"$build_tools/d8" --output "$work/dex" "$work/dexsrc/Stub.class"

# 2. Base APK with binary AndroidManifest.xml via aapt2 link.
"$build_tools/aapt2" link -o "$work/base.apk" \
  -I "$platform_jar" \
  --manifest "$manifest"

# 3. Assemble: base.apk + classes.dex + lib/<abi>/*.so.
mkdir -p "$work/add/lib"
cp -r "$ndk_out/." "$work/add/lib/"
cp "$work/dex/classes.dex" "$work/add/classes.dex"
cp "$work/base.apk" "$work/app.apk"
(cd "$work/add" && zip -q -r "$work/app.apk" lib classes.dex)

# 4. Sign with a debug key.
keytool -genkeypair -keystore "$work/debug.keystore" -alias androiddebugkey \
  -keyalg RSA -keysize 2048 -validity 10000 \
  -storepass android -keypass android \
  -dname "CN=Android Debug,O=Android,C=US" 2>/dev/null || true
"$build_tools/apksigner" sign \
  --ks "$work/debug.keystore" --ks-pass pass:android --key-pass pass:android \
  --out "$out_apk" "$work/app.apk"
"$build_tools/apksigner" verify --print-certs "$out_apk" | head -3

echo "packaged: $out_apk"
unzip -l "$out_apk" | grep -E 'classes.dex|lib.*\.so|AndroidManifest'
