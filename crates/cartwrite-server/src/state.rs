//! Shared server state: settings, keys, the scan cache and the activity log.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, SystemTime};

use cartwrite_core::plan::Selection;
use cartwrite_core::scan::{scan_file, Title};
use cartwrite_core::Keys;
use serde::Serialize;

use crate::fsutil::now_secs;
use crate::ingest::Ingest;
use crate::jobs::Jobs;
use crate::library::Library;
use crate::settings::{Paths, Settings};

pub struct App {
    pub paths: Paths,
    pub settings: Mutex<Settings>,
    pub keys: Mutex<KeysState>,
    pub cache: ScanCache,
    pub library: Mutex<Library>,
    pub ingest: Mutex<Ingest>,
    pub jobs: Jobs,
    /// Which versions of each game's titles go into the library, where the user changed it from the
    /// newest of each. Saved in `<config>/selections.json`.
    selections: Mutex<BTreeMap<u64, Selection>>,
    events: Mutex<VecDeque<Event>>,
    /// Set to wake the scanner thread before its next poll is due.
    wake: (Mutex<bool>, Condvar),
}

#[derive(Default, Serialize)]
pub struct KeysState {
    #[serde(skip)]
    pub keys: Option<Arc<Keys>>,
    pub path: Option<PathBuf>,
    pub error: Option<String>,
}

#[derive(Clone, Serialize)]
pub struct Event {
    pub time: u64,
    pub level: &'static str,
    pub message: String,
}

/// Locks a mutex, carrying on if a thread panicked while holding it (the data is plain state).
pub fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl App {
    pub fn new(paths: Paths) -> Arc<Self> {
        let settings = Settings::load(&paths.settings_file());
        let selections = load_selections(&paths.selections_file());
        let app = Arc::new(Self {
            paths,
            settings: Mutex::new(settings),
            keys: Mutex::new(KeysState::default()),
            cache: ScanCache::default(),
            library: Mutex::new(Library::default()),
            ingest: Mutex::new(Ingest::default()),
            jobs: Jobs::default(),
            selections: Mutex::new(selections),
            events: Mutex::new(VecDeque::new()),
            wake: (Mutex::new(false), Condvar::new()),
        });
        app.load_keys();
        app
    }

    pub fn settings(&self) -> Settings {
        lock(&self.settings).clone()
    }

    /// Which versions of the game's titles go into the library.
    pub fn selection(&self, application_id: u64) -> Selection {
        lock(&self.selections).get(&application_id).cloned().unwrap_or_default()
    }

    pub fn set_selection(&self, application_id: u64, selection: Selection) -> std::io::Result<()> {
        let mut all = lock(&self.selections);
        if selection.is_default() {
            all.remove(&application_id);
        } else {
            all.insert(application_id, selection);
        }
        let file: BTreeMap<String, &Selection> = all.iter().map(|(id, s)| (format!("{id:016X}"), s)).collect();
        let path = self.paths.selections_file();
        std::fs::create_dir_all(&self.paths.config)?;
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, serde_json::to_vec_pretty(&file).expect("selections serialize"))?;
        std::fs::rename(tmp, path)
    }

    pub fn keys(&self) -> Option<Arc<Keys>> {
        lock(&self.keys).keys.clone()
    }

    /// Loads `prod.keys` from the config folder, or else from the usual places.
    pub fn load_keys(&self) {
        let path = Some(self.paths.keys_file()).filter(|p| p.is_file()).or_else(Keys::find_default);
        let state = match path {
            None => KeysState {
                keys: None,
                path: None,
                error: Some(format!("No prod.keys found. Put it in {} or upload it in Settings.", self.paths.config.display())),
            },
            Some(p) => match Keys::load(&p) {
                Ok(k) => KeysState { keys: Some(Arc::new(k)), path: Some(p), error: None },
                Err(e) => KeysState { keys: None, path: Some(p), error: Some(e.to_string()) },
            },
        };
        match &state.error {
            None => self.info(format!("Loaded keys from {}", state.path.as_ref().unwrap().display())),
            Some(e) => self.warn(e.clone()),
        }
        *lock(&self.keys) = state;
        // Anything read with other keys (or none) has to be read again.
        self.cache.clear();
        lock(&self.library).dirty = true;
        lock(&self.ingest).forget_scans();
        self.wake();
    }

    pub fn info(&self, message: impl Into<String>) {
        self.event("info", message.into());
    }

    pub fn warn(&self, message: impl Into<String>) {
        self.event("warn", message.into());
    }

    pub fn error(&self, message: impl Into<String>) {
        self.event("error", message.into());
    }

    fn event(&self, level: &'static str, message: String) {
        eprintln!("[{level}] {message}");
        let mut ev = lock(&self.events);
        ev.push_back(Event { time: now_secs(), level, message });
        while ev.len() > 500 {
            ev.pop_front();
        }
    }

    pub fn events(&self) -> Vec<Event> {
        lock(&self.events).iter().cloned().collect()
    }

    /// Wakes the scanner thread so it rescans now.
    pub fn wake(&self) {
        *lock(&self.wake.0) = true;
        self.wake.1.notify_all();
    }

    /// Waits until [`wake`](Self::wake) is called or `timeout` passes.
    pub fn sleep(&self, timeout: Duration) {
        let guard = lock(&self.wake.0);
        let (mut woken, _) =
            self.wake.1.wait_timeout_while(guard, timeout, |w| !*w).unwrap_or_else(|e| e.into_inner());
        *woken = false;
    }
}

fn load_selections(path: &Path) -> BTreeMap<u64, Selection> {
    let file: BTreeMap<String, Selection> =
        std::fs::read_to_string(path).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default();
    file.into_iter().filter_map(|(id, s)| Some((u64::from_str_radix(&id, 16).ok()?, s))).collect()
}

/// Remembers what each file holds, so unchanged files aren't read again.
#[derive(Default)]
pub struct ScanCache {
    map: Mutex<HashMap<PathBuf, CacheEntry>>,
}

struct CacheEntry {
    size: u64,
    mtime: Option<SystemTime>,
    result: Result<Vec<Title>, String>,
}

impl ScanCache {
    pub fn scan(&self, path: &Path, keys: &Keys) -> Result<Vec<Title>, String> {
        let md = std::fs::metadata(path).map_err(|e| e.to_string())?;
        let (size, mtime) = (md.len(), md.modified().ok());
        if let Some(e) = lock(&self.map).get(path) {
            if e.size == size && e.mtime == mtime {
                return e.result.clone();
            }
        }
        let result = match catch_unwind(AssertUnwindSafe(|| scan_file(path, keys))) {
            Ok(r) => r.map_err(|e| e.to_string()),
            Err(_) => Err("couldn't read this file (the reader crashed on it)".into()),
        };
        // Failures aren't kept: a file read while it was still being copied may well read fine later.
        if result.is_ok() {
            lock(&self.map).insert(path.to_path_buf(), CacheEntry { size, mtime, result: result.clone() });
        }
        result
    }

    pub fn clear(&self) {
        lock(&self.map).clear();
    }

    /// Drops entries for files that are gone.
    pub fn prune(&self) {
        lock(&self.map).retain(|p, _| p.exists());
    }
}
