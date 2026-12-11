//! The HTTP API and the web page.

use std::path::PathBuf;
use std::sync::Arc;

use axum::extract::{Path as UrlPath, Query, State};
use axum::http::{header, StatusCode};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{get, post, put};
use axum::{Json, Router};
use cartwrite_core::plan::{group, key, Selection, TitleKey};
use cartwrite_core::scan::{collect_files, is_supported};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::fsutil::{confine, secs};
use crate::ingest::{clear_redundant, take_older, FileState};
use crate::jobs::{JobKind, OutFormat};
use crate::library::{rel, GameView};
use crate::settings::Settings;
use crate::state::{lock, App};

type Shared = State<Arc<App>>;
type ApiResult<T = Json<Value>> = Result<T, (StatusCode, String)>;

fn bad(msg: impl Into<String>) -> (StatusCode, String) {
    (StatusCode::BAD_REQUEST, msg.into())
}

fn ok() -> ApiResult {
    Ok(Json(json!({ "ok": true })))
}

fn parse_id(s: &str) -> Result<u64, (StatusCode, String)> {
    u64::from_str_radix(s.trim(), 16).map_err(|_| bad(format!("{s} is not a title ID")))
}

pub fn router(app: Arc<App>) -> Router {
    Router::new()
        .route("/", get(|| async { Html(include_str!("../web/index.html")) }))
        .route("/api/status", get(status))
        .route("/api/library", get(library))
        .route("/api/library/rescan", post(rescan))
        .route("/api/icon/{id}", get(icon))
        .route("/api/settings", put(save_settings))
        .route("/api/keys", put(save_keys))
        .route("/api/games/{id}/rebuild", post(rebuild))
        .route("/api/games/{id}/selection", put(save_selection))
        .route("/api/proposals/{id}/{action}", post(proposal_action))
        .route("/api/browse", get(browse))
        .route("/api/inspect", post(inspect))
        .route("/api/jobs", post(new_job))
        .route("/api/jobs/{id}/cancel", post(cancel_job))
        .route("/api/jobs/clear", post(clear_jobs))
        .with_state(app)
}

async fn status(State(app): Shared) -> Json<Value> {
    let lib = {
        let l = lock(&app.library);
        json!({
            "rev": l.rev,
            "scanning": l.scanning || l.dirty,
            "scanned_at": l.scanned_at,
            "games": l.games.len(),
            "errors": l.errors.len(),
        })
    };
    // Game names from the library, for the ingest files (taken first: the library is locked before the ingest).
    let names: std::collections::HashMap<u64, String> =
        lock(&app.library).games.iter().map(|g| (g.application_id, g.name.clone())).collect();
    let ingest = {
        let ing = lock(&app.ingest);
        let files: Vec<Value> = ing
            .files
            .iter()
            .map(|(p, f)| {
                let (state, error) = match &f.state {
                    FileState::Pending => ("waiting", None),
                    FileState::Scanned(_) => ("read", None),
                    FileState::Error(e) => ("error", Some(e.clone())),
                };
                let contents: Vec<Value> = match &f.state {
                    FileState::Scanned(titles) => titles
                        .iter()
                        .map(|t| {
                            let game = names
                                .get(&t.application_id)
                                .cloned()
                                .or_else(|| t.nacp.as_ref().map(|n| n.title.clone()))
                                .unwrap_or_else(|| format!("{:016X}", t.application_id));
                            json!({
                                "game": game,
                                "kind": t.kind.label(),
                                "title_id": format!("{:016X}", t.title_id),
                                "version": t.version,
                                "version_label": t.version_label(),
                            })
                        })
                        .collect(),
                    _ => Vec::new(),
                };
                json!({
                    "file": rel(p, &app.paths.ingest),
                    "size": f.size,
                    "modified": f.mtime.map(secs),
                    "state": state,
                    "error": error,
                    "contents": contents,
                    "unchanged_for": f.since.elapsed().as_secs(),
                    "seen_for": f.first_seen.elapsed().as_secs(),
                    "changes": f.changes,
                    "last_change": f.last_change,
                })
            })
            .collect();
        json!({ "files": files, "proposals": ing.proposals, "stable_secs": app.settings().stable_secs })
    };
    let keys = serde_json::to_value(&*lock(&app.keys)).unwrap_or(Value::Null);
    let jobs = app.jobs.with_list(|l| serde_json::to_value(l).unwrap_or(Value::Null));
    let events = app.events();
    let events = &events[events.len().saturating_sub(200)..];
    Json(json!({
        "version": env!("CARGO_PKG_VERSION"),
        "keys": keys,
        "keys_loaded": app.keys().is_some(),
        "settings": app.settings(),
        "paths": app.paths,
        "library": lib,
        "ingest": ingest,
        "jobs": jobs,
        "events": events,
    }))
}

async fn library(State(app): Shared) -> Json<Value> {
    let l = lock(&app.library);
    let root = &app.paths.library;
    let mut games: Vec<GameView> =
        l.games.iter().map(|g| GameView::new(g, &app.selection(g.application_id), root)).collect();
    games.sort_by_key(|g| g.name.to_lowercase());
    let errors: Vec<Value> = l.errors.iter().map(|(p, e)| json!({ "file": rel(p, root), "error": e })).collect();
    Json(json!({ "rev": l.rev, "games": games, "errors": errors }))
}

async fn rescan(State(app): Shared) -> ApiResult {
    lock(&app.library).dirty = true;
    app.wake();
    ok()
}

async fn icon(State(app): Shared, UrlPath(id): UrlPath<String>) -> Result<Response, (StatusCode, String)> {
    let id = parse_id(id.trim_end_matches(".jpg"))?;
    let icon = {
        let lib = lock(&app.library);
        lib.game(id).and_then(|g| g.icon.clone())
    }
    .or_else(|| {
        // Games from the ingest folder or the tools page aren't in the library yet.
        let ing = lock(&app.ingest);
        let titles: Vec<_> = ing.all_titles().into_iter().filter(|t| t.application_id == id).collect();
        group(titles).into_iter().find_map(|g| g.icon)
    })
    .ok_or((StatusCode::NOT_FOUND, "no icon".into()))?;
    Ok(([(header::CONTENT_TYPE, "image/jpeg"), (header::CACHE_CONTROL, "max-age=3600")], icon.as_ref().clone())
        .into_response())
}

async fn save_settings(State(app): Shared, Json(mut s): Json<Settings>) -> ApiResult {
    s.clamp();
    s.save(&app.paths.settings_file()).map_err(|e| bad(format!("couldn't save settings: {e}")))?;
    *lock(&app.settings) = s;
    app.info("Settings saved");
    app.wake();
    ok()
}

async fn save_keys(State(app): Shared, body: String) -> ApiResult {
    if !body.lines().any(|l| l.trim_start().to_ascii_lowercase().starts_with("header_key")) {
        return Err(bad("that doesn't look like a prod.keys file (no header_key)"));
    }
    std::fs::create_dir_all(&app.paths.config).map_err(|e| bad(e.to_string()))?;
    std::fs::write(app.paths.keys_file(), body).map_err(|e| bad(format!("couldn't save the keys: {e}")))?;
    let app2 = app.clone();
    tokio::task::spawn_blocking(move || app2.load_keys()).await.ok();
    match lock(&app.keys).error.clone() {
        Some(e) => Err(bad(e)),
        None => ok(),
    }
}

async fn rebuild(State(app): Shared, UrlPath(id): UrlPath<String>) -> ApiResult {
    let id = parse_id(&id)?;
    let name = lock(&app.library).game(id).map(|g| g.name.clone()).ok_or_else(|| bad("not in the library"))?;
    let job = app.jobs.enqueue(JobKind::Apply { application_id: id }, format!("Rebuild {name}"));
    Ok(Json(json!({ "job": job })))
}

/// A title ID (hex) and version, as the web page sends them.
#[derive(Deserialize)]
struct Pick(String, u32);

fn parse_picks(picks: &[Pick]) -> Result<Vec<TitleKey>, (StatusCode, String)> {
    picks.iter().map(|Pick(id, v)| Ok((parse_id(id)?, *v))).collect()
}

#[derive(Deserialize)]
struct SelectionRequest {
    /// Every version to put in the library; the others are left out.
    chosen: Vec<Pick>,
    #[serde(default)]
    rebuild: bool,
}

/// Saves which versions of a library game's titles go into it, and rebuilds it when asked.
async fn save_selection(State(app): Shared, UrlPath(id): UrlPath<String>, Json(req): Json<SelectionRequest>) -> ApiResult {
    let id = parse_id(&id)?;
    let chosen = parse_picks(&req.chosen)?;
    let (name, selection) = {
        let lib = lock(&app.library);
        let g = lib.game(id).ok_or_else(|| bad("not in the library"))?;
        let mut s = Selection::default();
        for (t, v) in g.versions() {
            s.set(v, t, chosen.contains(&key(t)));
        }
        if !s.chosen(g).iter().any(|t| t.kind == cartwrite_core::scan::TitleKind::Base) {
            return Err(bad("keep the base game ticked: the library needs it to build the game"));
        }
        // Keep choices for versions that aren't in the library right now (their file may come back).
        let old = app.selection(id);
        let present: std::collections::HashSet<TitleKey> = g.titles.iter().chain(&g.superseded).map(key).collect();
        s.include.extend(old.include.iter().filter(|k| !present.contains(k)));
        s.exclude.extend(old.exclude.iter().filter(|k| !present.contains(k)));
        (g.name.clone(), s)
    };
    app.set_selection(id, selection).map_err(|e| bad(format!("couldn't save the choice: {e}")))?;
    lock(&app.library).rev += 1;
    if req.rebuild {
        let job = app.jobs.enqueue(JobKind::Apply { application_id: id }, format!("Rebuild {name}"));
        return Ok(Json(json!({ "job": job })));
    }
    ok()
}

async fn proposal_action(State(app): Shared, UrlPath((id, action)): UrlPath<(String, String)>) -> ApiResult {
    let id = parse_id(&id)?;
    let proposal = lock(&app.ingest).proposals.iter().find(|p| p.application_id == id).cloned();
    let p = proposal.ok_or_else(|| bad("nothing waiting for that game"))?;
    match action.as_str() {
        "apply" => {
            lock(&app.ingest).failed.remove(&id);
            app.jobs.enqueue(JobKind::Apply { application_id: id }, format!("Update {}", p.name));
        }
        // Older versions: keep them next to the newest, or use them instead of it, and rebuild.
        // Older versions: keep them next to the newest, or use them instead of it, and rebuild.
        "bundle" | "replace" => take_older(&app, &p, action == "replace").map_err(bad)?,
        "dismiss" => {
            lock(&app.ingest).dismissed.insert(id, p.files.clone());
        }
        "undismiss" => {
            lock(&app.ingest).dismissed.remove(&id);
        }
        "clear" => {
            let app2 = app.clone();
            tokio::task::spawn_blocking(move || clear_redundant(&app2, id)).await.ok();
        }
        _ => return Err(bad("unknown action")),
    }
    app.wake();
    ok()
}

#[derive(Deserialize)]
struct BrowseQuery {
    path: Option<PathBuf>,
}

async fn browse(State(app): Shared, Query(q): Query<BrowseQuery>) -> ApiResult {
    let Some(path) = q.path else {
        let roots: Vec<Value> = app
            .paths
            .roots
            .iter()
            .filter(|r| r.is_dir())
            .map(|r| json!({ "name": r.display().to_string(), "path": r, "dir": true }))
            .collect();
        return Ok(Json(json!({ "path": null, "parent": null, "entries": roots })));
    };
    let dir = confine(&path, &app.paths.roots).map_err(bad)?;
    let rd = std::fs::read_dir(&dir).map_err(|e| bad(format!("{}: {e}", dir.display())))?;
    let mut entries: Vec<(bool, String, Value)> = Vec::new();
    for e in rd.flatten() {
        let p = e.path();
        let name = e.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') {
            continue;
        }
        let Ok(md) = std::fs::metadata(&p) else { continue };
        if md.is_dir() {
            entries.push((false, name.to_lowercase(), json!({ "name": name, "path": p, "dir": true })));
        } else if is_supported(&p) {
            entries.push((true, name.to_lowercase(), json!({ "name": name, "path": p, "dir": false, "size": md.len() })));
        }
    }
    entries.sort_by(|a, b| (a.0, &a.1).cmp(&(b.0, &b.1)));
    let parent = dir.parent().filter(|p| confine(p, &app.paths.roots).is_ok());
    Ok(Json(json!({ "path": dir, "parent": parent, "entries": entries.into_iter().map(|e| e.2).collect::<Vec<_>>() })))
}

#[derive(Deserialize)]
struct InspectRequest {
    paths: Vec<PathBuf>,
}

async fn inspect(State(app): Shared, Json(req): Json<InspectRequest>) -> ApiResult {
    let keys = app.keys().ok_or_else(|| bad("no keys loaded"))?;
    let paths = req.paths.iter().map(|p| confine(p, &app.paths.roots)).collect::<Result<Vec<_>, _>>().map_err(bad)?;
    let app2 = app.clone();
    let (games, errors) = tokio::task::spawn_blocking(move || {
        let mut titles = Vec::new();
        let mut errors = Vec::new();
        for f in collect_files(&paths) {
            match app2.cache.scan(&f, &keys) {
                Ok(t) => titles.extend(t),
                Err(e) => errors.push(json!({ "file": f, "error": e })),
            }
        }
        let root = PathBuf::from("/");
        let games: Vec<GameView> =
            group(titles).iter().map(|g| GameView::new(g, &Selection::default(), &root)).collect();
        (games, errors)
    })
    .await
    .map_err(|e| bad(e.to_string()))?;
    Ok(Json(json!({ "games": games, "errors": errors })))
}

#[derive(Deserialize)]
struct JobRequest {
    /// `xci`, `nsp`, `nsps` or `extract`.
    action: String,
    paths: Vec<PathBuf>,
    application_id: String,
    /// Title ID and version of each title to use: the newest of each when not given.
    picks: Option<Vec<Pick>>,
    out_dir: PathBuf,
    #[serde(default)]
    with_dlc: bool,
}

async fn new_job(State(app): Shared, Json(req): Json<JobRequest>) -> ApiResult {
    let roots = &app.paths.roots;
    let inputs = req.paths.iter().map(|p| confine(p, roots)).collect::<Result<Vec<_>, _>>().map_err(bad)?;
    if inputs.is_empty() {
        return Err(bad("no files chosen"));
    }
    let out_dir = confine(&req.out_dir, roots).map_err(bad)?;
    let application_id = parse_id(&req.application_id)?;
    let picks = req.picks.as_deref().map(parse_picks).transpose()?;
    // Label the job with the game's name (the files were read when they were inspected).
    let keys = app.keys().ok_or_else(|| bad("no keys loaded"))?;
    let (app2, files) = (app.clone(), inputs.clone());
    let name = tokio::task::spawn_blocking(move || {
        let titles = collect_files(&files).iter().filter_map(|f| app2.cache.scan(f, &keys).ok()).flatten().collect();
        group(titles).into_iter().find(|g| g.application_id == application_id).map(|g| g.name)
    })
    .await
    .ok()
    .flatten()
    .unwrap_or_else(|| format!("{application_id:016X}"));
    let (kind, label) = match req.action.as_str() {
        "extract" => (
            JobKind::Extract { inputs, application_id, picks, with_dlc: req.with_dlc, out_dir },
            format!("Extract {name}"),
        ),
        a => {
            let format = match a {
                "xci" => OutFormat::Xci,
                "nup" => OutFormat::Nup,
                "nsps" => OutFormat::Nsps,
                _ => return Err(bad("unknown action")),
            };
            let what = match format {
                OutFormat::Xci => "XCI",
                OutFormat::Nup => "NUP",
                OutFormat::Nsps => "separate NSPs",
            };
            (JobKind::Build { inputs, application_id, picks, format, out_dir }, format!("{name} → {what}"))
        }
    };
    let job = app.jobs.enqueue(kind, label);
    Ok(Json(json!({ "job": job })))
}

async fn cancel_job(State(app): Shared, UrlPath(id): UrlPath<u64>) -> ApiResult {
    app.jobs.cancel(id);
    ok()
}

async fn clear_jobs(State(app): Shared) -> ApiResult {
    app.jobs.clear_finished();
    ok()
}
