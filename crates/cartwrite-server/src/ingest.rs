//! Watches the ingest folder: waits for files to finish copying, reads them, and works out what each
//! game in them would change in the library.

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use cartwrite_core::plan::{group, key, Game, Selection, TitleKey};
use cartwrite_core::scan::{Title, TitleKind};
use serde::Serialize;

use crate::fsutil::{is_hidden, move_aside, remove_empty_parents, walk};
use crate::jobs::JobKind;
use crate::library::rel;
use crate::settings::{IngestDone, LibraryFormat, FAILED_DIR, PROCESSED_DIR};
use crate::state::{lock, App};

#[derive(Default)]
pub struct Ingest {
    pub files: BTreeMap<PathBuf, IngestFile>,
    pub proposals: Vec<Proposal>,
    /// Games the user said to leave alone, with the files they were offered from. The game comes back
    /// when those files change.
    pub dismissed: BTreeMap<u64, Vec<PathBuf>>,
    /// Games whose last update job failed, with the files it was tried with (and their size and
    /// modified time) and the error. Not retried on their own until those files change.
    pub failed: BTreeMap<u64, (Vec<Fingerprint>, String)>,
}

/// A file's path, size and modified time: when any of them changes, the file is treated as new.
pub type Fingerprint = (PathBuf, u64, Option<SystemTime>);

pub struct IngestFile {
    pub size: u64,
    pub mtime: Option<SystemTime>,
    /// When size and mtime were last seen to change.
    pub since: Instant,
    /// When the file first turned up.
    pub first_seen: Instant,
    /// How often its size or modified time has been seen to change, and what changed last time.
    pub changes: u32,
    pub last_change: &'static str,
    /// When reading it last failed, so an unreadable file is tried again now and then.
    pub failed_at: Option<Instant>,
    pub state: FileState,
}

pub enum FileState {
    /// Still changing, or not read yet.
    Pending,
    Scanned(Vec<Title>),
    Error(String),
}

impl Ingest {
    /// Forgets what files held, so they're read again (after the keys change).
    pub fn forget_scans(&mut self) {
        for f in self.files.values_mut() {
            f.state = FileState::Pending;
        }
    }

    fn titles_for(&self, application_id: u64) -> Vec<Title> {
        self.files
            .values()
            .filter_map(|f| match &f.state {
                FileState::Scanned(t) => Some(t),
                _ => None,
            })
            .flatten()
            .filter(|t| t.application_id == application_id)
            .cloned()
            .collect()
    }

    /// The current size and modified time of `files`.
    pub fn fingerprint(&self, files: &[PathBuf]) -> Vec<Fingerprint> {
        let mut fp: Vec<Fingerprint> = files
            .iter()
            .map(|p| match self.files.get(p) {
                Some(f) => (p.clone(), f.size, f.mtime),
                None => (p.clone(), 0, None),
            })
            .collect();
        fp.sort();
        fp
    }

    /// Every title read from the ingest folder.
    pub fn all_titles(&self) -> Vec<Title> {
        self.files
            .values()
            .filter_map(|f| match &f.state {
                FileState::Scanned(t) => Some(t.clone()),
                _ => None,
            })
            .flatten()
            .collect()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ProposalKind {
    /// A game that isn't in the library yet.
    New,
    /// A newer update or DLC for a game in the library.
    Update,
    /// Nothing the library doesn't already have.
    AlreadyHave,
    /// Only versions older than the library's (or ones turned off for the game): left alone until the
    /// user says whether to add them next to the newest, use them instead, or clear them away.
    Older,
    /// An update or DLC for a game whose base game isn't in the library (yet).
    NeedsBase,
    /// Can't be stored in the library format from these files (see the note), for example an update for a
    /// game that's only in a NUP.
    Blocked,
}

#[derive(Clone, Serialize)]
pub struct Proposal {
    #[serde(serialize_with = "hex_id")]
    pub application_id: u64,
    pub name: String,
    pub kind: ProposalKind,
    pub changes: Vec<String>,
    /// Why it can't be applied, for `Blocked`.
    pub note: Option<String>,
    #[serde(skip)]
    pub files: Vec<PathBuf>,
    #[serde(rename = "files")]
    pub file_names: Vec<String>,
    pub dismissed: bool,
    /// The error of the last attempt, when it failed and the files haven't changed since.
    pub failed: Option<String>,
    /// The job applying it, while there is one.
    pub job: Option<u64>,
    /// Older versions it offers, and the newest versions "use instead" turns off.
    #[serde(skip)]
    pub older: Vec<TitleKey>,
    #[serde(skip)]
    pub replaces: Vec<TitleKey>,
}

fn hex_id<S: serde::Serializer>(id: &u64, s: S) -> Result<S::Ok, S::Error> {
    s.serialize_str(&format!("{id:016X}"))
}

/// What the library would look like for one game with the ingest folder's content added.
pub struct Assessment {
    /// The game with the newest of everything, from the library and the ingest folder.
    pub game: Game,
    pub kind: ProposalKind,
    pub changes: Vec<String>,
    pub note: Option<String>,
    /// Ingest files that hold this game's titles.
    pub ingest_files: Vec<PathBuf>,
    /// Older versions in the ingest folder that the library doesn't hold and that aren't chosen.
    pub older: Vec<TitleKey>,
    /// The newest version of each title in `older`, which "use instead" turns off.
    pub replaces: Vec<TitleKey>,
}

pub fn assess(
    lib_game: Option<&Game>,
    ingest_titles: Vec<Title>,
    format: LibraryFormat,
    selection: &Selection,
) -> Option<Assessment> {
    let application_id = ingest_titles.first().or(lib_game.and_then(|g| g.titles.first()))?.application_id;
    let mut ingest_files: Vec<PathBuf> = Vec::new();
    for t in &ingest_titles {
        if !ingest_files.contains(&t.source) {
            ingest_files.push(t.source.as_ref().clone());
        }
    }
    let in_lib: HashSet<TitleKey> =
        lib_game.map(|g| g.titles.iter().chain(&g.superseded).map(key).collect()).unwrap_or_default();
    let mut all: Vec<Title> = lib_game.map(|g| g.titles.iter().chain(&g.superseded).cloned().collect()).unwrap_or_default();
    all.extend(ingest_titles.iter().cloned());
    let game = group(all).into_iter().find(|g| g.application_id == application_id)?;
    let chosen: HashSet<TitleKey> = selection.chosen(&game).iter().map(|t| key(t)).collect();
    // Newest version of each title the library holds, to compare with.
    let lib_newest = |t: &Title| lib_game.and_then(|g| g.titles.iter().find(|o| o.title_id == t.title_id));
    let what = |t: &Title| match t.kind {
        TitleKind::Base => format!("Base game {}", t.version_label()),
        TitleKind::Update => format!("Update {}", t.version_label()),
        k => format!("{} {:016X} {}", k.label(), t.title_id, t.version_label()),
    };

    // Each version in the ingest folder once, in the game's order.
    let mut seen = HashSet::new();
    let ingest: Vec<&Title> = game
        .titles
        .iter()
        .chain(&game.superseded)
        .filter(|t| ingest_files.contains(&t.source) && seen.insert(key(t)))
        .collect();
    let mut changes = Vec::new();
    let (mut adds, mut older) = (0, Vec::new());
    for t in &ingest {
        let k = key(t);
        let newest = game.titles.iter().find(|o| o.title_id == t.title_id).expect("grouped");
        if in_lib.contains(&k) {
            changes.push(format!("{} is already in the library", what(t)));
        } else if chosen.contains(&k) {
            adds += 1;
            changes.push(match lib_newest(t) {
                Some(o) if o.version < t.version => format!("{} → {}", what(o), t.version_label()),
                Some(o) => format!("{} (new, kept with {})", what(t), o.version_label()),
                None if t.kind == TitleKind::Base => what(t),
                None => format!("{} (new)", what(t)),
            });
        } else if key(newest) == k {
            older.push(k);
            changes.push(format!("{} (you turned this version off for this game)", what(t)));
        } else {
            older.push(k);
            changes.push(format!("{} (older than the {} in the library)", what(t), newest.version_label()));
        }
    }
    let note = nup_problem(&game, format);
    let kind = if adds == 0 && older.is_empty() {
        ProposalKind::AlreadyHave
    } else if game.base().is_none() {
        ProposalKind::NeedsBase
    } else if note.is_some() {
        ProposalKind::Blocked
    } else if adds == 0 {
        ProposalKind::Older
    } else if !lib_game.is_some_and(|g| g.base().is_some()) {
        ProposalKind::New
    } else {
        ProposalKind::Update
    };
    // What "Use instead" turns off: the newest version of each title an older one is offered for.
    let replaces: Vec<TitleKey> = older
        .iter()
        .filter_map(|(id, _)| game.titles.iter().find(|t| t.title_id == *id).map(key))
        .filter(|k| !older.contains(k))
        .collect();
    Some(Assessment { game, kind, changes, note, ingest_files, older, replaces })
}

/// Why `game` can't be written in `format`, when its titles come from a NUP. A NUP holds the game's
/// decrypted files rather than its NCAs, so it can't become an XCI or NSPs, and an update from an NSP or
/// XCI can't be applied to the game in it (an update patches the NCAs). DLC can be added to it.
pub fn nup_problem(game: &Game, format: LibraryFormat) -> Option<String> {
    let base = game.base()?;
    let update = game.titles.iter().find(|t| t.kind == TitleKind::Update);
    match format {
        LibraryFormat::Nup if base.from_nup() && update.is_some_and(|u| !u.from_nup()) => Some(
            "This game is only in a NUP, and an update can't be applied to a game in a NUP. Put the base game's \
             NSP or XCI in the ingest folder too, and the NUP is made again from it."
                .into(),
        ),
        LibraryFormat::Xci | LibraryFormat::NspFolder if game.titles.iter().any(|t| t.from_nup()) => Some(
            "Part of this game is only in a NUP, which can't be turned back into an XCI or NSPs. Put the \
             game's NSP or XCI in the ingest folder."
                .into(),
        ),
        _ => None,
    }
}

/// Checks the ingest folder once: notes new and changed files, reads the ones that have settled, and
/// works out (and, with auto-apply on, queues) what to do with them.
pub fn poll(app: &App) {
    let settings = app.settings();
    let root = app.paths.ingest.clone();
    let skip = |p: &Path| {
        is_hidden(p) || p.parent() == Some(root.as_path()) && p.file_name().is_some_and(|n| n == PROCESSED_DIR || n == FAILED_DIR)
    };
    let found = walk(&root, &skip);

    // 1. Note what's there and what changed.
    let now = Instant::now();
    let stable_after = Duration::from_secs(settings.stable_secs);
    let mut to_scan = Vec::new();
    {
        let mut ing = lock(&app.ingest);
        ing.files.retain(|p, _| found.contains(p));
        for p in &found {
            let Ok(md) = std::fs::metadata(p) else { continue };
            let (size, mtime) = (md.len(), md.modified().ok());
            let f = match ing.files.entry(p.clone()) {
                std::collections::btree_map::Entry::Occupied(e) => e.into_mut(),
                std::collections::btree_map::Entry::Vacant(e) => {
                    app.info(format!("New in the ingest folder: {}. Waiting until it stops changing.", rel(p, &root)));
                    e.insert(IngestFile {
                        size,
                        mtime,
                        since: now,
                        first_seen: now,
                        changes: 0,
                        last_change: "",
                        failed_at: None,
                        state: FileState::Pending,
                    })
                }
            };
            if f.size != size || f.mtime != mtime {
                f.last_change = if f.size != size { "size" } else { "modified time" };
                f.changes += 1;
                (f.size, f.mtime, f.since, f.failed_at, f.state) = (size, mtime, now, None, FileState::Pending);
            }
            let settled = now.duration_since(f.since) >= stable_after;
            // An unreadable file is tried again every few minutes, in case it was read too early.
            let retry = matches!(f.state, FileState::Error(_)) && f.failed_at.is_none_or(|t| now.duration_since(t) >= RETRY_AFTER);
            if settled && (matches!(f.state, FileState::Pending) || retry) {
                to_scan.push((p.clone(), size, mtime));
            }
        }
        let files: HashSet<&PathBuf> = ing.files.keys().collect();
        let failed_gone: Vec<u64> =
            ing.failed.iter().filter(|(_, (fp, _))| !fp.iter().all(|f| files.contains(&f.0))).map(|(id, _)| *id).collect();
        let dismissed_gone: Vec<u64> =
            ing.dismissed.iter().filter(|(_, fs)| !fs.iter().all(|f| files.contains(f))).map(|(id, _)| *id).collect();
        for id in dismissed_gone {
            ing.dismissed.remove(&id);
        }
        for id in failed_gone {
            ing.failed.remove(&id);
        }
    }

    // 2. Read the files that have settled.
    let Some(keys) = app.keys() else { return };
    for (p, size, mtime) in to_scan {
        let result = app.cache.scan(&p, &keys);
        let mut ing = lock(&app.ingest);
        if let Some(f) = ing.files.get_mut(&p).filter(|f| f.size == size && f.mtime == mtime) {
            match result {
                Ok(t) => {
                    app.info(format!("Found {} in the ingest folder", rel(&p, &root)));
                    f.state = FileState::Scanned(t);
                }
                Err(e) => {
                    if !matches!(&f.state, FileState::Error(old) if *old == e) {
                        app.warn(format!("Couldn't read {}: {e}", rel(&p, &root)));
                    }
                    f.failed_at = Some(Instant::now());
                    f.state = FileState::Error(e);
                }
            }
        }
    }

    // 3. Work out what each game would change. Not while the library is being read, or every game
    // would look new.
    let proposals = {
        let lib = lock(&app.library);
        if lib.scanning || lib.dirty || lib.scanned_at == 0 {
            return;
        }
        let ing = lock(&app.ingest);
        let apps: Vec<u64> = {
            let mut ids: Vec<u64> = ing.all_titles().iter().map(|t| t.application_id).collect();
            ids.sort();
            ids.dedup();
            ids
        };
        let busy = app.jobs.busy_apps();
        apps.into_iter()
            .filter_map(|id| {
                let a = assess(lib.game(id), ing.titles_for(id), settings.library_format, &app.selection(id))?;
                let dismissed = ing.dismissed.get(&id).is_some_and(|fs| *fs == a.ingest_files);
                let failed = ing
                    .failed
                    .get(&id)
                    .filter(|(fp, _)| *fp == ing.fingerprint(&a.ingest_files))
                    .map(|(_, e)| e.clone());
                Some(Proposal {
                    application_id: id,
                    name: a.game.name.clone(),
                    kind: a.kind,
                    changes: a.changes,
                    note: a.note,
                    file_names: a.ingest_files.iter().map(|f| rel(f, &root)).collect(),
                    files: a.ingest_files,
                    dismissed,
                    failed,
                    job: busy.get(&id).copied(),
                    older: a.older,
                    replaces: a.replaces,
                })
            })
            .collect::<Vec<_>>()
    };

    // 4. Act on them.
    if settings.auto_apply {
        for p in proposals.iter().filter(|p| !p.dismissed && p.failed.is_none() && p.job.is_none()) {
            match p.kind {
                ProposalKind::New | ProposalKind::Update => {
                    app.jobs.enqueue(JobKind::Apply { application_id: p.application_id }, format!("Update {}", p.name));
                }
                ProposalKind::AlreadyHave => clear_redundant(app, p.application_id),
                // Older versions wait for the user to say what they're for.
                ProposalKind::Older | ProposalKind::NeedsBase | ProposalKind::Blocked => {}
            }
        }
    }
    let busy = app.jobs.busy_apps();
    let mut ing = lock(&app.ingest);
    ing.proposals = proposals
        .into_iter()
        .map(|mut p| {
            p.job = busy.get(&p.application_id).copied();
            p
        })
        .collect();
}

const RETRY_AFTER: Duration = Duration::from_secs(300);

/// Remembers that updating `application_id` failed, so it isn't retried on its own with the same files.
pub fn note_failure(app: &App, application_id: u64, error: &str) {
    let mut ing = lock(&app.ingest);
    let files = ing.proposals.iter().find(|p| p.application_id == application_id).map(|p| p.files.clone());
    if let Some(files) = files {
        let fp = ing.fingerprint(&files);
        ing.failed.insert(application_id, (fp, error.to_string()));
    }
}

/// Puts the older versions `p` offers into the game, next to the newest (or, with `replace`, instead of it),
/// and queues the rebuild.
pub fn take_older(app: &App, p: &Proposal, replace: bool) -> Result<(), String> {
    if p.older.is_empty() {
        return Err("there's no older version waiting for that game".into());
    }
    let id = p.application_id;
    let mut s = app.selection(id);
    for k in &p.older {
        s.include.insert(*k);
        s.exclude.remove(k);
    }
    if replace {
        s.exclude.extend(p.replaces.iter().copied());
    }
    app.set_selection(id, s).map_err(|e| format!("couldn't save the choice: {e}"))?;
    lock(&app.ingest).failed.remove(&id);
    lock(&app.library).rev += 1;
    app.jobs.enqueue(JobKind::Apply { application_id: id }, format!("Update {}", p.name));
    Ok(())
}

/// Moves ingest files that hold nothing newer than the library out of the way.
pub fn clear_redundant(app: &App, application_id: u64) {
    let (lib_game, all) = {
        let lib = lock(&app.library);
        let ing = lock(&app.ingest);
        let mut all = lib.titles.clone();
        all.extend(ing.all_titles());
        (lib.game(application_id).cloned(), all)
    };
    let ingest_titles = lock(&app.ingest).titles_for(application_id);
    let selection = app.selection(application_id);
    let Some(a) = assess(lib_game.as_ref(), ingest_titles, app.settings().library_format, &selection) else { return };
    // Older versions are only cleared when the user asks (this is only called for them from the page).
    if !matches!(a.kind, ProposalKind::AlreadyHave | ProposalKind::Older) {
        return;
    }
    let chosen: Vec<&Title> = a.game.titles.iter().collect();
    let done = cartwrite_core::plan::removable_sources(&all, application_id, &chosen, &a.ingest_files);
    for f in done {
        app.info(format!("{}: {} holds nothing the library will use", a.game.name, rel(&f, &app.paths.ingest)));
        finish_ingest_file(app, &f);
    }
    app.wake();
}

/// Moves a file whose content is now in the library to `_processed`, or deletes it.
pub fn finish_ingest_file(app: &App, f: &Path) {
    let root = &app.paths.ingest;
    let result = match app.settings().ingest_done {
        IngestDone::Delete => std::fs::remove_file(f).map(|_| "Deleted".to_string()),
        IngestDone::Move => move_aside(f, root, &app.paths.processed()).map(|d| format!("Moved to {}", rel(&d, root))),
    };
    match result {
        Ok(what) => {
            remove_empty_parents(f, root);
            app.info(format!("{what}: {}", rel(f, root)));
        }
        Err(e) => app.error(format!("Couldn't move {} out of the ingest folder: {e}", f.display())),
    }
    lock(&app.ingest).files.remove(f);
}
