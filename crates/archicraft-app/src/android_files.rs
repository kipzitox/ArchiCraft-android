//! File dialogs and document write-back on Android (Storage Access
//! Framework).
//!
//! Android has no native file dialog a Rust desktop app can open: the
//! system's document picker runs in Java, and the chosen document is staged
//! as a copy in app-private storage while its `content://` URI is remembered
//! for writing back. The shell's Activity answers the pickers; the
//! application polls those answers once per frame through [`AndroidFileOps`]
//! and pushes every save to the remembered URI with
//! [`AndroidFileOps::commit`].
//!
//! The trait lives here so the desktop application compiles unchanged: only
//! an Android build ever sees a value, injected by `crates/archicraft-android`
//! before the first frame.

use std::path::{Path, PathBuf};

/// The answer of one completed file pick.
#[derive(Debug)]
pub enum PickResult {
    /// The open picker finished: the staged copy to open.
    Open(PathBuf),
    /// The save picker finished: the staged file to write.
    Save(PathBuf),
    /// The user dismissed the picker.
    Cancelled,
    /// The picker failed; `save` names which one failed, `reason` says why
    /// (shown to the user).
    Failed { save: bool, reason: String },
}

/// The Android shell's half of open/save, implemented over JNI in
/// `crates/archicraft-android`.
pub trait AndroidFileOps {
    /// Starts the system open picker (`ACTION_OPEN_DOCUMENT`). Returns
    /// whether the request reached the Activity.
    fn request_open(&self) -> bool;

    /// Starts the system save picker (`ACTION_CREATE_DOCUMENT`) suggesting
    /// `suggested` as the file name. Returns whether the request reached the
    /// Activity.
    fn request_save(&self, suggested: &str) -> bool;

    /// The next finished pick, if any; called once per frame.
    fn poll(&self) -> Option<PickResult>;

    /// A document the system handed to the app (`ACTION_VIEW` on an
    /// `.ifcx`), staged in app-private storage and returned once.
    fn intent_poll(&self) -> Option<PathBuf>;

    /// Pushes the file just written at `path` to its remembered SAF
    /// destination. A no-op for paths that never went through a pick.
    fn commit(&self, path: &Path);
}
