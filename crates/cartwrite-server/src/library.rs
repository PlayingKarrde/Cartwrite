//! The library index: every game in the library folder and the files it's stored in.

use std::path::{Path, PathBuf};

use cartwrite_core::plan::{group, Game};
use cartwrite_core::scan::Title;
use serde::Serialize;

use crate::fsutil::{is_hidden, now_secs, walk};
use crate::state::{lock, App};

#[derive(Default)]
pub struct Library {
    /// Goes up every time the index changes, so the web UI knows to fetch it again.
    pub rev: u64,
    /// Set when the library must be read again (at start, after a job, when asked).
    pub dirty: bool,
    pub scanning: bool,
    pub scanned_at: u64,
    pub titles: Vec<Title>,
    pub games: Vec<Game>,
    pub errors: Vec<(PathBuf, String)>,
}

impl Library {
    pub fn game(&self, application_id: u64) -> Option<&Game> {
        self.games.iter().find(|g| g.application_id == application_id)
    }
}

/// Files a game's titles (newest and superseded) are stored in.
pub fn game_files(g: &Game) -> Vec<PathBuf> {
    let mut files: Vec<PathBuf> = Vec::new();
    for t in g.titles.iter().chain(&g.superseded) {
        if !files.contains(&t.source) {
            files.push(t.source.as_ref().clone());
        }
    }
    files
}

/// Reads the library folder again (unchanged files come from the cache).
pub fn rescan(app: &App) {
    let Some(keys) = app.keys() else { return };
    {
        let mut lib = lock(&app.library);
        lib.dirty = false;
        lib.scanning = true;
        lib.rev += 1;
    }
    let root = app.paths.library.clone();
    let files = walk(&root, &is_hidden);
    let mut titles = Vec::new();
    let mut errors = Vec::new();
    for f in &files {
        match app.cache.scan(f, &keys) {
            Ok(t) => titles.extend(t),
            Err(e) => errors.push((f.clone(), e)),
        }
    }
    app.cache.prune();
    let games = group(titles.clone());
    let mut lib = lock(&app.library);
    lib.titles = titles;
    lib.games = games;
    lib.errors = errors;
    lib.scanning = false;
    lib.scanned_at = now_secs();
    lib.rev += 1;
}

// ------------------------------------------------------------------------------------------ JSON views

#[derive(Serialize)]
pub struct TitleView {
    pub kind: &'static str,
    pub title_id: String,
    pub version: u32,
    pub version_label: String,
    pub size: u64,
    pub file: String,
    /// In a NUP, so it can't go into an XCI or NSPs.
    pub from_nup: bool,
}

impl TitleView {
    pub fn new(t: &Title, root: &Path) -> Self {
        Self {
            kind: t.kind.label(),
            title_id: format!("{:016X}", t.title_id),
            version: t.version,
            version_label: t.version_label(),
            size: t.size(false),
            file: rel(&t.source, root),
            from_nup: t.from_nup(),
        }
    }
}

#[derive(Serialize)]
pub struct GameView {
    pub id: String,
    pub name: String,
    pub publisher: String,
    pub display_version: Option<String>,
    pub has_icon: bool,
    pub titles: Vec<TitleView>,
    pub superseded: Vec<TitleView>,
    pub files: Vec<String>,
    pub size: u64,
    pub warnings: Vec<String>,
}

impl GameView {
    pub fn new(g: &Game, root: &Path) -> Self {
        Self {
            id: format!("{:016X}", g.application_id),
            name: g.name.clone(),
            publisher: g.publisher.clone(),
            display_version: g.display_version.clone(),
            has_icon: g.icon.is_some(),
            titles: g.titles.iter().map(|t| TitleView::new(t, root)).collect(),
            superseded: g.superseded.iter().map(|t| TitleView::new(t, root)).collect(),
            files: game_files(g).iter().map(|f| rel(f, root)).collect(),
            size: g.titles.iter().map(|t| t.size(false)).sum(),
            warnings: g.warnings(),
        }
    }
}

/// `p` relative to `root` when it's inside it.
pub fn rel(p: &Path, root: &Path) -> String {
    p.strip_prefix(root).unwrap_or(p).display().to_string()
}
