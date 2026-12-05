//! File and folder pickers.
//!
//! On the desktop platforms a pick runs the system's own dialog through `rfd`, which blocks until it closes. Android
//! has no dialog `rfd` can use, and its own picker hands out content URIs rather than paths, so there the app draws a
//! [`Browser`] of its own over shared storage, which needs the "All files access" permission. The browser stays open
//! across frames, so the app asks for a pick with a purpose and handles the result whenever it arrives.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use eframe::egui::{self, RichText};

use crate::theme;

/// What a pick chooses.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    File,
    Files,
    Folder,
}

/// One file or folder pick.
pub struct Request {
    kind: Kind,
    /// Heading for the in-app browser. The system dialogs keep their own.
    title: &'static str,
    /// A name for the file types, and their extensions (lowercase, without dots).
    filter: Option<(&'static str, Vec<String>)>,
    /// Folder to start in.
    start: Option<PathBuf>,
}

impl Request {
    pub fn new(kind: Kind, title: &'static str) -> Self {
        Self { kind, title, filter: None, start: None }
    }

    pub fn filter(mut self, name: &'static str, extensions: &[&str]) -> Self {
        self.filter = Some((name, extensions.iter().map(|e| e.to_ascii_lowercase()).collect()));
        self
    }

    pub fn start(mut self, dir: Option<&Path>) -> Self {
        self.start = dir.map(Path::to_path_buf);
        self
    }

    fn accepts(&self, path: &Path) -> bool {
        let Some((_, exts)) = &self.filter else { return true };
        path.extension().and_then(|e| e.to_str()).is_some_and(|e| exts.iter().any(|x| x.eq_ignore_ascii_case(e)))
    }
}

/// Runs the system dialog for `req` and returns what was picked, or `None` if it was cancelled.
#[cfg(not(target_os = "android"))]
pub fn run_system_dialog(req: Request) -> Option<Vec<PathBuf>> {
    let mut d = rfd::FileDialog::new();
    if let Some((name, exts)) = &req.filter {
        d = d.add_filter(*name, exts);
    }
    if let Some(dir) = &req.start {
        d = d.set_directory(dir);
    }
    match req.kind {
        Kind::File => d.pick_file().map(|p| vec![p]),
        Kind::Files => d.pick_files(),
        Kind::Folder => d.pick_folder().map(|p| vec![p]),
    }
}

/// The in-app file browser, open for one [`Request`] made for `purpose`.
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
pub struct Browser<P> {
    purpose: P,
    req: Request,
    dir: PathBuf,
    entries: Vec<Entry>,
    error: Option<String>,
    /// Files ticked so far, for [`Kind::Files`].
    selected: HashSet<PathBuf>,
    /// Whether the folder was listed with access to shared storage. Without it, files may be missing.
    listed_with_access: bool,
}

struct Entry {
    name: String,
    path: PathBuf,
    is_dir: bool,
    size: u64,
}

#[cfg_attr(not(target_os = "android"), allow(dead_code))]
impl<P: Copy> Browser<P> {
    pub fn new(purpose: P, req: Request) -> Self {
        let dir = req
            .start
            .clone()
            .filter(|d| d.is_dir())
            .or_else(|| roots().into_iter().map(|r| r.1).find(|d| d.is_dir()))
            .unwrap_or_else(|| PathBuf::from("/"));
        let mut b = Self {
            purpose,
            req,
            dir: PathBuf::new(),
            entries: Vec::new(),
            error: None,
            selected: HashSet::new(),
            listed_with_access: false,
        };
        b.open_dir(dir);
        b
    }

    pub fn purpose(&self) -> P {
        self.purpose
    }

    fn open_dir(&mut self, dir: PathBuf) {
        self.listed_with_access = storage::has_access();
        self.entries.clear();
        self.error = None;
        match std::fs::read_dir(&dir) {
            Ok(rd) => {
                for e in rd.flatten() {
                    let name = e.file_name().to_string_lossy().into_owned();
                    if name.starts_with('.') {
                        continue;
                    }
                    let path = e.path();
                    // Follows links, so a link to a folder opens like one.
                    let Ok(meta) = std::fs::metadata(&path) else { continue };
                    let is_dir = meta.is_dir();
                    if !is_dir && (self.req.kind == Kind::Folder || !self.req.accepts(&path)) {
                        continue;
                    }
                    self.entries.push(Entry { name, path, is_dir, size: meta.len() });
                }
                self.entries.sort_by(|a, b| {
                    b.is_dir.cmp(&a.is_dir).then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
                });
            }
            Err(e) => self.error = Some(e.to_string()),
        }
        self.dir = dir;
    }

    /// Draws the browser. Returns `Some` once it closes: the paths picked, or `None` if it was cancelled.
    pub fn show(&mut self, ctx: &egui::Context, frame: egui::Frame) -> Option<Option<Vec<PathBuf>>> {
        let p = theme::palette_for(theme::style(), ctx.theme() == egui::Theme::Dark);
        let screen = ctx.content_rect();
        let width = (screen.width() - 80.0).clamp(320.0, 900.0);
        // Leaves room for the title, the location row, the buttons and the frame's margins.
        let list_h = (screen.height() - 250.0).max(120.0);
        let has_access = storage::has_access();
        if has_access && !self.listed_with_access {
            // Access was just granted: list the folder again, now with everything in it.
            self.open_dir(self.dir.clone());
        }
        let mut result = None;
        let mut go_to = None;

        let modal = egui::Modal::new(egui::Id::new("file-browser")).frame(frame).show(ctx, |ui| {
            ui.set_width(width);
            ui.horizontal(|ui| {
                ui.label(RichText::new(self.req.title).font(theme::semibold(20.0)));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if theme::icon_button(ui, true, "✕", "Cancel").clicked() {
                        result = Some(None);
                    }
                });
            });

            if !has_access {
                ui.add_space(12.0);
                ui.label(
                    RichText::new(
                        "Cartwrite reads and writes your game files directly, so it needs Android's \"All files \
                         access\" permission. Turn it on for Cartwrite on the next screen, then come back here.",
                    )
                    .color(p.text_dim),
                );
                ui.add_space(14.0);
                ui.horizontal(|ui| {
                    if theme::primary_button(ui, true, "Allow access").clicked() {
                        storage::request_access();
                    }
                    if theme::ghost_button(ui, true, "Cancel").clicked() {
                        result = Some(None);
                    }
                });
                // Notice the permission as soon as the user returns from the settings screen.
                ui.ctx().request_repaint_after(std::time::Duration::from_millis(500));
                return;
            }

            // Storage locations, a button to go up, and the current folder.
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                let roots = roots();
                // The deepest location holding the current folder, so Downloads wins over Internal storage.
                let current = roots.iter().filter(|r| self.dir.starts_with(&r.1)).max_by_key(|r| r.1.as_os_str().len());
                let current = current.map(|r| r.1.clone());
                for (name, path) in roots {
                    let on = current.as_ref() == Some(&path);
                    if ui.add(egui::Button::selectable(on, name).min_size(egui::vec2(0.0, 34.0))).clicked() {
                        go_to = Some(path);
                    }
                }
                ui.add_space(8.0);
                let up = self.dir.parent().map(Path::to_path_buf);
                if theme::secondary_button(ui, up.is_some(), "⬆  Up").clicked() {
                    go_to = up;
                }
                ui.add(egui::Label::new(RichText::new(self.dir.display().to_string()).color(p.text_dim)).truncate());
            });
            ui.add_space(6.0);

            egui::Frame::new().fill(p.input).corner_radius(10).inner_margin(4).show(ui, |ui| {
                egui::ScrollArea::vertical()
                    .id_salt(&self.dir)
                    .max_height(list_h)
                    .min_scrolled_height(list_h)
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        if let Some(err) = &self.error {
                            ui.label(RichText::new(format!("Can't open this folder: {err}")).color(p.err));
                        } else if self.entries.is_empty() {
                            let what = match (&self.req.kind, &self.req.filter) {
                                (Kind::Folder, _) => "No folders here.".to_string(),
                                (_, Some((name, _))) => format!("No folders or {} here.", name.to_lowercase()),
                                _ => "This folder is empty.".to_string(),
                            };
                            ui.label(RichText::new(what).color(p.text_faint));
                        }
                        for e in &self.entries {
                            // Folders are named in bold with an arrow; files show their size, and ticked files
                            // are highlighted.
                            let ticked = self.selected.contains(&e.path);
                            let (name, detail) = if e.is_dir {
                                (RichText::new(&e.name).font(theme::semibold(15.0)), RichText::new("›").size(20.0))
                            } else {
                                (
                                    RichText::new(&e.name).size(15.0),
                                    RichText::new(cartwrite_core::util::format_size(e.size)).size(13.0),
                                )
                            };
                            let row = ui.add(
                                egui::Button::selectable(ticked, name)
                                    .right_text(detail.color(p.text_faint))
                                    .min_size(egui::vec2(ui.available_width(), 44.0)),
                            );
                            if row.clicked() {
                                if e.is_dir {
                                    go_to = Some(e.path.clone());
                                } else if self.req.kind == Kind::File {
                                    result = Some(Some(vec![e.path.clone()]));
                                } else if !self.selected.remove(&e.path) {
                                    self.selected.insert(e.path.clone());
                                }
                            }
                        }
                    });
            });

            ui.add_space(10.0);
            ui.horizontal(|ui| {
                match self.req.kind {
                    Kind::Folder => {
                        if theme::primary_button(ui, true, "Use this folder").clicked() {
                            result = Some(Some(vec![self.dir.clone()]));
                        }
                    }
                    Kind::Files => {
                        let n = self.selected.len();
                        let label = match n {
                            0 => "Add files".to_string(),
                            1 => "Add 1 file".to_string(),
                            n => format!("Add {n} files"),
                        };
                        if theme::primary_button(ui, n > 0, &label).clicked() {
                            let mut picked: Vec<PathBuf> = self.selected.drain().collect();
                            picked.sort();
                            result = Some(Some(picked));
                        }
                        // Ticks only cover the folder on screen, so offer the whole folder too.
                        if theme::secondary_button(ui, true, "Add this folder").clicked() {
                            result = Some(Some(vec![self.dir.clone()]));
                        }
                    }
                    Kind::File => {}
                }
                if theme::ghost_button(ui, true, "Cancel").clicked() {
                    result = Some(None);
                }
            });
        });

        if let Some(dir) = go_to {
            self.selected.clear();
            self.open_dir(dir);
        }
        if result.is_none() && modal.should_close() {
            result = Some(None);
        }
        result
    }
}

/// Places to start browsing from: internal storage and any SD cards or USB drives.
fn roots() -> Vec<(String, PathBuf)> {
    #[cfg(target_os = "android")]
    {
        let internal = PathBuf::from("/storage/emulated/0");
        let mut out = vec![("Internal storage".to_string(), internal.clone()), ("Downloads".into(), internal.join("Download"))];
        // Removable storage is mounted as /storage/<volume id>.
        if let Ok(rd) = std::fs::read_dir("/storage") {
            let mut volumes: Vec<PathBuf> = rd
                .flatten()
                .map(|e| e.path())
                .filter(|p| !matches!(p.file_name().and_then(|n| n.to_str()), Some("emulated" | "self")))
                .filter(|p| p.is_dir())
                .collect();
            volumes.sort();
            for v in volumes {
                let name = format!("SD card ({})", v.file_name().unwrap_or_default().to_string_lossy());
                out.push((name, v));
            }
        }
        out
    }
    #[cfg(not(target_os = "android"))]
    {
        let mut out = Vec::new();
        if let Some(home) = dirs_home() {
            out.push(("Home".to_string(), home));
        }
        out
    }
}

#[cfg(not(target_os = "android"))]
fn dirs_home() -> Option<PathBuf> {
    std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" }).map(PathBuf::from)
}

/// Android's "All files access" permission, which lets the app use ordinary paths in shared storage.
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
pub mod storage {
    /// Whether the app may read and write shared storage.
    #[cfg(not(target_os = "android"))]
    pub fn has_access() -> bool {
        true
    }

    #[cfg(not(target_os = "android"))]
    pub fn request_access() {}

    #[cfg(target_os = "android")]
    pub fn has_access() -> bool {
        jni_call(|env, _| {
            env.call_static_method(
                jni::jni_str!("android/os/Environment"),
                jni::jni_str!("isExternalStorageManager"),
                jni::jni_sig!("()Z"),
                &[],
            )?
            .z()
        })
        .unwrap_or(false)
    }

    /// Opens the system screen where the user grants the permission to this app.
    #[cfg(target_os = "android")]
    pub fn request_access() {
        if !open_settings("android.settings.MANAGE_APP_ALL_FILES_ACCESS_PERMISSION", true) {
            // Some devices lack the per-app screen; fall back to the list of all apps.
            open_settings("android.settings.MANAGE_ALL_FILES_ACCESS_PERMISSION", false);
        }
    }

    /// Starts the settings screen for `action`, for this app's package if `for_app`. Returns whether it started.
    #[cfg(target_os = "android")]
    fn open_settings(action: &str, for_app: bool) -> bool {
        // The context is the application, not an activity, so the screen needs a task of its own.
        const FLAG_ACTIVITY_NEW_TASK: i32 = 0x1000_0000;
        jni_call(|env, context| {
            let action = env.new_string(action)?;
            let intent = env.new_object(
                jni::jni_str!("android/content/Intent"),
                jni::jni_sig!("(Ljava/lang/String;)V"),
                &[jni::JValue::Object(&action)],
            )?;
            env.call_method(
                &intent,
                jni::jni_str!("addFlags"),
                jni::jni_sig!("(I)Landroid/content/Intent;"),
                &[jni::JValue::Int(FLAG_ACTIVITY_NEW_TASK)],
            )?;
            if for_app {
                let pkg = env
                    .call_method(context, jni::jni_str!("getPackageName"), jni::jni_sig!("()Ljava/lang/String;"), &[])?
                    .l()?;
                let prefix = env.new_string("package:")?;
                let uri_text = env
                    .call_method(
                        &prefix,
                        jni::jni_str!("concat"),
                        jni::jni_sig!("(Ljava/lang/String;)Ljava/lang/String;"),
                        &[jni::JValue::Object(&pkg)],
                    )?
                    .l()?;
                let uri = env
                    .call_static_method(
                        jni::jni_str!("android/net/Uri"),
                        jni::jni_str!("parse"),
                        jni::jni_sig!("(Ljava/lang/String;)Landroid/net/Uri;"),
                        &[jni::JValue::Object(&uri_text)],
                    )?
                    .l()?;
                env.call_method(
                    &intent,
                    jni::jni_str!("setData"),
                    jni::jni_sig!("(Landroid/net/Uri;)Landroid/content/Intent;"),
                    &[jni::JValue::Object(&uri)],
                )?;
            }
            env.call_method(
                context,
                jni::jni_str!("startActivity"),
                jni::jni_sig!("(Landroid/content/Intent;)V"),
                &[jni::JValue::Object(&intent)],
            )?;
            Ok(())
        })
        .is_some()
    }

    /// Runs `f` with a JNI environment and the app's context. Returns `None`, and logs why, if it fails.
    #[cfg(target_os = "android")]
    fn jni_call<T>(
        f: impl FnOnce(&mut jni::Env, &jni::objects::JObject) -> jni::errors::Result<T>,
    ) -> Option<T> {
        let ctx = ndk_context::android_context();
        // SAFETY: android-activity sets the context up with the process's JavaVM and the app's context before
        // android_main runs, and both stay valid while the app runs.
        let vm = unsafe { jni::JavaVM::from_raw(ctx.vm().cast()) };
        let context = ctx.context() as jni::sys::jobject;
        vm.attach_current_thread(|env| -> jni::errors::Result<T> {
            // SAFETY: the context reference is a global one that outlives this call; a cast doesn't delete it.
            let context = unsafe { env.as_cast_raw::<jni::objects::JObject>(&context)? };
            f(env, &context)
        })
        .map_err(|e| log::warn!("JNI call failed: {e}"))
        .ok()
    }
}
