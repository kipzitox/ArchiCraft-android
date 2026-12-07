#!/usr/bin/env bash
# Build a signed release APK for ArchiCraft on Android (arm64-v8a).
# Requires: Rust 1.97 + `rustup target add aarch64-linux-android`, `cargo-ndk`,
# JDK 17, Android SDK + NDK. ANDROID_HOME / ANDROID_NDK_HOME are tried, then
# the common SDK locations. Pass --debug for an APK signed with the Android
# debug key instead.
set -euo pipefail

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
crate="$(dirname "$here")"
repo="$(dirname "$(dirname "$crate")")"
android="$crate/android"
jni="$android/app/src/main/jniLibs"

export ANDROID_NDK_HOME="${ANDROID_NDK_HOME:-${ANDROID_NDK_ROOT:-}}"
export ANDROID_HOME="${ANDROID_HOME:-${ANDROID_SDK_ROOT:-}}"
if [ -z "$ANDROID_HOME" ]; then
    for candidate in "$HOME/Android/Sdk" "$HOME/Library/Android/sdk" /opt/android-sdk; do
        if [ -d "$candidate" ]; then ANDROID_HOME="$candidate"; export ANDROID_HOME; break; fi
    done
fi
[ -n "$ANDROID_HOME" ] || { echo "ANDROID_HOME is not set and no Android SDK was found" >&2; exit 1; }

# ---- release signing -------------------------------------------------------
export ARCHICRAFT_KEYSTORE_PASSWORD="${ARCHICRAFT_KEYSTORE_PASSWORD:-android}"
export ARCHICRAFT_KEY_ALIAS="${ARCHICRAFT_KEY_ALIAS:-archicraft}"
export ARCHICRAFT_KEY_PASSWORD="${ARCHICRAFT_KEY_PASSWORD:-$ARCHICRAFT_KEYSTORE_PASSWORD}"
keystore="$android/keystore/archicraft.jks"
export ARCHICRAFT_KEYSTORE="$keystore"
if [ ! -f "$keystore" ]; then
    echo "== creating release keystore =="
    mkdir -p "$(dirname "$keystore")"
    keytool -genkeypair -keystore "$keystore" -keyalg RSA -keysize 2048 -validity 10000 \
        -alias "$ARCHICRAFT_KEY_ALIAS" \
        -storepass "$ARCHICRAFT_KEYSTORE_PASSWORD" -keypass "$ARCHICRAFT_KEY_PASSWORD" \
        -dname "CN=ArchiCraft Android, OU=ArchiCraft, O=ArchiCraft, C=US"
fi

echo "== cargo ndk build (arm64-v8a) =="
( cd "$repo" && cargo ndk -t arm64-v8a -o "$jni" build -p archicraft-android --release )

task=assembleRelease
kind=release
if [ "${1:-}" = "--debug" ]; then task=assembleDebug; kind=debug; fi
echo "== gradle $task =="
( cd "$android" && ./gradlew "$task" )

find "$android/app/build/outputs/apk/$kind" -name '*.apk' -print
