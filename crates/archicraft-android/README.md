# ArchiCraft on Android

A native Android port of ArchiCraft, built **without changing the app's logic**.

ArchiCraft is already Rust + [eframe](https://github.com/emilk/egui) (egui) +
[wgpu](https://github.com/gfx-rs/wgpu), with its domain split into headless,
UI-free crates. The Android port reuses **exactly the same code**; this crate is
only a thin shell. It follows the pattern of
[artcraft-android](https://github.com/MostafaXS1/artcraft-android)
(`android_main` + `GameActivity` + app-private storage), with no rewriting of
upstream logic.

## What is reused unchanged

- `crates/archicraft-model` — domain model, command/undo, units (Rust only).
- `crates/archicraft-geometry` — meshes, wall junctions, plan cuts (Rust only).
- `crates/archicraft-ifcx` — IFCX (IFC5) reader/writer (Rust only).
- `crates/archicraft-app` — the full egui UI, tools, panels, wgpu views, and
  persistence. Two `#[cfg]` branches were added for Android (see below); the
  desktop behavior is untouched.

## What this crate adds (Android-only)

- `android_main(app: AndroidApp)` — Android `GameActivity` entry point
  (`android-activity` 0.6, `game-activity`; eframe `android-game-activity`).
- `android_logger` → logcat; ArchiCraft's `tracing` logging is also initialized.
- **App-private storage** for `DataDirs` (`internal_data_path` /
  `external_data_path`): preferences, autosave recovery, crash reports. No
  runtime permissions needed. Save falls back to `<app files>/projects/*.ifcx`.
- **wgpu renderer** (`eframe::Renderer::Wgpu`) on Android — **Vulkan** with
  wgpu's GLES fallback; same shaders/UI as desktop.
- **Gradle project** (`android/`, AGP 8.7.3, Gradle 8.11.1 wrapper) producing an
  APK; `.ifcx` “open with” intent filter; `arm64-v8a`.
- **Physical keyboard + mouse** work as on desktop (winit/Android); nothing
  touch-only is imposed in this first port.

## The `#[cfg]` changes in `archicraft-app`

`rfd` native dialogs are only used on non-Android (`cfg(not(target_os=
"android"))` dependency); desktop code is unchanged. On Android the same
`ask_save_path` / `pick_open_path` ask the system document picker instead and
return `None` while it is open — the answer arrives one frame later through
`AndroidFileOps` (see below). Files involved:

- `crates/archicraft-app/src/android_files.rs` — `AndroidFileOps` trait and
  `PickResult`; compiled on every target so the desktop build is untouched.
- `crates/archicraft-app/src/app.rs` — `set_android_files()`, the two picker
  entry points, `poll_android_files()` (once per frame) and the `commit()`
  after each save.

## Storage Access Framework (wired)

Android has no file dialog a Rust app can open, so documents go through the
system picker (`ACTION_OPEN_DOCUMENT` / `ACTION_CREATE_DOCUMENT`) and are
staged as a copy in app-private storage while their `content://` URI is
remembered for writing back:

1. Rust calls `safRequestOpen()` / `safRequestSave(name)` over JNI
   (`src/saf.rs`) — fire and forget, so the render loop never blocks (no ANR).
2. `ArchiCraftActivity` runs the picker, stages the chosen document under
   `getExternalFilesDir()/media/`, remembers `uri:<path> → content://` in
   SharedPreferences and queues an answer as JSON.
3. `ArchiCraftApp::poll_android_files()` reads one answer per frame through
   `safPoll()` and opens/saves the staged path like any desktop path.
4. Every save is pushed back to the chosen document with `safCommit(path)`
   (`openOutputStream(uri, "w")`, truncating; `NONE` for paths that never went
   through a picker, i.e. the app's own projects folder).

The native loop is woken with a `KEYCODE_UNKNOWN` key event whenever an answer
is queued, because egui only draws when something asks for a frame.

Opening an `.ifcx` from another app (`ACTION_VIEW`) is staged the same way and
picked up by `intentPoll()`.

## What is *not* wired yet

- **Android IME** niceties from artcraft-android (GameActivity IME polling,
  back-button→Escape, modifier synthesis). Physical keyboard works; the soft
  keyboard is best-effort via stock GameActivity.
- **System fonts** (`/system/fonts` fallback) — artcraft-android `system_fonts`.
- **UI scaling** defaults for tablets; Vulkan/GLES validation on real devices.
- **armv7 / x86_64** ABIs if needed (only `arm64-v8a` is scaffolded).

## Build

Requirements: Rust 1.97 + `rustup target add aarch64-linux-android`, `cargo-ndk`
(`cargo install cargo-ndk`), JDK 17 (`keytool` on the PATH), Android SDK + NDK.
`ANDROID_HOME` / `ANDROID_NDK_HOME` are used when set; otherwise the scripts
look for the usual SDK locations themselves.

```powershell
.\crates\archicraft-android\scripts\build-android.ps1          # signed release APK
.\crates\archicraft-android\scripts\build-android.ps1 -Debug   # debug APK
```

```bash
./crates/archicraft-android/scripts/build-android.sh           # signed release APK
./crates/archicraft-android/scripts/build-android.sh --debug   # debug APK
```

Both scripts: generate `android/keystore/archicraft.jks` the first time
(git-ignored, password `android`, override with `ARCHICRAFT_KEYSTORE_*`), run
`cargo ndk` for `arm64-v8a` and then Gradle.

Manual equivalent:

```bash
cargo ndk -t arm64-v8a -o crates/archicraft-android/android/app/src/main/jniLibs \
  build -p archicraft-android --release
( cd crates/archicraft-android/android && ./gradlew assembleRelease )
```

Output: `android/app/build/outputs/apk/release/*.apk` (signed) or
`.../apk/debug/*.apk`. Install with `adb install -r <apk>`; logs:
`adb logcat -s ArchiCraft`.

### What the packaged APK was checked to contain

- `lib/arm64-v8a/libarchicraft_android.so` only — the Gradle project filters
  that ABI, so a stray library from another build can never be shipped.
- `ArchiCraftActivity` in the dex together with every method the Rust bridge
  calls (`safRequestOpen`, `safRequestSave`, `safPoll`, `safCommit`,
  `intentPoll`).
- `ARCHICRAFT_ANDROID_SAF_V1` inside the `.so`, so the SAF bridge is the one
  linked.

## Status

- ✅ `cargo check` for `aarch64-linux-android` (`cargo ndk -t arm64-v8a check`).
- ✅ **SAF wired end to end**: `saf.rs` (JNI) ↔ `ArchiCraftActivity.java`
  (pickers, staging, `safCommit`, incoming intents) ↔ `archicraft-app`
  (poll-once-per-frame + commit).
- ✅ **`cdylib` `libarchicraft_android.so` builds + links** for `aarch64-linux-android`.
- ✅ Desktop (host) still compiles and passes its tests; `rfd` is gated to
  non-Android.
- ✅ **APK packaging verified**: `gradlew assembleDebug`/`assembleRelease`,
  35 MB, `arm64-v8a` only, bridge present in dex and `.so`.
- ⏳ **Runtime on a device/emulator not verified** (no Android device here):
  wgpu/Vulkan startup, the SAF pickers on screen and the write-back are the
  remaining things to check with `adb install` + `adb logcat -s ArchiCraft`.
