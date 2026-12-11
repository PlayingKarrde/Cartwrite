//! End-to-end: a library with a base game, an ingest folder with its update and a DLC, in each
//! library format. Uses the synthetic content and made-up keys from `cartwrite_core::testutil`.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use cartwrite_core::cnmt;
use cartwrite_core::nca::NcaContentType;
use cartwrite_core::scan::{scan_file, TitleKind};
use cartwrite_core::testutil::{pattern, BuiltNca, MetaBuilder, NcaBuilder, NspBuilder, Section, TempDir, TestKeys};
use cartwrite_core::Keys;

use crate::fsutil::{today, walk};
use crate::ingest::{self, ProposalKind};
use crate::jobs;
use crate::library;
use crate::settings::{LibraryFormat, Paths, TRASH_DIR};
use crate::state::{lock, App};

const APP: u64 = 0x0100_0000_0001_0000;
const DLC: u64 = APP + 0x1001;

fn program(keys: &Keys, title_id: u64, seed: u64) -> BuiltNca {
    NcaBuilder::new(NcaContentType::Program, title_id).section(Section::pfs0(&[("main", &pattern(4000, seed))])).build(keys)
}

fn base_nsp(keys: &Keys, path: &Path) {
    let prog = program(keys, APP, 1);
    let meta = MetaBuilder::application(APP, 0, 0).content(&prog, cnmt::CT_PROGRAM).build(keys);
    NspBuilder::new().nca(&prog).nca(&meta).write(path);
}

fn update_nsp(keys: &Keys, path: &Path, version: u32) {
    let prog = program(keys, APP | 0x800, u64::from(version));
    let meta = MetaBuilder::patch(APP, version, 0).content(&prog, cnmt::CT_PROGRAM).build(keys);
    NspBuilder::new().nca(&prog).nca(&meta).write(path);
}

fn dlc_nsp(keys: &Keys, path: &Path) {
    let data = NcaBuilder::new(NcaContentType::Data, DLC).section(Section::pfs0(&[("d", &pattern(3000, 9))])).build(keys);
    let meta = MetaBuilder::add_on_content(DLC, APP, 0).content(&data, cnmt::CT_DATA).build(keys);
    NspBuilder::new().nca(&data).nca(&meta).write(path);
}

struct Env {
    _tmp: TempDir,
    app: Arc<App>,
    keys: Keys,
}

fn env(label: &str, format: LibraryFormat) -> Env {
    let tmp = TempDir::new(label);
    let root = tmp.path().to_path_buf();
    let paths = Paths {
        config: root.join("config"),
        library: root.join("library"),
        ingest: root.join("ingest"),
        roots: vec![root.join("library"), root.join("ingest")],
    };
    for d in [&paths.config, &paths.library, &paths.ingest] {
        std::fs::create_dir_all(d).unwrap();
    }
    let keys = TestKeys::keys(&paths.config);
    let app = App::new(paths);
    {
        let mut s = lock(&app.settings);
        s.library_format = format;
        s.stable_secs = 0;
        s.auto_apply = true;
    }
    Env { _tmp: tmp, app, keys }
}

/// One round of the scanner thread, then every queued job.
fn settle(app: &App) {
    for _ in 0..4 {
        if lock(&app.library).dirty {
            library::rescan(app);
        }
        ingest::poll(app);
        while !app.jobs.busy_apps().is_empty() {
            jobs::run_next(app);
        }
    }
}

/// (kind, title id, version) of everything in the library, per file name.
fn library_contents(app: &App, keys: &Keys) -> Vec<(String, Vec<(TitleKind, u64, u32)>)> {
    let root = &app.paths.library;
    walk(root, &crate::fsutil::is_hidden)
        .iter()
        .map(|f| {
            let mut t: Vec<_> = scan_file(f, keys).unwrap().iter().map(|t| (t.kind, t.title_id, t.version)).collect();
            t.sort();
            (f.strip_prefix(root).unwrap().display().to_string(), t)
        })
        .collect()
}

fn files_under(dir: &Path) -> Vec<PathBuf> {
    walk(dir, &|_| false)
}

fn update_into(format: LibraryFormat) -> Env {
    let e = env(&format!("{format:?}"), format);
    base_nsp(&e.keys, &e.app.paths.library.join("Game.nsp"));
    settle(&e.app);
    assert_eq!(lock(&e.app.library).games.len(), 1);

    update_nsp(&e.keys, &e.app.paths.ingest.join("downloads/Game update v2.nsp"), 0x20000);
    dlc_nsp(&e.keys, &e.app.paths.ingest.join("Game DLC.nsp"));
    settle(&e.app);

    let jobs = e.app.jobs.with_list(|l| l.iter().map(|j| (j.label.clone(), j.status, j.error.clone())).collect::<Vec<_>>());
    assert_eq!(jobs.len(), 1, "{jobs:?}");
    assert_eq!(jobs[0].1, jobs::Status::Done, "{jobs:?}");
    // Ingested files moved aside, the old library file in the trash, nothing left to do.
    assert!(files_under(&e.app.paths.ingest).iter().all(|f| f.starts_with(e.app.paths.processed())));
    assert_eq!(files_under(&e.app.paths.processed()).len(), 2);
    assert!(lock(&e.app.ingest).proposals.is_empty());
    e
}

#[test]
fn update_goes_into_one_xci() {
    let e = update_into(LibraryFormat::Xci);
    let lib = library_contents(&e.app, &e.keys);
    assert_eq!(lib.len(), 1, "{lib:?}");
    assert!(lib[0].0.ends_with(".xci"), "{lib:?}");
    assert_eq!(lib[0].1, [(TitleKind::Base, APP, 0), (TitleKind::Update, APP | 0x800, 0x20000), (TitleKind::Dlc, DLC, 0)]);
    let trashed = files_under(&e.app.paths.library.join(TRASH_DIR).join(today()));
    assert_eq!(trashed.len(), 1);
    assert!(trashed[0].ends_with("Game.nsp"));
}

#[test]
fn update_goes_into_one_nup_and_a_later_update_needs_the_base_game_again() {
    let e = update_into(LibraryFormat::Nup);
    let lib = library_contents(&e.app, &e.keys);
    assert_eq!(lib.len(), 1, "{lib:?}");
    assert!(lib[0].0.ends_with("(1G+1U+1D).nup"), "{lib:?}");
    assert_eq!(lib[0].1, [(TitleKind::Base, APP, 0), (TitleKind::Update, APP | 0x800, 0x20000), (TitleKind::Dlc, DLC, 0)]);

    // A newer update can't be applied to the game in the NUP on its own...
    update_nsp(&e.keys, &e.app.paths.ingest.join("update v3.nsp"), 0x30000);
    settle(&e.app);
    let proposals = lock(&e.app.ingest).proposals.clone();
    assert_eq!(proposals.len(), 1);
    assert_eq!(proposals[0].kind, ProposalKind::Blocked);
    assert!(proposals[0].note.as_deref().unwrap().contains("base game's NSP or XCI"));
    assert_eq!(e.app.jobs.with_list(|l| l.len()), 1);

    // ...but it can with the base game's NSP next to it.
    base_nsp(&e.keys, &e.app.paths.ingest.join("base again.nsp"));
    settle(&e.app);
    let lib = library_contents(&e.app, &e.keys);
    assert_eq!(lib.len(), 1, "{lib:?}");
    assert!(lib[0].1.contains(&(TitleKind::Update, APP | 0x800, 0x30000)), "{lib:?}");
    assert!(lib[0].1.contains(&(TitleKind::Dlc, DLC, 0)), "{lib:?}");
    assert!(lock(&e.app.ingest).proposals.is_empty());
}

#[test]
fn update_goes_into_a_folder_of_nsps_and_a_newer_one_replaces_it() {
    let e = update_into(LibraryFormat::NspFolder);
    let lib = library_contents(&e.app, &e.keys);
    assert_eq!(lib.len(), 3, "{lib:?}");
    let folder = format!("Game [{APP:016X}]");
    assert!(lib.iter().all(|(f, t)| f.starts_with(&folder) && t.len() == 1), "{lib:?}");

    // A newer update replaces only the update NSP.
    update_nsp(&e.keys, &e.app.paths.ingest.join("Game update v3.nsp"), 0x30000);
    settle(&e.app);
    let lib = library_contents(&e.app, &e.keys);
    assert_eq!(lib.len(), 3, "{lib:?}");
    assert!(lib.iter().any(|(_, t)| t == &[(TitleKind::Update, APP | 0x800, 0x30000)]), "{lib:?}");
    let jobs = e.app.jobs.with_list(|l| l.iter().map(|j| j.outputs.clone()).collect::<Vec<_>>());
    assert_eq!(jobs.last().unwrap().iter().filter(|o| o.ends_with("(unchanged)")).count(), 2, "{jobs:?}");
}

#[test]
fn copies_are_cleared_and_updates_without_a_base_wait() {
    let e = env("older", LibraryFormat::Xci);
    base_nsp(&e.keys, &e.app.paths.library.join("Game.nsp"));
    update_nsp(&e.keys, &e.app.paths.library.join("Game update.nsp"), 0x30000);
    settle(&e.app);

    // A copy of what the library has: nothing to do, so it's moved out of the ingest folder.
    update_nsp(&e.keys, &e.app.paths.ingest.join("same update.nsp"), 0x30000);
    settle(&e.app);
    assert!(e.app.jobs.with_list(|l| l.is_empty()));
    assert!(e.app.paths.processed().join("same update.nsp").is_file());
    assert_eq!(files_under(&e.app.paths.library).len(), 2);

    // An update for a game that isn't in the library waits for its base game.
    const OTHER: u64 = 0x0100_0000_0002_0000;
    let prog = program(&e.keys, OTHER | 0x800, 5);
    let meta = MetaBuilder::patch(OTHER, 0x10000, 0).content(&prog, cnmt::CT_PROGRAM).build(&e.keys);
    NspBuilder::new().nca(&prog).nca(&meta).write(&e.app.paths.ingest.join("other update.nsp"));
    settle(&e.app);
    let proposals = lock(&e.app.ingest).proposals.clone();
    assert_eq!(proposals.len(), 1);
    assert_eq!(proposals[0].kind, ProposalKind::NeedsBase);
    assert!(e.app.paths.ingest.join("other update.nsp").is_file());
}

#[test]
fn nothing_is_applied_without_auto_apply_until_asked() {
    let e = env("manual", LibraryFormat::Xci);
    lock(&e.app.settings).auto_apply = false;
    base_nsp(&e.keys, &e.app.paths.library.join("Game.nsp"));
    update_nsp(&e.keys, &e.app.paths.ingest.join("update.nsp"), 0x20000);
    settle(&e.app);
    let proposals = lock(&e.app.ingest).proposals.clone();
    assert_eq!(proposals.len(), 1);
    assert_eq!(proposals[0].kind, ProposalKind::Update);
    assert_eq!(proposals[0].changes, ["Update v131072 (new)"]);
    assert!(e.app.jobs.with_list(|l| l.is_empty()));
    assert!(e.app.paths.library.join("Game.nsp").is_file());
}

#[test]
fn files_still_changing_are_left_alone() {
    let e = env("stable", LibraryFormat::Xci);
    lock(&e.app.settings).stable_secs = 3600;
    update_nsp(&e.keys, &e.app.paths.ingest.join("update.nsp"), 0x20000);
    settle(&e.app);
    assert!(lock(&e.app.ingest).proposals.is_empty());
    let ing = lock(&e.app.ingest);
    assert!(ing.files.values().all(|f| matches!(f.state, ingest::FileState::Pending)));
}

#[test]
fn unfinished_output_names() {
    use crate::is_unfinished_output as u;
    assert!(u("game [0100][v0].xci.part"));
    assert!(u("game.nsp.part"));
    assert!(u("game.xc12.part"));
    assert!(!u("game.xc.part"));
    assert!(!u("game.xci"));
    assert!(!u("movie.mkv.part"));
}

// Makes a folder read-only with Unix permissions to make the job fail.
#[cfg(unix)]
#[test]
fn a_failed_update_is_not_retried_until_its_files_change() {
    use std::os::unix::fs::PermissionsExt;
    let e = env("failed", LibraryFormat::Xci);
    let lib = e.app.paths.library.join("games");
    base_nsp(&e.keys, &lib.join("Game.nsp"));
    settle(&e.app);
    // The new XCI can't be written next to the base game.
    std::fs::set_permissions(&lib, std::fs::Permissions::from_mode(0o555)).unwrap();
    update_nsp(&e.keys, &e.app.paths.ingest.join("update.nsp"), 0x20000);
    settle(&e.app);
    settle(&e.app);
    std::fs::set_permissions(&lib, std::fs::Permissions::from_mode(0o755)).unwrap();
    let statuses = e.app.jobs.with_list(|l| l.iter().map(|j| j.status).collect::<Vec<_>>());
    assert_eq!(statuses, [jobs::Status::Failed]);
    let proposals = lock(&e.app.ingest).proposals.clone();
    assert!(proposals[0].failed.is_some());

    // A changed file is tried again, and works now.
    update_nsp(&e.keys, &e.app.paths.ingest.join("update.nsp"), 0x30000);
    settle(&e.app);
    let statuses = e.app.jobs.with_list(|l| l.iter().map(|j| j.status).collect::<Vec<_>>());
    assert_eq!(statuses, [jobs::Status::Failed, jobs::Status::Done]);
}

#[test]
fn an_unreadable_file_is_read_again_once_it_changes() {
    let e = env("unreadable", LibraryFormat::Xci);
    let f = e.app.paths.ingest.join("update.nsp");
    std::fs::write(&f, b"PFS0 still copying").unwrap();
    settle(&e.app);
    assert!(matches!(lock(&e.app.ingest).files[&f].state, ingest::FileState::Error(_)));
    update_nsp(&e.keys, &f, 0x20000);
    settle(&e.app);
    assert!(matches!(lock(&e.app.ingest).files[&f].state, ingest::FileState::Scanned(_)));
}

#[test]
fn older_updates_can_be_bundled_or_gone_back_to() {
    use cartwrite_core::plan::Version;
    const UPD: u64 = APP | 0x800;
    let e = env("versions", LibraryFormat::Xci);
    base_nsp(&e.keys, &e.app.paths.library.join("Game.nsp"));
    update_nsp(&e.keys, &e.app.paths.library.join("Game v2.nsp"), 0x20000);
    update_nsp(&e.keys, &e.app.paths.library.join("Game v3.nsp"), 0x30000);
    settle(&e.app);
    let choose = |on: &[(u64, u32)]| {
        let lib = lock(&e.app.library);
        let g = &lib.games[0];
        let mut s = e.app.selection(APP);
        for (t, v) in g.versions() {
            if v != Version::Duplicate {
                s.set(v, t, on.contains(&(t.title_id, t.version)));
            }
        }
        e.app.set_selection(APP, s).unwrap();
    };

    // Both updates in one XCI.
    choose(&[(APP, 0), (UPD, 0x20000), (UPD, 0x30000)]);
    e.app.jobs.enqueue(jobs::JobKind::Apply { application_id: APP }, "Rebuild".into());
    settle(&e.app);
    let lib = library_contents(&e.app, &e.keys);
    assert_eq!(lib.len(), 1, "{lib:?}");
    assert!(lib[0].0.ends_with("(1G+2U).xci"), "{lib:?}");
    assert_eq!(lib[0].1, [(TitleKind::Base, APP, 0), (TitleKind::Update, UPD, 0x20000), (TitleKind::Update, UPD, 0x30000)]);

    // A NUP can't hold two updates.
    lock(&e.app.settings).library_format = LibraryFormat::Nup;
    e.app.jobs.enqueue(jobs::JobKind::Apply { application_id: APP }, "Rebuild".into());
    settle(&e.app);
    let err = e.app.jobs.with_list(|l| l.last().unwrap().error.clone()).unwrap_or_default();
    assert!(err.contains("Only one version of the update"), "{err}");
    lock(&e.app.settings).library_format = LibraryFormat::Xci;

    // Back to v2 alone: v3 is turned off, so the bundle goes to the trash.
    choose(&[(APP, 0), (UPD, 0x20000)]);
    e.app.jobs.enqueue(jobs::JobKind::Apply { application_id: APP }, "Rebuild".into());
    settle(&e.app);
    let lib = library_contents(&e.app, &e.keys);
    assert_eq!(lib.len(), 1, "{lib:?}");
    assert_eq!(lib[0].1, [(TitleKind::Base, APP, 0), (TitleKind::Update, UPD, 0x20000)]);

    // The choice is saved for next time.
    let saved = App::new(e.app.paths.clone()).selection(APP);
    assert!(saved.exclude.contains(&(UPD, 0x30000)));
}

/// An update older than the library's waits to be added, next to the newest or instead of it.
fn older_update_offered() -> Env {
    let e = env("older-offer", LibraryFormat::Xci);
    base_nsp(&e.keys, &e.app.paths.library.join("Game.nsp"));
    update_nsp(&e.keys, &e.app.paths.library.join("Game update.nsp"), 0x30000);
    settle(&e.app);
    update_nsp(&e.keys, &e.app.paths.ingest.join("old update.nsp"), 0x10000);
    settle(&e.app);
    let proposals = lock(&e.app.ingest).proposals.clone();
    assert_eq!(proposals.len(), 1);
    assert_eq!(proposals[0].kind, ProposalKind::Older);
    assert_eq!(proposals[0].changes, ["Update v65536 (older than the v196608 in the library)"]);
    // Not cleared or applied on its own, even with auto-apply on.
    assert!(e.app.jobs.with_list(|l| l.is_empty()));
    assert!(e.app.paths.ingest.join("old update.nsp").is_file());
    e
}

#[test]
fn an_older_update_can_be_added_alongside_the_newest() {
    let e = older_update_offered();
    let p = lock(&e.app.ingest).proposals[0].clone();
    ingest::take_older(&e.app, &p, false).unwrap();
    settle(&e.app);
    let lib = library_contents(&e.app, &e.keys);
    assert_eq!(lib.len(), 1, "{lib:?}");
    assert_eq!(lib[0].1, [(TitleKind::Base, APP, 0), (TitleKind::Update, APP | 0x800, 0x10000), (TitleKind::Update, APP | 0x800, 0x30000)]);
    assert!(e.app.paths.processed().join("old update.nsp").is_file());
    assert!(lock(&e.app.ingest).proposals.is_empty());
}

#[test]
fn an_older_update_can_be_used_instead_of_the_newest() {
    let e = older_update_offered();
    let p = lock(&e.app.ingest).proposals[0].clone();
    ingest::take_older(&e.app, &p, true).unwrap();
    settle(&e.app);
    let lib = library_contents(&e.app, &e.keys);
    assert_eq!(lib.len(), 1, "{lib:?}");
    assert_eq!(lib[0].1, [(TitleKind::Base, APP, 0), (TitleKind::Update, APP | 0x800, 0x10000)]);
    assert!(lock(&e.app.ingest).proposals.is_empty());
}

#[test]
fn an_older_update_can_be_cleared_from_ingest() {
    let e = older_update_offered();
    ingest::clear_redundant(&e.app, APP);
    assert!(e.app.paths.processed().join("old update.nsp").is_file());
    assert_eq!(files_under(&e.app.paths.library).len(), 2);
}
