//! The application window (UI-001, PRJ-003, PRJ-004, PRJ-008).

use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use archicraft_ifcx::{MigrationReport, Problem};
use archicraft_model::template::default_metric_project;
use eframe::egui_wgpu;
use egui::{Id, RichText, ThemePreference, Ui, ViewportCommand, WidgetText};
use egui_tiles::{SimplificationOptions, Tile, TileId, Tiles, Tree, UiResponse};

use crate::commands::{CommandCtx, CommandId, Invocation, Origin, Registry, Target, view, view_keys};
use crate::document::{Document, unsaved_question, window_title};
use crate::i18n::{self, Localizer};
use crate::persistence::autosave::{Abandoned, Autosaver, Clock, Session, SystemClock, find_abandoned};
use crate::persistence::crash::{RecentLog, reports_since};
use crate::persistence::prefs::{BROWSER_MIN_WIDTH, Preferences, ThemeChoice};
use crate::persistence::{DataDirs, save_atomically};
use crate::tr;
use crate::ui::dialogs::{self, Dialogs};
use crate::ui::{browser, icons, properties, shell, style, tab_bar, view_bar};
use crate::views::plan;
use crate::views::view3d::{self, View3dState, model_bounds};
use crate::workspace::{Pane, Request, Workspace};

/// The extensions the open and save dialogs list (IFX-001). Backups end in
/// `.bak` or `.bakN` and are therefore not listed (PRJ-005).
pub const IFCX_EXTENSIONS: &[&str] = &["ifcx"];

/// The path a save writes to: `path` with `.ifcx` added when the chosen name
/// has no extension (IFX-001).
pub fn with_ifcx_extension(path: PathBuf) -> PathBuf {
    if path.extension().is_none() {
        path.with_extension(IFCX_EXTENSIONS[0])
    } else {
        path
    }
}

/// What to do once unsaved changes are saved or discarded.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Then {
    New,
    Open(Option<PathBuf>),
    Close,
    Quit,
    Recover(usize),
}

/// Work to do after a prompt closes, with access to the whole application.
type FollowUp = Box<dyn FnOnce(&mut ArchiCraftApp, &egui::Context)>;

#[derive(Clone, Debug)]
enum Prompt {
    Unsaved(Then),
    Message {
        title: String,
        text: String,
    },
    /// PRJ-008: what was skipped or repaired, and, for a file of an earlier
    /// ArchiCraft format, the migration (IFX-062).
    LoadReport {
        migrated: Option<MigrationReport>,
    },
    /// IFX-062: the file was written by a newer ArchiCraft.
    OverwriteNewer {
        save_as: bool,
    },
}

impl Prompt {
    fn title(&self) -> String {
        match self {
            Prompt::Unsaved(_) => tr!("modal-unsaved-title"),
            Prompt::Message { title, .. } => title.clone(),
            Prompt::LoadReport { .. } => tr!("modal-load-report-title"),
            Prompt::OverwriteNewer { .. } => tr!("modal-newer-title"),
        }
    }
}

pub struct ArchiCraftApp {
    dirs: DataDirs,
    pub(crate) ws: Workspace,
    tree: Tree<Pane>,
    pub(crate) dialogs: Dialogs,
    session: Option<Session>,
    autosaver: Autosaver,
    /// The time the autosave interval is measured with (PRJ-004).
    clock: Arc<dyn Clock>,
    /// When the last autosave was queued, by `clock`.
    last_autosave: Duration,
    load_problems: Vec<Problem>,
    prompt: Option<Prompt>,
    recovery: Vec<Abandoned>,
    crash_reports: Vec<PathBuf>,
    quit_confirmed: bool,
    newer_confirmed: bool,
    title: String,
    theme: Option<ThemeChoice>,
    /// The user-interface language, installed at the start of every frame
    /// (NFR-L10N-001).
    localizer: Rc<Localizer>,
    released: Vec<View3dState>,
    /// A drag of the browser's edge changed its width in the preferences,
    /// which are saved once the drag ends (UI-015).
    browser_resized: bool,
    /// A lower limit than Appendix D.9's for the files opened or recovered
    /// (NFR-SEC-003), set only by tests; `None` reads them with
    /// [`archicraft_ifcx::load_path`] and its limit.
    file_size_limit: Option<u64>,
    /// When set, [`ArchiCraftApp::invoke`] records invocations here instead
    /// of running them (tests).
    recorder: Option<Vec<Invocation>>,
    /// When set, the save dialog answers from here instead of opening the
    /// native dialog (tests).
    save_dialog: Option<SaveDialogStub>,
    /// Android only: the shell's Storage Access Framework operations,
    /// injected by `crates/archicraft-android` before the first frame.
    #[cfg(target_os = "android")]
    android_files: Option<std::sync::Arc<dyn crate::android_files::AndroidFileOps>>,
    /// Android only: the system picker the application is waiting for.
    #[cfg(target_os = "android")]
    android_pick: Option<AndroidPick>,
    _log: Arc<RecentLog>,
}

/// Android: which system picker the application is waiting for.
#[cfg(target_os = "android")]
enum AndroidPick {
    Open,
    Save,
}

/// The save dialog's stand-in in tests: the path it answers and how often it
/// was asked.
#[derive(Debug)]
struct SaveDialogStub {
    answer: Option<PathBuf>,
    asked: usize,
}

impl std::fmt::Debug for ArchiCraftApp {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ArchiCraftApp")
            .field("ws", &self.ws)
            .finish_non_exhaustive()
    }
}

fn default_tree(ws: &Workspace) -> Tree<Pane> {
    let mut panes = vec![Pane::Plan(ws.doc.project.storeys.ground())];
    if let Some(view) = ws.doc.project.views.first() {
        panes.push(Pane::View3d(view.id));
    }
    Tree::new_tabs(Id::new("archicraft-views"), panes)
}

impl ArchiCraftApp {
    /// Creates the application. `open` is a project given on the command
    /// line.
    pub fn new(dirs: DataDirs, prefs: Preferences, log: Arc<RecentLog>, open: Option<PathBuf>) -> Self {
        Self::with_clock(dirs, prefs, log, open, Arc::new(SystemClock::new()))
    }

    /// Creates the application with the autosave interval measured by
    /// `clock` (PRJ-004), so that tests can step through it (AS-05).
    pub fn with_clock(
        dirs: DataDirs,
        prefs: Preferences,
        log: Arc<RecentLog>,
        open: Option<PathBuf>,
        clock: Arc<dyn Clock>,
    ) -> Self {
        let undo_steps = prefs.undo_steps;
        let ws = Workspace::new(Document::new(default_metric_project(), undo_steps), prefs);
        let tree = default_tree(&ws);
        let session = match Session::start(&dirs.recovery()) {
            Ok(s) => Some(s),
            Err(e) => {
                tracing::error!("autosave is unavailable: {e}");
                None
            }
        };
        let recovery = find_abandoned(&dirs.recovery());
        let crash_reports = reports_since(&dirs.crash_reports(), ws.prefs.last_crash_report.as_deref());
        let mut app = Self {
            dirs,
            ws,
            tree,
            dialogs: Dialogs::default(),
            session,
            autosaver: Autosaver::new(),
            last_autosave: clock.now(),
            clock,
            load_problems: Vec::new(),
            prompt: None,
            recovery,
            crash_reports,
            quit_confirmed: false,
            newer_confirmed: false,
            title: String::new(),
            theme: None,
            localizer: Rc::new(Localizer::english()),
            released: Vec::new(),
            browser_resized: false,
            file_size_limit: None,
            recorder: None,
            save_dialog: None,
            #[cfg(target_os = "android")]
            android_files: None,
            #[cfg(target_os = "android")]
            android_pick: None,
            _log: log,
        };
        if let Some(path) = open {
            app.open_path(&path);
        }
        app
    }

    /// The workspace, for tests.
    pub fn workspace(&mut self) -> &mut Workspace {
        &mut self.ws
    }

    /// Android: hands the shell's Storage Access Framework operations to the
    /// application. Called once by `crates/archicraft-android` before the
    /// first frame; on desktop this method does not exist.
    #[cfg(target_os = "android")]
    pub fn set_android_files(&mut self, ops: std::sync::Arc<dyn crate::android_files::AndroidFileOps>) {
        self.android_files = Some(ops);
    }

    /// The autosaves written so far, after waiting up to `timeout` for the
    /// queued ones; `None` if some are still pending. For tests (AS-05).
    #[doc(hidden)]
    pub fn autosaves_written(&self, timeout: Duration) -> Option<usize> {
        self.autosaver.wait_idle(timeout).then(|| self.autosaver.written())
    }

    /// The layout of the views, for tests that build a split (UI-007).
    #[doc(hidden)]
    pub fn tree_mut(&mut self) -> &mut Tree<Pane> {
        &mut self.tree
    }

    /// The frame and latency samples so far (NFR-PERF-001).
    #[cfg(feature = "perf")]
    pub fn perf(&self) -> &crate::perf::PerfRecorder {
        &self.ws.perf
    }

    /// The title of the open application prompt, for tests
    /// (NFR-USE-004).
    #[doc(hidden)]
    pub fn prompt_title(&self) -> Option<String> {
        self.prompt.as_ref().map(Prompt::title)
    }

    /// For tests: lowers the file size limit, so that they can open an
    /// oversized file without writing 2 GB.
    #[doc(hidden)]
    pub fn set_file_size_limit(&mut self, limit: u64) {
        self.file_size_limit = Some(limit);
    }

    /// Reads the project file at `path` with the size limit of Appendix D.9
    /// (NFR-SEC-003), or the lower one a test set.
    fn load_path(&self, path: &Path) -> Result<archicraft_ifcx::ReadOutcome, Problem> {
        match self.file_size_limit {
            Some(limit) => archicraft_ifcx::load_path_with_limit(path, limit),
            None => archicraft_ifcx::load_path(path),
        }
    }

    /// Switches the user-interface language from the next frame on
    /// (NFR-L10N-001), for example to the en-XA pseudo-locale in tests.
    pub fn set_localizer(&mut self, localizer: Rc<Localizer>) {
        self.localizer = localizer;
    }

    fn message(&mut self, title: String, text: impl Into<String>) {
        self.prompt = Some(Prompt::Message {
            title,
            text: text.into(),
        });
    }

    fn replace_document(&mut self, doc: Document) {
        // 3D views hold GPU textures registered with egui; release them on
        // the next frame, when the render state is at hand.
        self.released.extend(self.ws.views_3d.drain().map(|(_, state)| state));
        self.ws.replace_document(doc);
        self.tree = default_tree(&self.ws);
        self.newer_confirmed = false;
    }

    /// Opens a project file (PRJ-003, PRJ-008), checking its size before
    /// reading it (NFR-SEC-003). A file of an earlier ArchiCraft format is
    /// migrated by the reader; the load report and the status line say so
    /// (IFX-062).
    pub fn open_path(&mut self, path: &Path) {
        match self.load_path(path) {
            Ok(outcome) => {
                let doc = Document::opened(
                    outcome.project,
                    path.to_owned(),
                    outcome.newer_format,
                    self.ws.prefs.undo_steps,
                );
                self.replace_document(doc);
                self.load_problems = outcome.problems;
                if !self.load_problems.is_empty() {
                    self.prompt = Some(Prompt::LoadReport {
                        migrated: outcome.migrated.clone(),
                    });
                }
                self.ws.prefs.add_recent(path);
                self.save_prefs();
                let shown = path.display().to_string();
                self.ws.info(match &outcome.migrated {
                    Some(m) => tr!(
                        "status-opened-migrated",
                        path = shown,
                        from = m.from.to_string(),
                        to = m.to.to_string()
                    ),
                    None => tr!("status-opened", path = shown),
                });
            }
            Err(problem) => {
                let reason = self.ws.render(&problem.located());
                let text = tr!(
                    "modal-cannot-open-text",
                    path = path.display().to_string(),
                    reason = reason
                );
                self.message(tr!("modal-cannot-open-title"), text);
            }
        }
    }

    pub(crate) fn save_prefs(&mut self) {
        if let Err(e) = self.ws.prefs.save(&self.dirs.preferences_file()) {
            tracing::warn!("preferences not saved: {e}");
        }
    }

    /// Saves the project (PRJ-003, PRJ-005, NFR-REL-001…003). Returns true
    /// if it was saved.
    pub(crate) fn save(&mut self, save_as: bool) -> bool {
        if self.ws.doc.newer_format && !self.newer_confirmed {
            self.prompt = Some(Prompt::OverwriteNewer { save_as });
            return false;
        }
        let path = match (&self.ws.doc.path, save_as) {
            (Some(path), false) => path.clone(),
            _ => {
                let answer = match &mut self.save_dialog {
                    Some(stub) => {
                        stub.asked += 1;
                        stub.answer.clone()
                    }
                    None => self.ask_save_path(),
                };
                match answer {
                    Some(p) => with_ifcx_extension(p),
                    None => return false,
                }
            }
        };
        self.save_to(&path)
    }

    /// Asks where to save. Native dialog on desktop; on Android the system
    /// save picker (Storage Access Framework), whose staged answer arrives
    /// through [`Self::poll_android_files`] — so this returns `None` while
    /// the picker is open and the save completes when it answers.
    fn ask_save_path(&mut self) -> Option<PathBuf> {
        #[cfg(not(target_os = "android"))]
        {
            let mut dialog = rfd::FileDialog::new()
                .add_filter(tr!("file-filter-ifcx"), IFCX_EXTENSIONS)
                .set_file_name(format!("{}.{}", self.ws.doc.project.info.name, IFCX_EXTENSIONS[0]));
            if let Some(dir) = self.ws.doc.path.as_ref().and_then(|p| p.parent()) {
                dialog = dialog.set_directory(dir);
            }
            dialog.save_file()
        }
        #[cfg(target_os = "android")]
        {
            if self.android_pick.is_some() {
                return None;
            }
            let name = format!("{}.{}", self.ws.doc.project.info.name, IFCX_EXTENSIONS[0]);
            match &self.android_files {
                Some(ops) => {
                    if ops.request_save(&name) {
                        self.android_pick = Some(AndroidPick::Save);
                    } else {
                        tracing::warn!("the Android save picker could not be started");
                    }
                    None
                }
                None => {
                    // No shell injected (tests): the app's own projects folder.
                    let dir = self.dirs.root().join("projects");
                    let _ = std::fs::create_dir_all(&dir);
                    let safe: String = name
                        .chars()
                        .map(|c| {
                            if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_' | ' ') {
                                c
                            } else {
                                '_'
                            }
                        })
                        .collect();
                    Some(with_ifcx_extension(dir.join(safe)))
                }
            }
        }
    }

    /// Asks which project to open. Native dialog on desktop; on Android the
    /// system open picker (Storage Access Framework), whose staged answer
    /// arrives through [`Self::poll_android_files`] — so this returns `None`
    /// while the picker is open and the document opens when it answers.
    fn pick_open_path(&mut self) -> Option<PathBuf> {
        #[cfg(not(target_os = "android"))]
        {
            rfd::FileDialog::new()
                .add_filter(tr!("file-filter-ifcx"), IFCX_EXTENSIONS)
                .pick_file()
        }
        #[cfg(target_os = "android")]
        {
            if self.android_pick.is_some() {
                return None;
            }
            match &self.android_files {
                Some(ops) => {
                    if ops.request_open() {
                        self.android_pick = Some(AndroidPick::Open);
                    } else {
                        tracing::warn!("the Android open picker could not be started");
                    }
                }
                None => tracing::warn!("no Android file bridge injected; cannot open a document"),
            }
            None
        }
    }

    /// Android: takes the answers of the system file pickers and of the
    /// documents the system handed the app, once per frame.
    #[cfg(target_os = "android")]
    fn poll_android_files(&mut self, ctx: &egui::Context) {
        use crate::android_files::PickResult;
        let Some(ops) = self.android_files.clone() else {
            return;
        };
        while let Some(result) = ops.poll() {
            match result {
                PickResult::Open(path) => {
                    self.android_pick = None;
                    self.open_path(&path);
                }
                PickResult::Save(path) => {
                    self.android_pick = None;
                    self.save_to(&path);
                }
                PickResult::Cancelled => self.android_pick = None,
                PickResult::Failed { save, reason } => {
                    self.android_pick = None;
                    tracing::warn!("the Android file picker failed: {reason}");
                    if save {
                        self.message(tr!("modal-not-saved-title"), reason);
                    } else {
                        self.message(tr!("modal-cannot-open-title"), reason);
                    }
                }
            }
        }
        while let Some(path) = ops.intent_poll() {
            self.open_path(&path);
        }
        if self.android_pick.is_some() {
            // The frame loop sleeps when nothing asks for a frame; keep them
            // coming so the picker's answer is taken as soon as it arrives.
            ctx.request_repaint_after(std::time::Duration::from_millis(100));
        }
    }

    /// Writes the project to `path`, indented if the preferences ask for it
    /// (IFX-008). Save, Save as and the confirmed overwrite of a newer file
    /// (IFX-062) all end here.
    pub fn save_to(&mut self, path: &Path) -> bool {
        let (bytes, warnings) = self.ws.doc.to_bytes(&self.ws.prefs.author, self.ws.prefs.indented_ifcx);
        match save_atomically(path, &bytes, self.ws.prefs.backups) {
            Ok(()) => {
                self.ws.doc.saved_to(path.to_owned());
                self.ws.prefs.add_recent(path);
                self.save_prefs();
                // Android: push the staged file to the document the user
                // chose in the system save picker (no-op for paths that
                // never went through SAF).
                #[cfg(target_os = "android")]
                if let Some(ops) = &self.android_files {
                    ops.commit(path);
                }
                if let Some(session) = &self.session {
                    session.clear();
                }
                match warnings.first() {
                    Some(w) => {
                        let warning = self.ws.render(&w.located());
                        self.ws.error(tr!("status-saved-with-warnings", warning = warning));
                    }
                    None => self.ws.info(tr!("status-saved", path = path.display().to_string())),
                }
                true
            }
            Err(e) => {
                let text = tr!(
                    "modal-not-saved-text",
                    path = path.display().to_string(),
                    reason = e.to_string()
                );
                self.message(tr!("modal-not-saved-title"), text);
                false
            }
        }
    }

    /// Runs `then`, first asking to save unsaved changes (PRJ-003).
    pub(crate) fn guard(&mut self, ctx: &egui::Context, then: Then) {
        if self.ws.doc.is_dirty() {
            self.prompt = Some(Prompt::Unsaved(then));
        } else {
            self.proceed(ctx, then);
        }
    }

    fn proceed(&mut self, ctx: &egui::Context, then: Then) {
        match then {
            Then::New | Then::Close => {
                let doc = Document::new(default_metric_project(), self.ws.prefs.undo_steps);
                self.replace_document(doc);
                self.load_problems.clear();
                if let Some(session) = &self.session {
                    session.clear();
                }
            }
            Then::Open(path) => {
                let path = path.or_else(|| self.pick_open_path());
                if let Some(path) = path {
                    self.open_path(&path);
                }
            }
            Then::Quit => {
                self.quit_confirmed = true;
                ctx.send_viewport_cmd(ViewportCommand::Close);
            }
            Then::Recover(index) => {
                if index < self.recovery.len() {
                    let abandoned = self.recovery.remove(index);
                    match self
                        .load_path(&abandoned.model)
                        .map_err(|p| self.ws.render(&p.located()))
                    {
                        Ok(outcome) => {
                            let doc = Document::recovered(
                                outcome.project,
                                abandoned.info.original_path.clone(),
                                self.ws.prefs.undo_steps,
                            );
                            self.replace_document(doc);
                            self.load_problems = outcome.problems;
                            abandoned.discard();
                            self.ws.info(tr!("status-recovered"));
                        }
                        Err(e) => self.message(tr!("modal-recovery-failed-title"), e),
                    }
                }
            }
        }
    }

    pub(crate) fn open_pane(&mut self, pane: Pane) {
        if let Pane::Plan(storey) = pane {
            self.ws.active_storey = storey;
        }
        self.ws.active_pane = Some(pane);
        if let Some(tile) = self.tree.tiles.find_pane(&pane) {
            self.tree.make_active(|id, _| id == tile);
            return;
        }
        let new = self.tree.tiles.insert_pane(pane);
        // Add the tab to the tab group that shows the most recent view.
        let target = self.tree.tiles.iter().find_map(|(id, tile)| match tile {
            Tile::Container(egui_tiles::Container::Tabs(_)) => Some(*id),
            _ => None,
        });
        match target {
            Some(tabs) => {
                if let Some(Tile::Container(container)) = self.tree.tiles.get_mut(tabs) {
                    container.add_child(new);
                }
            }
            None => {
                let tabs = self.tree.tiles.insert_tab_tile(vec![new]);
                self.tree.root = Some(tabs);
            }
        }
        self.tree.make_active(|id, _| id == new);
    }

    /// A pane the tabs show, for the active pane after its tab went.
    fn shown_pane(&self) -> Option<Pane> {
        self.tree
            .active_tiles()
            .into_iter()
            .find_map(|tile| match self.tree.tiles.get(tile) {
                Some(Tile::Pane(pane)) => Some(*pane),
                _ => None,
            })
    }

    /// Panes in tab order, for next/previous tab.
    fn panes(&self) -> Vec<Pane> {
        let mut out = Vec::new();
        fn walk(tiles: &Tiles<Pane>, id: TileId, out: &mut Vec<Pane>) {
            match tiles.get(id) {
                Some(Tile::Pane(p)) => out.push(*p),
                Some(Tile::Container(c)) => {
                    for child in c.children() {
                        walk(tiles, *child, out);
                    }
                }
                None => {}
            }
        }
        if let Some(root) = self.tree.root {
            walk(&self.tree.tiles, root, &mut out);
        }
        out
    }

    pub(crate) fn cycle_tab(&mut self, step: isize) {
        let panes = self.panes();
        if panes.is_empty() {
            return;
        }
        let current = self
            .ws
            .active_pane
            .and_then(|p| panes.iter().position(|q| *q == p))
            .unwrap_or(0) as isize;
        let next = (current + step).rem_euclid(panes.len() as isize) as usize;
        self.open_pane(panes[next]);
    }

    /// Fits `pane` to the model, or to the elements `ids` (VIEW-014).
    pub(crate) fn zoom_pane(&mut self, pane: Option<Pane>, ids: Option<Vec<archicraft_model::ElementId>>) {
        match pane {
            Some(Pane::Plan(storey)) => {
                let plan = self.ws.doc.plan(storey);
                if let Some(state) = self.ws.plan_views.get_mut(&storey) {
                    let rect = state.last_rect;
                    match ids {
                        Some(ids) => state.zoom_to(rect, &plan, &ids),
                        None => state.fit(rect, &plan),
                    }
                }
            }
            Some(Pane::View3d(view)) => {
                let geometry = self.ws.doc.geometry();
                let bounds = model_bounds(&self.ws.doc.project, &geometry, ids.as_deref());
                if let Some(state) = self.ws.views_3d.get_mut(&view) {
                    state.fit(bounds);
                }
            }
            None => {}
        }
    }

    /// Zooms the active view to exactly `percent` about its centre, the
    /// zoom typed into the view-control bar (UI-001): a plan to the camera
    /// scale at which it reads `percent` against its drawing scale, as one
    /// step of previous zoom (VIEW-014), a 3D view to the camera distance.
    /// View state, so no undo step (UND-005).
    fn set_zoom_percent(&mut self, ctx: &egui::Context, percent: f64) {
        match self.ws.active_pane {
            Some(Pane::Plan(storey)) => {
                if let Some(state) = self.ws.plan_views.get_mut(&storey) {
                    let drawing_scale = f64::from(state.scale.denominator());
                    let scale = view_bar::plan_zoom_scale(percent, ctx.zoom_factor(), drawing_scale);
                    state.zoom_by(scale / state.camera.scale);
                }
            }
            Some(Pane::View3d(view)) => {
                if let Some(state) = self.ws.views_3d.get_mut(&view) {
                    state.set_zoom_percent(percent);
                }
            }
            None => {}
        }
    }

    /// Invokes the command `id` on `target` (UI-017). Menus, shortcuts and
    /// the toolbar all come through here; with the test recorder installed
    /// the invocation is recorded instead of run.
    pub fn invoke(&mut self, ctx: &egui::Context, id: CommandId, target: Target, origin: Origin) {
        if let Some(recorder) = &mut self.recorder {
            recorder.push(Invocation { id, target, origin });
            return;
        }
        let Some(spec) = Registry::get().spec(id.as_str()) else {
            tracing::warn!(%id, "unknown command");
            return;
        };
        tracing::debug!(%id, ?origin, "command");
        // ANN-007: a command leaves the inline text editor, which commits
        // its text first, so that Save, New, Open and the rest see it.
        if !self.ws.commit_text_editor() {
            return;
        }
        (spec.handler)(self, ctx, target);
    }

    /// Records the following invocations instead of running them, for tests
    /// of what menus and shortcuts invoke.
    #[doc(hidden)]
    pub fn record_invocations(&mut self) {
        self.recorder = Some(Vec::new());
    }

    /// The invocations recorded since the last call.
    #[doc(hidden)]
    pub fn take_invocations(&mut self) -> Vec<Invocation> {
        self.recorder.as_mut().map(std::mem::take).unwrap_or_default()
    }

    /// Lets the save dialog answer `path` (`None` for Cancel) instead of
    /// opening the native dialog, for tests of the first save (PRJ-003).
    #[doc(hidden)]
    pub fn stub_save_dialog(&mut self, path: Option<PathBuf>) {
        self.save_dialog = Some(SaveDialogStub { answer: path, asked: 0 });
    }

    /// How often the stubbed save dialog was asked since
    /// [`ArchiCraftApp::stub_save_dialog`].
    #[doc(hidden)]
    pub fn save_dialogs_asked(&self) -> usize {
        self.save_dialog.as_ref().map_or(0, |stub| stub.asked)
    }

    /// The state commands are shown and enabled in this frame.
    fn command_ctx(&self, ctx: &egui::Context) -> CommandCtx {
        CommandCtx::new(&self.ws, ctx.text_edit_focused(), &self.dialogs)
    }

    /// Keyboard shortcuts (UI-008, HW-003): the default bindings of the
    /// registry whose scope is active (see [`Scope::is_active`]). Only
    /// TextSafe bindings work while a text field has focus; Canvas bindings,
    /// among them every single key, are off while a tool takes point input
    /// or a value is being typed, also when the typing starts in this frame:
    /// '3ft' arriving at once is a typed length, not a 3 and Fit (INP-003).
    ///
    /// [`Scope::is_active`]: crate::commands::Scope::is_active
    fn shortcuts(&mut self, ctx: &egui::Context) {
        let typing = ctx.text_edit_focused();
        let nf = self.ws.prefs.number_format();
        let starts_typing = ctx.input(|i| {
            i.events
                .iter()
                .find_map(|e| match e {
                    egui::Event::Text(text) => Some(text),
                    _ => None,
                })
                .is_some_and(|text| self.ws.input.starts_typing(self.ws.consumer(), text, &nf))
        });
        let drawing = starts_typing || self.ws.input.captures_keys(self.ws.consumer());
        let triggered =
            ctx.input_mut(|i| Registry::get().consume_shortcuts(i, |scope| scope.is_active(typing, drawing)));
        for id in triggered {
            let target = Target::active(&self.ws);
            self.invoke(ctx, id, target, Origin::Shortcut);
        }
    }

    fn autosave(&mut self, ctx: &egui::Context) {
        let interval = Duration::from_secs(u64::from(self.ws.prefs.autosave_minutes) * 60);
        if let Some(session) = &self.session
            && self.ws.doc.needs_autosave()
            && self.clock.now().saturating_sub(self.last_autosave) >= interval
        {
            #[cfg(feature = "perf")]
            let started = std::time::Instant::now();
            let geometry = self.ws.doc.geometry();
            self.autosaver.request(
                session,
                &self.ws.doc.project,
                geometry,
                self.ws.doc.path.clone(),
                &self.ws.prefs.author,
            );
            self.ws.doc.mark_autosaved();
            self.last_autosave = self.clock.now();
            #[cfg(feature = "perf")]
            self.ws
                .perf
                .record(crate::perf::Metric::AutosaveBlocking, started.elapsed());
        }
        ctx.request_repaint_after(Duration::from_secs(30));
    }

    fn update_title_and_theme(&mut self, ctx: &egui::Context) {
        let title = window_title(&self.ws.doc);
        if title != self.title {
            ctx.send_viewport_cmd(ViewportCommand::Title(title.clone()));
            self.title = title;
        }
        if self.theme != Some(self.ws.prefs.theme) {
            // UI-001: one text size in the bars, for both themes, from the
            // first frame on.
            style::apply(ctx);
            ctx.set_theme(match self.ws.prefs.theme {
                ThemeChoice::System => ThemePreference::System,
                ThemeChoice::Light => ThemePreference::Light,
                ThemeChoice::Dark => ThemePreference::Dark,
            });
            self.theme = Some(self.ws.prefs.theme);
        }
    }

    fn handle_close_request(&mut self, ctx: &egui::Context) {
        if ctx.input(|i| i.viewport().close_requested()) && !self.quit_confirmed {
            // ANN-007: the open text editor's text counts as unsaved. While
            // the project rejects it, the window stays open with the editor
            // and the status line names the error.
            if !self.ws.commit_text_editor() {
                ctx.send_viewport_cmd(ViewportCommand::CancelClose);
                return;
            }
            if self.ws.doc.is_dirty() {
                ctx.send_viewport_cmd(ViewportCommand::CancelClose);
                self.prompt = Some(Prompt::Unsaved(Then::Quit));
            } else {
                self.quit_confirmed = true;
            }
        }
    }

    fn prompts(&mut self, ctx: &egui::Context) {
        let Some(prompt) = self.prompt.clone() else {
            return;
        };
        let mut close = false;
        let mut follow_up: Option<FollowUp> = None;
        let modal = egui::Modal::new(Id::new("prompt")).show(ctx, |ui| {
            ui.set_max_width(480.0);
            ui.heading(prompt.title());
            match &prompt {
                Prompt::Unsaved(then) => {
                    ui.label(unsaved_question(&self.ws.doc));
                    ui.separator();
                    ui.horizontal(|ui| {
                        let then = then.clone();
                        if ui.button(tr!("modal-save")).clicked() {
                            close = true;
                            follow_up = Some(Box::new(move |app, ctx| {
                                if app.save(false) {
                                    app.proceed(ctx, then);
                                }
                            }));
                        } else if ui.button(tr!("modal-dont-save")).clicked() {
                            close = true;
                            let then = then.clone();
                            follow_up = Some(Box::new(move |app, ctx| app.proceed(ctx, then)));
                        } else if ui.button(tr!("modal-cancel")).clicked() {
                            close = true;
                        }
                    });
                }
                Prompt::Message { text, .. } => {
                    ui.label(text);
                    if ui.button(tr!("modal-ok")).clicked() {
                        close = true;
                    }
                }
                Prompt::LoadReport { migrated } => {
                    if let Some(m) = migrated {
                        ui.label(tr!(
                            "modal-load-report-migrated",
                            from = m.from.to_string(),
                            to = m.to.to_string()
                        ));
                    }
                    ui.label(tr!("modal-load-report-text"));
                    egui::ScrollArea::vertical().max_height(300.0).show(ui, |ui| {
                        for p in &self.load_problems {
                            ui.label(self.ws.render(&p.located()));
                        }
                    });
                    if ui.button(tr!("modal-ok")).clicked() {
                        close = true;
                    }
                }
                Prompt::OverwriteNewer { save_as } => {
                    ui.label(tr!("modal-newer-text"));
                    ui.horizontal(|ui| {
                        let save_as = *save_as;
                        if ui.button(tr!("modal-save-anyway")).clicked() {
                            close = true;
                            follow_up = Some(Box::new(move |app, _| {
                                app.newer_confirmed = true;
                                app.save(save_as);
                            }));
                        }
                        if ui.button(tr!("modal-cancel")).clicked() {
                            close = true;
                        }
                    });
                }
            }
        });
        if modal.should_close() && !matches!(prompt, Prompt::Unsaved(_)) {
            close = true;
        }
        if close {
            self.prompt = None;
        }
        if let Some(f) = follow_up {
            f(self, ctx);
        }
    }

    fn startup_windows(&mut self, ctx: &egui::Context) {
        if !self.recovery.is_empty() && self.prompt.is_none() {
            let mut action: Option<(usize, bool)> = None;
            let mut later = false;
            egui::Window::new(tr!("startup-recovery-title"))
                .collapsible(false)
                .resizable(false)
                .show(ctx, |ui| {
                    ui.label(tr!("startup-recovery-text"));
                    for (i, a) in self.recovery.iter().enumerate() {
                        ui.horizontal(|ui| {
                            let place = a
                                .info
                                .original_path
                                .as_ref()
                                .map_or_else(|| tr!("startup-recovery-never-saved"), |p| p.display().to_string());
                            ui.label(tr!(
                                "startup-recovery-entry",
                                name = a.info.project_name.as_str(),
                                time = a.info.saved_at.as_str(),
                                place = place,
                            ));
                            if ui.button(tr!("startup-recovery-recover")).clicked() {
                                action = Some((i, true));
                            }
                            if ui.button(tr!("startup-recovery-discard")).clicked() {
                                action = Some((i, false));
                            }
                        });
                    }
                    if ui.button(tr!("startup-recovery-later")).clicked() {
                        later = true;
                    }
                });
            match action {
                Some((i, true)) => self.guard(ctx, Then::Recover(i)),
                Some((i, false)) => {
                    let a = self.recovery.remove(i);
                    a.discard();
                }
                None => {}
            }
            if later {
                self.recovery.clear();
            }
        }
        if !self.crash_reports.is_empty() {
            let mut dismissed = false;
            egui::Window::new(tr!("startup-crash-title"))
                .collapsible(false)
                .show(ctx, |ui| {
                    ui.label(tr!("startup-crash-text"));
                    for path in &self.crash_reports {
                        ui.horizontal(|ui| {
                            ui.monospace(path.display().to_string());
                            if ui.small_button(tr!("startup-crash-copy-path")).clicked() {
                                ctx.copy_text(path.display().to_string());
                            }
                        });
                    }
                    if ui.button(tr!("modal-ok")).clicked() {
                        dismissed = true;
                    }
                });
            if dismissed {
                self.ws.prefs.last_crash_report = self
                    .crash_reports
                    .first()
                    .and_then(|p| p.file_name())
                    .map(|n| n.to_string_lossy().into_owned());
                self.crash_reports.clear();
                self.save_prefs();
            }
        }
    }

    /// Advances a scripted measurement (`ARCHICRAFT_PERF_SCRIPT`): opens its
    /// view, moves the camera every frame, drops the warm-up frames and quits
    /// at the end; `on_exit` writes the results.
    #[cfg(feature = "perf")]
    fn drive_script(&mut self, ctx: &egui::Context) {
        let Some(run) = self.ws.perf.script_mut() else {
            return;
        };
        let script = run.script;
        match run.advance() {
            Some(frame) => {
                if frame == crate::perf::WARM_UP_FRAMES {
                    self.ws.perf.reset_samples();
                }
                if let Some(pane) = script.pane(&self.ws) {
                    if frame == 0 {
                        self.open_pane(pane);
                    }
                    script.step(&mut self.ws, pane, frame);
                }
                // egui repaints only on input: without this the run would
                // measure idle time.
                ctx.request_repaint();
            }
            None if !self.quit_confirmed => {
                self.quit_confirmed = true;
                ctx.send_viewport_cmd(ViewportCommand::Close);
            }
            None => {}
        }
    }

    /// Closes a pending edit sample once the geometry and the active plan
    /// show the new revision (NFR-PERF-006).
    #[cfg(feature = "perf")]
    fn settle_edit(&mut self) {
        let storey = match self.ws.active_pane {
            Some(Pane::Plan(storey)) => Some(storey),
            _ => None,
        };
        let current = self.ws.doc.is_current(storey);
        self.ws.perf.edit_settled(self.ws.doc.project.revision, current);
    }

    /// The project browser (VIEW-003) in a right panel whose left edge the
    /// user drags to make it wider or narrower, between
    /// [`BROWSER_MIN_WIDTH`] and half the window (UI-015). The width the
    /// preferences keep is the one shown, after a restart too: while egui's
    /// own record of the panel holds another width (none yet, one from
    /// eframe's memory or from before a drag), the panel is set to it
    /// exactly; otherwise it may take any width in its range, so the edge
    /// shows the two-way resize cursor. A drag of the edge stores the new
    /// width and saves it once the drag ends. The browser's scroll area
    /// takes the panel's full width: shrunk to its rows, it set the panel's
    /// width every frame and undid every resize.
    fn browser_panel(&mut self, ui: &mut Ui, cx: &CommandCtx) {
        let id = Id::new("browser");
        let max = (ui.ctx().content_rect().width() / 2.0).max(BROWSER_MIN_WIDTH);
        let width = self.ws.prefs.browser_width.clamp(BROWSER_MIN_WIDTH, max);
        let dragging = ui.ctx().dragged_id().is_some();
        let in_step = egui::containers::panel::PanelState::load(ui.ctx(), id)
            .is_some_and(|state| (state.outer_rect.width() - width).abs() <= 0.25);
        let panel = egui::Panel::right(id).resizable(true);
        // An exact size would hold the edge during a drag.
        let panel = if dragging || in_step {
            panel.size_range(BROWSER_MIN_WIDTH..=max)
        } else {
            panel.exact_size(width)
        };
        let shown = panel
            .show(ui, |ui| {
                egui::ScrollArea::vertical()
                    .auto_shrink([false, true])
                    .show(ui, |ui| browser::ui(ui, &mut self.ws, cx));
            })
            .response
            .rect
            .width();
        // Only a drag of the edge changes the width shown, and a window too
        // narrow for the stored width does not overwrite it.
        if dragging && (shown - width).abs() > 0.25 {
            self.ws.prefs.browser_width = shown;
            self.browser_resized = true;
        }
        if !dragging && self.browser_resized {
            self.browser_resized = false;
            self.save_prefs();
        }
    }

    /// Ends held contour detection (INP-018) once its key is up. It runs
    /// every frame, so a key released while no plan view is shown does not
    /// keep detection on.
    fn release_held_detection(&mut self, ctx: &egui::Context) {
        let hold_keys = self.ws.keymap.effective_bindings(view_keys::HOLD_CONTOUR_DETECTION);
        if self.ws.tool.detection.held && !hold_keys.iter().any(|b| ctx.input(|i| i.key_down(b.key))) {
            self.ws.tool.detection.held = false;
        }
    }

    fn handle_requests(&mut self, ctx: &egui::Context) {
        for request in std::mem::take(&mut self.ws.requests) {
            match request {
                Request::Invoke(id, target, origin) => self.invoke(ctx, id, target, origin),
                Request::OpenPane(pane) => self.open_pane(pane),
                Request::ZoomTo(ids) if ids.is_empty() => self.zoom_pane(self.ws.active_pane, None),
                Request::ZoomTo(ids) => self.zoom_pane(self.ws.active_pane, Some(ids)),
                Request::Settings => self.dialogs.settings = true,
                Request::SavePreferences => self.save_prefs(),
            }
        }
    }
}

struct Behavior<'a> {
    ws: &'a mut Workspace,
    /// The state of the frame the tab row's toggle shows (UI-011).
    cx: &'a CommandCtx,
    /// The rectangle of all views, to find the tab bar in its top right
    /// corner.
    views: egui::Rect,
    render_state: Option<&'a egui_wgpu::RenderState>,
    closed: Vec<Pane>,
    /// The command of the tab row's toggle, when clicked.
    invoked: Option<CommandId>,
}

impl egui_tiles::Behavior<Pane> for Behavior<'_> {
    fn pane_ui(&mut self, ui: &mut Ui, _tile_id: TileId, pane: &mut Pane) -> UiResponse {
        match *pane {
            Pane::Plan(storey) => plan::ui(ui, self.ws, storey),
            Pane::View3d(view) => view3d::ui(ui, self.ws, view, self.render_state),
        }
        UiResponse::None
    }

    fn tab_title_for_pane(&mut self, pane: &Pane) -> WidgetText {
        let project = &self.ws.doc.project;
        match pane {
            Pane::Plan(storey) => project
                .storeys
                .get(*storey)
                .map_or_else(
                    || tr!("tab-plan-missing"),
                    |s| tr!("tab-plan", storey = s.name.as_str()),
                )
                .into(),
            Pane::View3d(view) => project
                .view(*view)
                .map_or_else(|| tr!("tab-3d-missing"), |v| v.name.clone())
                .into(),
        }
    }

    fn on_tab_button(&mut self, tiles: &mut Tiles<Pane>, tile_id: TileId, response: egui::Response) -> egui::Response {
        if (response.clicked() || response.drag_started())
            && let Some(Tile::Pane(pane)) = tiles.get(tile_id)
        {
            self.ws.active_pane = Some(*pane);
            if let Pane::Plan(storey) = pane {
                self.ws.active_storey = *storey;
            }
        }
        response
    }

    /// UI-004: the browser toggle at the right end of the tab bar in the top
    /// right corner of the views, so there is one even with split views.
    fn top_bar_right_ui(
        &mut self,
        _tiles: &Tiles<Pane>,
        ui: &mut Ui,
        _tile_id: TileId,
        _tabs: &egui_tiles::Tabs,
        _scroll_offset: &mut f32,
    ) {
        if tab_bar::is_top_right(ui.max_rect(), self.views)
            && let spec = Registry::get().command(view::TOGGLE_BROWSER)
            && tab_bar::icon_button(ui, self.cx, spec)
        {
            self.invoked = Some(spec.id);
        }
    }

    fn is_tab_closable(&self, _tiles: &Tiles<Pane>, _tile_id: TileId) -> bool {
        true
    }

    fn on_tab_close(&mut self, tiles: &mut Tiles<Pane>, tile_id: TileId) -> bool {
        if let Some(Tile::Pane(pane)) = tiles.get(tile_id) {
            self.closed.push(*pane);
        }
        true
    }

    fn retain_pane(&mut self, pane: &Pane) -> bool {
        let project = &self.ws.doc.project;
        match pane {
            Pane::Plan(storey) => project.storeys.get(*storey).is_some(),
            Pane::View3d(view) => project.view(*view).is_some(),
        }
    }

    fn simplification_options(&self) -> SimplificationOptions {
        SimplificationOptions {
            all_panes_must_have_tabs: true,
            ..SimplificationOptions::default()
        }
    }
}

impl eframe::App for ArchiCraftApp {
    fn ui(&mut self, ui: &mut Ui, frame: &mut eframe::Frame) {
        #[cfg(feature = "perf")]
        self.ws.perf.begin_frame();
        i18n::install(Rc::clone(&self.localizer));
        let ctx = ui.ctx().clone();
        #[cfg(target_os = "android")]
        self.poll_android_files(&ctx);
        // Primary+= and Primary+- zoom the active view (UI-001), not the UI
        // scale, which stays with the operating system's display scaling
        // (NFR-PORT-005).
        if ctx.options(|o| o.zoom_with_keyboard) {
            ctx.options_mut(|o| o.zoom_with_keyboard = false);
        }
        icons::install_loader(&ctx);
        #[cfg(feature = "perf")]
        self.drive_script(&ctx);
        for state in self.released.drain(..) {
            state.release(frame.wgpu_render_state());
        }
        self.handle_close_request(&ctx);
        self.update_title_and_theme(&ctx);
        if self.prompt.is_none() {
            self.shortcuts(&ctx);
        }
        self.release_held_detection(&ctx);
        self.ws.prune_selection();

        let mut invoked: Vec<(CommandId, Origin)> = Vec::new();
        let mut recent: Option<PathBuf> = None;
        let cx = self.command_ctx(&ctx);
        egui::Panel::top("menu").show(ui, |ui| {
            let (id, r) = shell::menu_bar(ui, &self.ws, &cx);
            invoked.extend(id.map(|id| (id, Origin::Menu)));
            recent = r;
        });
        egui::Panel::top("toolbar").show(ui, |ui| {
            let id = shell::toolbar(ui, &cx);
            invoked.extend(id.map(|id| (id, Origin::Toolbar)));
        });
        egui::Panel::top("properties").show(ui, |ui| properties::strip(ui, &mut self.ws, &cx));
        let problem_count = self.ws.doc.geometry().problems.len() + self.load_problems.len();
        egui::Panel::bottom("status").show(ui, |ui| {
            let id = shell::status_bar(ui, &self.ws, &cx, problem_count);
            invoked.extend(id.map(|id| (id, Origin::Toolbar)));
        });
        // UI-001: the view-control bar of the active view, above the status
        // line.
        if let Some(provider) = view_bar::provider(&self.ws, &cx, ctx.zoom_factor()) {
            let action = egui::Panel::bottom("view_bar")
                .show(ui, |ui| view_bar::view_bar(ui, &cx, provider.as_ref()))
                .inner;
            match action {
                Some(view_bar::BarAction::Command(id)) => invoked.push((id, Origin::Toolbar)),
                // VIEW-013: the scale of the active plan only, not of the
                // other plans.
                Some(view_bar::BarAction::Scale(scale)) => {
                    if let Some(Pane::Plan(storey)) = self.ws.active_pane
                        && let Some(state) = self.ws.plan_views.get_mut(&storey)
                    {
                        state.scale = scale;
                    }
                }
                Some(view_bar::BarAction::Zoom(percent)) => self.set_zoom_percent(&ctx, percent),
                Some(view_bar::BarAction::Rejected(reason)) => self.ws.error(reason),
                None => {}
            }
        }
        if self.dialogs.problems {
            egui::Panel::bottom("problems").resizable(true).show(ui, |ui| {
                dialogs::problems_panel(ui, &mut self.ws, &self.load_problems);
            });
        }
        // UI-015: the toolbox's columns persist in the preferences.
        let mut columns = self.ws.prefs.toolbox_columns;
        let id = shell::toolbox(ui, &cx, &mut columns);
        invoked.extend(id.map(|id| (id, Origin::Toolbar)));
        if columns != self.ws.prefs.toolbox_columns {
            self.ws.prefs.toolbox_columns = columns;
            self.save_prefs();
        }
        if self.ws.prefs.browser_shown {
            self.browser_panel(ui, &cx);
        }
        egui::CentralPanel::default().frame(egui::Frame::NONE).show(ui, |ui| {
            if self.tree.root.is_none() {
                ui.centered_and_justified(|ui| {
                    ui.label(RichText::new(tr!("tab-none")).weak());
                });
                return;
            }
            let mut behavior = Behavior {
                ws: &mut self.ws,
                cx: &cx,
                views: ui.max_rect(),
                render_state: frame.wgpu_render_state(),
                closed: Vec::new(),
                invoked: None,
            };
            self.tree.ui(&mut behavior, ui);
            invoked.extend(behavior.invoked.map(|id| (id, Origin::Toolbar)));
            let closed = std::mem::take(&mut behavior.closed);
            // A view the project no longer has, deleted or its saving
            // undone (VIEW-003), lost its tab above (`retain_pane`) and
            // goes like a closed one.
            let project = &self.ws.doc.project;
            let gone = self
                .ws
                .views_3d
                .keys()
                .filter(|view| project.view(**view).is_none())
                .map(|view| Pane::View3d(*view));
            let closed: Vec<Pane> = closed.into_iter().chain(gone).collect();
            for pane in closed {
                if let Pane::View3d(view) = pane {
                    if self.ws.hover_3d.is_some_and(|(v, _)| v == view) {
                        self.ws.hover_3d = None;
                    }
                    if let Some(state) = self.ws.views_3d.remove(&view) {
                        state.release(frame.wgpu_render_state());
                    }
                }
            }
            if let Some(Pane::View3d(view)) = self.ws.active_pane
                && self.ws.doc.project.view(view).is_none()
            {
                self.ws.active_pane = self.shown_pane();
                if let Some(Pane::Plan(storey)) = self.ws.active_pane {
                    self.ws.active_storey = storey;
                }
            }
        });
        // Local commands that no plan view ran this frame are dropped
        // (HW-003); the ones invoked below wait for the next frame's views.
        self.ws.view_commands.clear();

        #[cfg(feature = "perf")]
        crate::perf::window(&ctx, &self.ws.perf);
        // The commands the panels invoked run before the dialogs, so a dialog
        // one of them opens shows in this frame.
        self.handle_requests(&ctx);
        if let Some(prefs) = self.dialogs.show(&ctx, &mut self.ws, &cx) {
            self.ws.prefs = prefs;
            self.save_prefs();
        }
        self.handle_requests(&ctx);
        self.startup_windows(&ctx);
        self.prompts(&ctx);
        for (id, origin) in invoked {
            let target = Target::active(&self.ws);
            self.invoke(&ctx, id, target, origin);
        }
        if let Some(path) = recent {
            self.guard(&ctx, Then::Open(Some(path)));
        }
        self.autosave(&ctx);
        #[cfg(feature = "perf")]
        {
            self.settle_edit();
            let interval = ctx.input(|i| i.unstable_dt);
            self.ws.perf.end_frame(Duration::from_secs_f32(interval.max(0.0)));
        }
    }

    fn on_exit(&mut self) {
        self.autosaver.shutdown();
        self.save_prefs();
        if let Some(session) = self.session.take() {
            session.end();
        }
        #[cfg(feature = "perf")]
        match self.ws.perf.write_results(self.dirs.root()) {
            Ok(path) => tracing::info!(path = %path.display(), "{}", self.ws.perf.summary()),
            Err(e) => tracing::warn!("performance results not written: {e}"),
        }
    }
}
