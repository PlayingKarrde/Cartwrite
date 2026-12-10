//! Cartwrite as a server with a web UI, for running in Docker (e.g. on Unraid).
//!
//! It keeps a library folder of Switch games up to date: base games, updates and DLC put in the ingest
//! folder are merged into the library in the chosen format (XCI, NSP, or a folder of NSPs per game).
//! The web UI also offers the desktop app's conversions for any file in the folders it can see.
//!
//! Environment:
//!   CARTWRITE_CONFIG   settings and prod.keys (default /config)
//!   CARTWRITE_LIBRARY  the library (default /library)
//!   CARTWRITE_INGEST   the folder watched for new content (default /ingest)
//!   CARTWRITE_ROOTS    more folders the web UI may use, separated by ':' (default /data if present)
//!   CARTWRITE_PORT     web UI port (default 8080)

mod fsutil;
mod ingest;
mod jobs;
mod library;
mod settings;
mod state;
mod web;

#[cfg(test)]
mod tests;

use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::fsutil::{now_secs, parse_day};
use crate::settings::Paths;
use crate::state::{lock, App};

#[tokio::main]
async fn main() {
    let paths = Paths::from_env();
    for dir in [&paths.config, &paths.library, &paths.ingest] {
        if let Err(e) = std::fs::create_dir_all(dir) {
            eprintln!("can't create {}: {e}", dir.display());
        }
    }
    let app = App::new(paths);
    app.info(format!(
        "Cartwrite server {} — library {}, ingest {}",
        env!("CARGO_PKG_VERSION"),
        app.paths.library.display(),
        app.paths.ingest.display()
    ));

    remove_unfinished(&app);

    let worker_app = app.clone();
    std::thread::Builder::new().name("jobs".into()).spawn(move || jobs::worker(worker_app)).expect("start job thread");
    let scan_app = app.clone();
    std::thread::Builder::new().name("scanner".into()).spawn(move || scanner(scan_app)).expect("start scanner");

    let port: u16 = std::env::var("CARTWRITE_PORT").ok().and_then(|p| p.parse().ok()).unwrap_or(8080);
    let listener = tokio::net::TcpListener::bind(("0.0.0.0", port)).await.unwrap_or_else(|e| {
        eprintln!("can't listen on port {port}: {e}");
        std::process::exit(1);
    });
    app.info(format!("Web UI on port {port}"));
    axum::serve(listener, web::router(app.clone())).with_graceful_shutdown(shutdown_signal()).await.expect("web server");

    // Stop a running build so it removes its unfinished file, rather than being killed halfway.
    app.info("Shutting down");
    app.jobs.cancel_all();
    let deadline = Instant::now() + Duration::from_secs(8);
    while app.jobs.running() && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// Ctrl-C, or SIGTERM from `docker stop`. As PID 1 in a container the default SIGTERM action does nothing.
async fn shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        let mut term = signal(SignalKind::terminate()).expect("SIGTERM handler");
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = term.recv() => {}
        }
    }
    #[cfg(not(unix))]
    let _ = tokio::signal::ctrl_c().await;
}

/// `name.xci.part`, `name.nsp.part` or `name.xc0.part` (a part of a split XCI), in lowercase.
fn is_unfinished_output(name: &str) -> bool {
    let Some(stem) = name.strip_suffix(".part") else { return false };
    let ext = stem.rsplit_once('.').map_or("", |(_, e)| e);
    ext == "xci" || ext == "nsp" || ext.strip_prefix("xc").is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
}

/// Removes unfinished output (`.xci.part`, `.nsp.part`, …) left in the library by a build that was
/// killed. Only in the library: in the ingest folder a `.part` file may be a download in progress.
fn remove_unfinished(app: &App) {
    let mut stack = vec![app.paths.library.clone()];
    while let Some(dir) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&dir) else { continue };
        for e in rd.flatten() {
            let p = e.path();
            let name = e.file_name().to_string_lossy().to_ascii_lowercase();
            if p.is_dir() {
                if !name.starts_with('.') {
                    stack.push(p);
                }
            } else if is_unfinished_output(&name) {
                match std::fs::remove_file(&p) {
                    Ok(()) => app.info(format!("Removed unfinished file {}", p.display())),
                    Err(err) => app.warn(format!("Couldn't remove unfinished file {}: {err}", p.display())),
                }
            }
        }
    }
}

/// Reads the library when needed, checks the ingest folder, and empties old trash, forever.
fn scanner(app: Arc<App>) {
    let mut last_trash_check: Option<Instant> = None;
    loop {
        if lock(&app.library).dirty {
            library::rescan(&app);
        }
        ingest::poll(&app);
        if last_trash_check.is_none_or(|t| t.elapsed() > Duration::from_secs(3600)) {
            empty_trash(&app);
            last_trash_check = Some(Instant::now());
        }
        let poll = app.settings().poll_secs;
        app.sleep(Duration::from_secs(poll));
    }
}

/// Deletes trash folders (named by date) older than the setting allows.
fn empty_trash(app: &App) {
    let keep_days = i64::from(app.settings().trash_days);
    let today = (now_secs() / 86_400) as i64;
    let Ok(rd) = std::fs::read_dir(app.paths.trash()) else { return };
    for e in rd.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        if let Some(day) = parse_day(&name) {
            if today - day > keep_days {
                match std::fs::remove_dir_all(e.path()) {
                    Ok(()) => app.info(format!("Emptied trash from {name}")),
                    Err(err) => app.error(format!("Couldn't empty trash from {name}: {err}")),
                }
            }
        }
    }
}
