//! The job queue: one job at a time, on its own thread. A job either brings a library game up to date
//! (with whatever the ingest folder holds for it, in the library format) or is a conversion started by
//! hand in the web UI.

use std::collections::HashMap;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Instant;

use cartwrite_core::build::{build_nsp, build_xci, BuildOptions, Progress};
use cartwrite_core::container::ContainerKind;
use cartwrite_core::extract::{extract_game, ExtractOptions};
use cartwrite_core::nup::{build_nup, NupOptions};
use cartwrite_core::plan::{
    group, key, output_stem, removable_sources, sanitize, several_versions, title_stem, Game, Selection, TitleKey, Version,
};
use cartwrite_core::scan::{collect_files, Title, TitleKind};
use cartwrite_core::{Error, Keys};
use serde::{Deserialize, Serialize};

use crate::fsutil::{move_aside, now_secs, remove_empty_parents, today};
use crate::ingest::{assess, finish_ingest_file, ProposalKind};
use crate::library::{game_files, rel};
use crate::settings::{LibraryFormat, OldFiles};
use crate::state::{lock, App};

/// File layout for a conversion started by hand.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OutFormat {
    Xci,
    Nup,
    /// One NSP per title.
    Nsps,
}

#[derive(Clone, Debug)]
pub enum JobKind {
    /// Brings a library game up to date and stores it in the library format.
    Apply { application_id: u64 },
    /// `picks` are the versions to use, by title ID and version: the newest of each when not given.
    Build { inputs: Vec<PathBuf>, application_id: u64, picks: Option<Vec<TitleKey>>, format: OutFormat, out_dir: PathBuf },
    Extract { inputs: Vec<PathBuf>, application_id: u64, picks: Option<Vec<TitleKey>>, with_dlc: bool, out_dir: PathBuf },
}

impl JobKind {
    fn application_id(&self) -> u64 {
        match self {
            Self::Apply { application_id } | Self::Build { application_id, .. } | Self::Extract { application_id, .. } => {
                *application_id
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Queued,
    Running,
    Done,
    Failed,
    Cancelled,
}

#[derive(Serialize)]
pub struct Job {
    pub id: u64,
    pub label: String,
    pub status: Status,
    pub done: u64,
    pub total: u64,
    pub log: Vec<String>,
    pub created: u64,
    pub started: Option<u64>,
    pub finished: Option<u64>,
    pub error: Option<String>,
    pub outputs: Vec<String>,
    #[serde(skip)]
    kind: JobKind,
    #[serde(skip)]
    cancel: Arc<AtomicBool>,
}

#[derive(Default)]
pub struct Jobs {
    list: Mutex<Vec<Job>>,
    cv: Condvar,
    next_id: AtomicU64,
}

impl Jobs {
    /// Queues a job, unless one for the same game is already waiting or running when it's an update.
    pub fn enqueue(&self, kind: JobKind, label: String) -> u64 {
        let mut list = lock(&self.list);
        if let JobKind::Apply { application_id } = kind {
            let existing = list.iter().find(|j| {
                matches!(j.kind, JobKind::Apply { application_id: a } if a == application_id)
                    && matches!(j.status, Status::Queued | Status::Running)
            });
            if let Some(j) = existing {
                return j.id;
            }
        }
        let id = self.next_id.fetch_add(1, Ordering::Relaxed) + 1;
        list.push(Job {
            id,
            label,
            status: Status::Queued,
            done: 0,
            total: 0,
            log: Vec::new(),
            created: now_secs(),
            started: None,
            finished: None,
            error: None,
            outputs: Vec::new(),
            kind,
            cancel: Arc::new(AtomicBool::new(false)),
        });
        // Keep the list from growing forever: drop the oldest finished jobs.
        let finished = list.iter().filter(|j| j.finished.is_some()).count();
        if finished > 100 {
            let mut to_drop = finished - 100;
            list.retain(|j| {
                let drop = to_drop > 0 && j.finished.is_some();
                to_drop -= usize::from(drop);
                !drop
            });
        }
        self.cv.notify_all();
        id
    }

    /// Games with an update job waiting or running, with that job's id.
    pub fn busy_apps(&self) -> HashMap<u64, u64> {
        lock(&self.list)
            .iter()
            .filter(|j| matches!(j.status, Status::Queued | Status::Running))
            .map(|j| (j.kind.application_id(), j.id))
            .collect()
    }

    pub fn cancel(&self, id: u64) {
        let mut list = lock(&self.list);
        if let Some(j) = list.iter_mut().find(|j| j.id == id) {
            j.cancel.store(true, Ordering::Relaxed);
            if j.status == Status::Queued {
                j.status = Status::Cancelled;
                j.finished = Some(now_secs());
            }
        }
    }

    pub fn cancel_all(&self) {
        let ids: Vec<u64> = lock(&self.list).iter().filter(|j| j.finished.is_none()).map(|j| j.id).collect();
        for id in ids {
            self.cancel(id);
        }
    }

    pub fn running(&self) -> bool {
        lock(&self.list).iter().any(|j| j.status == Status::Running)
    }

    pub fn clear_finished(&self) {
        lock(&self.list).retain(|j| j.finished.is_none());
    }

    pub fn with_list<R>(&self, f: impl FnOnce(&[Job]) -> R) -> R {
        f(&lock(&self.list))
    }

    /// Waits for the next queued job and marks it running.
    fn take_next(&self) -> (u64, JobKind, Arc<AtomicBool>) {
        let mut list = lock(&self.list);
        loop {
            if let Some(j) = list.iter_mut().find(|j| j.status == Status::Queued) {
                j.status = Status::Running;
                j.started = Some(now_secs());
                return (j.id, j.kind.clone(), j.cancel.clone());
            }
            list = self.cv.wait(list).unwrap_or_else(|e| e.into_inner());
        }
    }

    fn update(&self, id: u64, f: impl FnOnce(&mut Job)) {
        if let Some(j) = lock(&self.list).iter_mut().find(|j| j.id == id) {
            f(j);
        }
    }

    fn log(&self, id: u64, line: String) {
        self.update(id, |j| {
            j.log.push(line);
            if j.log.len() > 300 {
                j.log.remove(0);
            }
        });
    }
}

/// Runs queued jobs, one at a time, forever.
pub fn worker(app: Arc<App>) {
    loop {
        run_next(&app);
    }
}

/// Waits for the next queued job and runs it.
pub fn run_next(app: &App) {
    let (id, kind, cancel) = app.jobs.take_next();
    let result = match catch_unwind(AssertUnwindSafe(|| run(app, id, &kind, &cancel))) {
        Ok(r) => r,
        Err(_) => Err("the job crashed".into()),
    };
    let label = app.jobs.with_list(|l| l.iter().find(|j| j.id == id).map(|j| j.label.clone())).unwrap_or_default();
    let status = match &result {
        Ok(_) => {
            app.info(format!("{label}: done"));
            Status::Done
        }
        Err(e) if e == CANCELLED => {
            app.warn(format!("{label}: cancelled"));
            Status::Cancelled
        }
        Err(e) => {
            app.error(format!("{label}: {e}"));
            if let JobKind::Apply { application_id } = kind {
                crate::ingest::note_failure(app, application_id, e);
            }
            Status::Failed
        }
    };
    app.jobs.update(id, |j| {
        j.status = status;
        j.finished = Some(now_secs());
        match result {
            Ok(outputs) => j.outputs = outputs,
            Err(e) if status == Status::Failed => j.error = Some(e),
            Err(_) => {}
        }
    });
    lock(&app.library).dirty = true;
    app.wake();
}

const CANCELLED: &str = "cancelled";

fn err(e: Error) -> String {
    match e {
        Error::Cancelled => CANCELLED.into(),
        e => e.to_string(),
    }
}

fn run(app: &App, id: u64, kind: &JobKind, cancel: &AtomicBool) -> Result<Vec<String>, String> {
    let keys = app.keys().ok_or("no keys loaded")?;
    match kind {
        JobKind::Apply { application_id } => apply(app, id, &keys, *application_id, cancel),
        JobKind::Build { inputs, application_id, picks, format, out_dir } => {
            let game = read_game(app, &keys, inputs, *application_id)?;
            let chosen = pick(&game, picks.as_deref())?;
            if *format == OutFormat::Nup {
                several_versions(&chosen).map_or(Ok(()), Err)?;
            }
            let opts = build_options(app, *format == OutFormat::Xci);
            let mut progress = Reporter::new(app, id);
            let written = match format {
                OutFormat::Xci => {
                    let out = out_dir.join(format!("{}.xci", output_stem(&game.name, game.application_id, &chosen)));
                    progress.start_file(chosen.iter().map(|t| t.size(opts.include_deltas)).sum(), 0);
                    build_xci(&keys, &chosen, &out, &opts, cancel, &mut |p| progress.report(p)).map_err(err)?
                }
                OutFormat::Nup => {
                    let out = out_dir.join(format!("{}.nup", output_stem(&game.name, game.application_id, &chosen)));
                    build_nup(&keys, &chosen, &out, &nup_options(app), cancel, &mut |p| progress.report(p)).map_err(err)?
                }
                OutFormat::Nsps => write_nsps(&keys, &game.name, &chosen, out_dir, &opts, cancel, &mut progress)?,
            };
            Ok(written.iter().map(|p| p.display().to_string()).collect())
        }
        JobKind::Extract { inputs, application_id, picks, with_dlc, out_dir } => {
            let game = read_game(app, &keys, inputs, *application_id)?;
            let chosen = pick(&game, picks.as_deref())?;
            several_versions(&chosen).map_or(Ok(()), Err)?;
            // Name the folder after what's extracted: DLC only when asked for.
            let named: Vec<&Title> = chosen
                .iter()
                .copied()
                .filter(|t| *with_dlc || matches!(t.kind, TitleKind::Base | TitleKind::Update))
                .collect();
            let out = out_dir.join(output_stem(&game.name, game.application_id, &named));
            let opts = ExtractOptions { include_dlc: *with_dlc, overwrite: false };
            let mut progress = Reporter::new(app, id);
            let written = extract_game(&keys, &chosen, &out, &opts, cancel, &mut |p| progress.report(p)).map_err(err)?;
            Ok(written.iter().map(|p| p.display().to_string()).collect())
        }
    }
}

/// Reads `inputs` (files or folders) and returns the game `application_id` from them.
fn read_game(app: &App, keys: &Keys, inputs: &[PathBuf], application_id: u64) -> Result<Game, String> {
    let mut titles = Vec::new();
    for f in collect_files(inputs) {
        titles.extend(app.cache.scan(&f, keys).map_err(|e| format!("{}: {e}", f.display()))?);
    }
    group(titles)
        .into_iter()
        .find(|g| g.application_id == application_id)
        .ok_or_else(|| format!("{application_id:016X} isn't in the chosen files"))
}

/// The versions of `game`'s titles named in `picks`, or the newest of each.
fn pick<'a>(game: &'a Game, picks: Option<&[TitleKey]>) -> Result<Vec<&'a Title>, String> {
    let chosen: Vec<&Title> = match picks {
        None => Selection::default().chosen(game),
        Some(p) => game
            .versions()
            .into_iter()
            .filter(|(t, v)| *v != Version::Duplicate && p.contains(&key(t)))
            .map(|(t, _)| t)
            .collect(),
    };
    if chosen.is_empty() {
        return Err("none of the chosen titles are in these files".into());
    }
    Ok(chosen)
}

fn nup_options(app: &App) -> NupOptions {
    NupOptions { compress: app.settings().nup_compress, ..NupOptions::default() }
}

fn build_options(app: &App, xci: bool) -> BuildOptions {
    let s = app.settings();
    BuildOptions { patch_rsv: s.patch_rsv, include_deltas: s.include_deltas, split_fat32: xci && s.split_fat32 }
}

/// Writes each title to its own NSP in `dir`.
fn write_nsps(
    keys: &Keys,
    name: &str,
    titles: &[&Title],
    dir: &Path,
    opts: &BuildOptions,
    cancel: &AtomicBool,
    progress: &mut Reporter,
) -> Result<Vec<PathBuf>, String> {
    let grand: u64 = titles.iter().map(|t| t.size(opts.include_deltas)).sum();
    let mut before = 0;
    let mut written = Vec::new();
    for t in titles {
        let size = t.size(opts.include_deltas);
        progress.start_file(grand, before);
        let out = dir.join(format!("{}.nsp", title_stem(name, t)));
        written.extend(build_nsp(keys, t, &out, opts, cancel, &mut |p| progress.report(p)).map_err(err)?);
        before += size;
    }
    Ok(written)
}

/// Brings one library game up to date with what the ingest folder holds for it, and stores it in
/// the library format. Old files are only removed when everything in them made it into the new ones.
fn apply(app: &App, id: u64, keys: &Keys, application_id: u64, cancel: &AtomicBool) -> Result<Vec<String>, String> {
    let settings = app.settings();
    let lib_root = app.paths.library.clone();
    let (lib_game, mut all, lib_all) = {
        let lib = lock(&app.library);
        (lib.game(application_id).cloned(), lib.titles.clone(), lib.titles.clone())
    };
    let ingest_titles: Vec<Title> = {
        let ing = lock(&app.ingest);
        all.extend(ing.all_titles());
        ing.all_titles().into_iter().filter(|t| t.application_id == application_id).collect()
    };
    let a = assess(lib_game.as_ref(), ingest_titles, settings.library_format, &app.selection(application_id))
        .ok_or("this game is no longer in the library or the ingest folder")?;
    let game = &a.game;
    if game.base().is_none() {
        return Err("there's no base game for it in the library or the ingest folder".into());
    }
    if let Some(note) = a.note {
        return Err(note);
    }
    let verb = match a.kind {
        ProposalKind::New => "Add",
        ProposalKind::Update => "Update",
        _ => "Rebuild",
    };
    app.jobs.update(id, |j| j.label = format!("{verb} {}", game.name));
    for c in &a.changes {
        app.jobs.log(id, c.clone());
    }
    // The versions the user chose for this game: the newest of each unless changed in the library.
    let selection = app.selection(application_id);
    let chosen: Vec<&Title> = selection.chosen(game);
    if !chosen.iter().any(|t| t.kind == TitleKind::Base) {
        return Err("the base game is unticked under Contents in the library, so there's nothing to build on".into());
    }
    if settings.library_format == LibraryFormat::Nup {
        several_versions(&chosen).map_or(Ok(()), Err)?;
    }
    // Newest versions the user turned off: the files holding them may go, like older versions do.
    let turned_off: Vec<&Title> = game
        .versions()
        .into_iter()
        .filter(|(t, v)| *v == Version::Newest && !selection.is_on(*v, t))
        .map(|(t, _)| t)
        .collect();
    let lib_files = lib_game.as_ref().map(game_files).unwrap_or_default();
    let base_dir = lib_game
        .as_ref()
        .and_then(|g| g.base())
        .and_then(|t| t.source.parent().map(Path::to_path_buf))
        .unwrap_or_else(|| lib_root.clone());
    let opts = build_options(app, settings.library_format == LibraryFormat::Xci);
    let mut progress = Reporter::new(app, id);
    let total: u64 = chosen.iter().map(|t| t.size(opts.include_deltas)).sum();
    let stem = output_stem(&game.name, application_id, &chosen);

    let mut kept: Vec<PathBuf> = Vec::new();
    let written = match settings.library_format {
        LibraryFormat::Xci => {
            progress.start_file(total, 0);
            build_xci(keys, &chosen, &base_dir.join(format!("{stem}.xci")), &opts, cancel, &mut |p| progress.report(p))
                .map_err(err)?
        }
        LibraryFormat::Nup => {
            let out = base_dir.join(format!("{stem}.nup"));
            build_nup(keys, &chosen, &out, &nup_options(app), cancel, &mut |p| progress.report(p)).map_err(err)?
        }
        LibraryFormat::NspFolder => {
            // The game's own folder: where its base game already is, if nothing else is in there.
            // Otherwise a new folder for it next to the base game.
            let own_folder = base_dir != lib_root
                && lib_all.iter().filter(|t| t.source.parent() == Some(base_dir.as_path())).all(|t| t.application_id == application_id);
            let folder = if own_folder {
                base_dir.clone()
            } else {
                base_dir.join(sanitize(&format!("{} [{application_id:016X}]", game.name)))
            };
            // Titles already on their own in an NSP in that folder stay as they are.
            let alone = |t: &Title| {
                t.source.parent() == Some(folder.as_path())
                    && t.source_kind == ContainerKind::Nsp
                    && t.source_complete
                    && lib_files.contains(&t.source)
                    && lib_all.iter().filter(|o| o.source == t.source).count() == 1
            };
            let (keep, write): (Vec<&Title>, Vec<&Title>) = chosen.iter().partition(|t| alone(t));
            kept = keep.iter().map(|t| t.source.as_ref().clone()).collect();
            write_nsps(keys, &game.name, &write, &folder, &opts, cancel, &mut progress)?
        }
    };

    // Old files whose content is all in the new ones.
    let mut candidates = lib_files.clone();
    candidates.extend(a.ingest_files.iter().cloned());
    let accounted_for: Vec<&Title> = chosen.iter().chain(&turned_off).copied().collect();
    let done = removable_sources(&all, application_id, &accounted_for, &candidates);
    for f in done.iter().filter(|f| !written.contains(f) && !kept.contains(f)) {
        if f.starts_with(&app.paths.ingest) && !f.starts_with(&lib_root) {
            finish_ingest_file(app, f);
        } else {
            retire_library_file(app, f);
        }
    }
    let mut out: Vec<String> = written.iter().map(|p| rel(p, &lib_root)).collect();
    out.extend(kept.iter().map(|p| format!("{} (unchanged)", rel(p, &lib_root))));
    Ok(out)
}

/// Moves a replaced library file to the trash, or deletes it.
fn retire_library_file(app: &App, f: &Path) {
    let root = &app.paths.library;
    let result = match app.settings().old_files {
        OldFiles::Delete => std::fs::remove_file(f).map(|_| "Deleted old file".to_string()),
        OldFiles::Trash => move_aside(f, root, &app.paths.trash().join(today()))
            .map(|d| format!("Moved old file to {}", rel(&d, root))),
    };
    match result {
        Ok(what) => {
            remove_empty_parents(f, root);
            app.info(format!("{what}: {}", rel(f, root)));
        }
        Err(e) => app.error(format!("Couldn't remove old file {}: {e}", f.display())),
    }
}

/// Turns build progress into the job's log and byte counts, across several files when needed.
struct Reporter<'a> {
    app: &'a App,
    id: u64,
    grand: u64,
    before: u64,
    last: Instant,
}

impl<'a> Reporter<'a> {
    fn new(app: &'a App, id: u64) -> Self {
        Self { app, id, grand: 0, before: 0, last: Instant::now() }
    }

    /// The next file's bytes count from `before` within `grand` (0 = use the file's own total).
    fn start_file(&mut self, grand: u64, before: u64) {
        self.grand = grand;
        self.before = before;
    }

    fn report(&mut self, p: Progress) {
        match p {
            Progress::Log(m) => self.app.jobs.log(self.id, m),
            Progress::Bytes { done, total } => {
                if done != total && self.last.elapsed().as_millis() < 250 {
                    return;
                }
                self.last = Instant::now();
                let (done, total) = if self.grand > 0 {
                    ((self.before + done).min(self.grand), self.grand)
                } else {
                    (done, total)
                };
                self.app.jobs.update(self.id, |j| {
                    j.done = done;
                    j.total = total;
                });
            }
        }
    }
}
