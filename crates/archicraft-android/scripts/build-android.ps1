# Build a signed release APK for ArchiCraft on Android (arm64-v8a).
# Requires: Rust 1.97 + `rustup target add aarch64-linux-android`, `cargo-ndk`,
# JDK 17, Android SDK + NDK. Set ANDROID_HOME / ANDROID_NDK_HOME (or
# ANDROID_NDK_ROOT); the common SDK locations are tried when they are unset.
#
# A release keystore is created once under android/keystore/ (git-ignored) and
# reused afterwards; override the credentials with ARCHICRAFT_KEYSTORE_* if you
# have your own. Use `-Debug` for an APK signed with the Android debug key.
param([switch]$Debug)

$ErrorActionPreference = "Stop"

$here = Split-Path -Parent $MyInvocation.MyCommand.Path
$crate = Split-Path -Parent $here                 # crates/archicraft-android
$repo = Split-Path -Parent (Split-Path -Parent $crate)  # repo root
$android = Join-Path $crate "android"
$jni = Join-Path $android "app\src\main\jniLibs"

if (-not $env:ANDROID_NDK_HOME -and $env:ANDROID_NDK_ROOT) { $env:ANDROID_NDK_HOME = $env:ANDROID_NDK_ROOT }
if (-not $env:ANDROID_HOME -and $env:ANDROID_SDK_ROOT) { $env:ANDROID_HOME = $env:ANDROID_SDK_ROOT }
# Default SDK locations, so a plain shell (no ANDROID_HOME) still builds.
if (-not $env:ANDROID_HOME) {
    foreach ($candidate in @(
        (Join-Path $env:LOCALAPPDATA "Android\Sdk"),
        (Join-Path $env:USERPROFILE "Android\Sdk"),
        "C:\Android\Sdk"
    )) {
        if ($candidate -and (Test-Path $candidate)) { $env:ANDROID_HOME = $candidate; break }
    }
}
if (-not $env:ANDROID_HOME) { throw "ANDROID_HOME is not set and no Android SDK was found" }

# ---- release signing -------------------------------------------------------
if (-not $env:ARCHICRAFT_KEYSTORE_PASSWORD) { $env:ARCHICRAFT_KEYSTORE_PASSWORD = "android" }
if (-not $env:ARCHICRAFT_KEY_ALIAS) { $env:ARCHICRAFT_KEY_ALIAS = "archicraft" }
if (-not $env:ARCHICRAFT_KEY_PASSWORD) { $env:ARCHICRAFT_KEY_PASSWORD = $env:ARCHICRAFT_KEYSTORE_PASSWORD }
$keystore = Join-Path $android "keystore\archicraft.jks"
$env:ARCHICRAFT_KEYSTORE = $keystore
if (-not (Test-Path $keystore)) {
    Write-Host "== creating release keystore =="
    New-Item -ItemType Directory -Force (Split-Path -Parent $keystore) | Out-Null
    & keytool -genkeypair -keystore $keystore -keyalg RSA -keysize 2048 -validity 10000 `
        -alias $env:ARCHICRAFT_KEY_ALIAS `
        -storepass $env:ARCHICRAFT_KEYSTORE_PASSWORD -keypass $env:ARCHICRAFT_KEY_PASSWORD `
        -dname "CN=ArchiCraft Android, OU=ArchiCraft, O=ArchiCraft, C=US"
    if ($LASTEXITCODE -ne 0) { throw "keytool failed" }
}

Write-Host "== cargo ndk build (arm64-v8a) =="
Push-Location $repo
try {
    cargo ndk -t arm64-v8a -o $jni build -p archicraft-android --release
    if ($LASTEXITCODE -ne 0) { throw "cargo ndk failed" }
} finally { Pop-Location }

$task = if ($Debug) { "assembleDebug" } else { "assembleRelease" }
Write-Host "== gradle $task =="
Push-Location $android
try {
    & (Join-Path $android "gradlew.bat") $task
    if ($LASTEXITCODE -ne 0) { throw "gradle failed" }
} finally { Pop-Location }

$kind = if ($Debug) { "debug" } else { "release" }
$apk = Get-ChildItem -Recurse (Join-Path $android "app\build\outputs\apk\$kind") -Filter *.apk | Select-Object -First 1
Write-Host "APK: $($apk.FullName)"
