//! Storage Access Framework bridge (Rust side).
//!
//! `ArchiCraftActivity` owns the system pickers: it stages the chosen document
//! as a copy under `getExternalFilesDir()/media/`, remembers the `content://`
//! URI of the destination and queues the answer as JSON. This module drives
//! those methods over JNI and hands the answers to `archicraft-app` through
//! [`AndroidFileOps`], which polls them once per frame — nothing here blocks
//! waiting for the picker, so the render loop never triggers an ANR.
//!
//! ARCHICRAFT_ANDROID_SAF_V1

use std::path::{Path, PathBuf};

use android_activity::AndroidApp;
use archicraft_app::android_files::{AndroidFileOps, PickResult};
use jni::{
    JavaVM, jni_sig, jni_str,
    objects::{JObject, JString, JValue},
};

/// Emitted at startup so a device log (and the packaged `.so` strings) can
/// confirm this shell — including the SAF file bridge — is the one running.
pub const SAF_MARKER: &str = "ARCHICRAFT_ANDROID_SAF_V1";

/// The Rust half of the Activity's file pickers.
pub struct Saf {
    app: AndroidApp,
    vm: JavaVM,
}

impl Saf {
    pub fn new(app: &AndroidApp) -> Self {
        // SAFETY: AndroidApp owns the live VM pointer for the lifetime of the
        // activity, and `from_raw` only null-checks it.
        let vm = unsafe { JavaVM::from_raw(app.vm_as_ptr() as *mut _) };
        Self { app: app.clone(), vm }
    }

    /// Calls `safRequestOpen()` on the Activity.
    fn request_open_raw(&self) -> jni::errors::Result<()> {
        self.vm.attach_current_thread(|env| {
            // AndroidApp returns an unowned global ref; `as_cast_raw` borrows
            // it without taking ownership.
            let activity_raw = self.app.activity_as_ptr() as jni::sys::jobject;
            // SAFETY: AndroidApp retains this global Activity reference.
            let activity = unsafe { env.as_cast_raw::<JObject>(&activity_raw)? };
            match env.call_method(&*activity, jni_str!("safRequestOpen"), jni_sig!("()V"), &[]) {
                Ok(_) => Ok(()),
                Err(error) => {
                    // The picker could not be started (a Java exception is
                    // pending); drop it so the next call starts clean.
                    env.exception_clear();
                    Err(error)
                }
            }
        })
    }

    /// Calls `safRequestSave(suggested)` on the Activity.
    fn request_save_raw(&self, suggested: &str) -> jni::errors::Result<()> {
        self.vm.attach_current_thread(|env| {
            let activity_raw = self.app.activity_as_ptr() as jni::sys::jobject;
            // SAFETY: AndroidApp retains this global Activity reference.
            let activity = unsafe { env.as_cast_raw::<JObject>(&activity_raw)? };
            let suggested = env.new_string(suggested)?;
            let suggested = JObject::from(suggested);
            match env.call_method(
                &*activity,
                jni_str!("safRequestSave"),
                jni_sig!("(Ljava/lang/String;)V"),
                &[JValue::Object(&suggested)],
            ) {
                Ok(_) => Ok(()),
                Err(error) => {
                    env.exception_clear();
                    Err(error)
                }
            }
        })
    }

    /// The next JSON answer of a picker, or `None` while none is queued.
    fn poll_raw(&self) -> jni::errors::Result<Option<String>> {
        self.vm.attach_current_thread(|env| {
            let activity_raw = self.app.activity_as_ptr() as jni::sys::jobject;
            // SAFETY: AndroidApp retains this global Activity reference.
            let activity = unsafe { env.as_cast_raw::<JObject>(&activity_raw)? };
            let value = env
                .call_method(&*activity, jni_str!("safPoll"), jni_sig!("()Ljava/lang/String;"), &[])
                .map_err(|error| {
                    env.exception_clear();
                    error
                })?
                .l()?;
            if value.is_null() {
                return Ok(None);
            }
            let value = env.cast_local::<JString>(value)?;
            Ok(Some(value.try_to_string(env)?))
        })
    }

    /// The staged path of a document the system handed the app, or `None`.
    fn intent_poll_raw(&self) -> jni::errors::Result<Option<String>> {
        self.vm.attach_current_thread(|env| {
            let activity_raw = self.app.activity_as_ptr() as jni::sys::jobject;
            // SAFETY: AndroidApp retains this global Activity reference.
            let activity = unsafe { env.as_cast_raw::<JObject>(&activity_raw)? };
            let value = env
                .call_method(
                    &*activity,
                    jni_str!("intentPoll"),
                    jni_sig!("()Ljava/lang/String;"),
                    &[],
                )
                .map_err(|error| {
                    // A missing `intentPoll` leaves a pending
                    // NoSuchMethodError on this shared JNI thread.
                    env.exception_clear();
                    error
                })?
                .l()?;
            if value.is_null() {
                return Ok(None);
            }
            let value = env.cast_local::<JString>(value)?;
            Ok(Some(value.try_to_string(env)?))
        })
    }

    /// Pushes the staged file to its remembered SAF destination: `OK` after a
    /// write, `NONE` for a path that never went through a picker, or
    /// `ERROR:<message>` when the provider refused the write.
    fn commit_raw(&self, path: &str) -> jni::errors::Result<String> {
        self.vm.attach_current_thread(|env| {
            let activity_raw = self.app.activity_as_ptr() as jni::sys::jobject;
            // SAFETY: AndroidApp retains this global Activity reference.
            let activity = unsafe { env.as_cast_raw::<JObject>(&activity_raw)? };
            let path = env.new_string(path)?;
            let path = JObject::from(path);
            let value = env
                .call_method(
                    &*activity,
                    jni_str!("safCommit"),
                    jni_sig!("(Ljava/lang/String;)Ljava/lang/String;"),
                    &[JValue::Object(&path)],
                )
                .map_err(|error| {
                    env.exception_clear();
                    error
                })?
                .l()?;
            if value.is_null() {
                return Ok(String::new());
            }
            let value = env.cast_local::<JString>(value)?;
            Ok(value.try_to_string(env)?)
        })
    }
}

/// Turns one queued JSON answer into the application's pick result.
///
/// The Activity answers with
/// `{"kind":"open"|"save","status":"ok"|"cancel"|"error",...}`; anything
/// unexpected is reported as a failure with the raw payload as the reason so
/// the user sees the picker did not work instead of silently doing nothing.
fn parse_pick(json: &str) -> PickResult {
    let value: serde_json::Value = match serde_json::from_str(json) {
        Ok(value) => value,
        Err(_) => {
            return PickResult::Failed {
                save: false,
                reason: json.to_owned(),
            };
        }
    };
    let save = value.get("kind").and_then(serde_json::Value::as_str) == Some("save");
    let status = value.get("status").and_then(serde_json::Value::as_str).unwrap_or("");
    match status {
        "ok" => match value.get("path").and_then(serde_json::Value::as_str) {
            Some(path) => {
                let path = PathBuf::from(path);
                if save {
                    PickResult::Save(path)
                } else {
                    PickResult::Open(path)
                }
            }
            None => PickResult::Failed {
                save,
                reason: "the picker returned no path".to_owned(),
            },
        },
        "cancel" => PickResult::Cancelled,
        _ => {
            let reason = value
                .get("message")
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned)
                .unwrap_or_else(|| json.to_owned());
            PickResult::Failed { save, reason }
        }
    }
}

/// Logs a failed bridge call (any Java exception was already cleared inside
/// the call, so the next one starts clean).
fn log_failure(what: &str, error: &jni::errors::Error) {
    log::error!("the Android file bridge failed in {what}: {error}");
}

impl AndroidFileOps for Saf {
    fn request_open(&self) -> bool {
        match self.request_open_raw() {
            Ok(()) => true,
            Err(error) => {
                log_failure("safRequestOpen", &error);
                false
            }
        }
    }

    fn request_save(&self, suggested: &str) -> bool {
        match self.request_save_raw(suggested) {
            Ok(()) => true,
            Err(error) => {
                log_failure("safRequestSave", &error);
                false
            }
        }
    }

    fn poll(&self) -> Option<PickResult> {
        match self.poll_raw() {
            Ok(Some(json)) => Some(parse_pick(&json)),
            Ok(None) => None,
            Err(error) => {
                log_failure("safPoll", &error);
                None
            }
        }
    }

    fn intent_poll(&self) -> Option<PathBuf> {
        match self.intent_poll_raw() {
            Ok(Some(path)) => Some(PathBuf::from(path)),
            Ok(None) => None,
            Err(error) => {
                log_failure("intentPoll", &error);
                None
            }
        }
    }

    fn commit(&self, path: &Path) {
        let Some(path) = path.to_str() else {
            return;
        };
        match self.commit_raw(path) {
            // `NONE` is the normal answer for a path that never went through
            // a picker (the app's own projects folder).
            Ok(result) if result.starts_with("ERROR") => {
                log::error!("could not write the document back through SAF: {result}");
            }
            Ok(_) => {}
            Err(error) => log_failure("safCommit", &error),
        }
    }
}
