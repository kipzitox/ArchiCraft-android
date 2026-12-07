//! Android shell for ArchiCraft.
//!
//! Reuses the unmodified desktop application (`archicraft-app`) on Android:
//! the only Android-specific code here is the `android_main` entry point, the
//! Android logger, app-private data directories, and renderer selection.
//! Everything else (model, geometry, IFCX, egui UI, wgpu rendering) is the
//! same Rust code that runs on Windows, macOS and Linux.
//!
//! On non-Android targets this crate compiles to an empty `cdylib`.

#![cfg(target_os = "android")]
// android-activity needs the `android_main` symbol exported with `no_mangle`.
#![allow(unsafe_code)]

use std::path::PathBuf;

use android_activity::AndroidApp;

use archicraft_app::ArchiCraftApp;
use archicraft_app::persistence::DataDirs;
use archicraft_app::persistence::crash;
use archicraft_app::persistence::prefs::Preferences;

mod saf;

/// Android native entry point (`GameActivity` calls `android_main` on start).
///
/// Mirrors `archicraft-app/src/main.rs`, but uses Android app-private storage
/// for data, has no command-line file argument, and uses the wgpu renderer.
#[unsafe(no_mangle)]
pub fn android_main(app: AndroidApp) {
    // Route `log`-based output (winit/egui/wgpu) to logcat.
    android_logger::init_once(
        android_logger::Config::default()
            .with_max_level(log::LevelFilter::Info)
            .with_tag("ArchiCraft"),
    );

    // Android shell: `logging::init` installs tracing; android_logger handles `log`.
    let log = archicraft_app::logging::init();

    // App-private storage (no runtime permissions needed).
    let root: PathBuf = app
        .internal_data_path()
        .or_else(|| app.external_data_path())
        .unwrap_or_else(|| std::env::temp_dir().join("ArchiCraft"));
    let _ = std::fs::create_dir_all(&root);

    // `DataDirs::locate()` (desktop) is replaced by an explicit Android root.
    let dirs = DataDirs::at(root);
    crash::install(dirs.crash_reports(), log.clone());
    let prefs = Preferences::load(&dirs.preferences_file());

    log::info!("starting ArchiCraft {} on Android", env!("CARGO_PKG_VERSION"));

    let viewport = egui::ViewportBuilder::default()
        .with_title("ArchiCraft")
        .with_app_id("archicraft")
        .with_inner_size([1280.0, 800.0]);
    // Android has no taskbar/dock icon to set; window icon is handled by the APK.

    let options = eframe::NativeOptions {
        viewport,
        renderer: eframe::Renderer::Wgpu,
        android_app: Some(app.clone()),
        ..eframe::NativeOptions::default()
    };

    // A physical keyboard + mouse works as on desktop; UI scaling follows the
    // device DPI. (No touch-only simplification is applied in this first port.)

    // Storage Access Framework: open/save pickers answered by the Activity and
    // polled once per frame by the application (see `saf.rs`).
    let saf = std::sync::Arc::new(saf::Saf::new(&app));
    log::info!("{}", saf::SAF_MARKER);

    if let Err(err) = eframe::run_native(
        "ArchiCraft",
        options,
        Box::new(move |_cc| {
            let mut archi = ArchiCraftApp::new(dirs, prefs, log, None);
            archi.set_android_files(saf);
            Ok(Box::new(archi))
        }),
    ) {
        log::error!("ArchiCraft Android exited with error: {err}");
    }
}
