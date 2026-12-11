//! Settings saved in `<config>/settings.json`, and the folders the server works in.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// How each game is stored in the library.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LibraryFormat {
    /// One XCI per game holding the base game, its update and DLC.
    Xci,
    /// One NUP per game: the game's decrypted files, with the update applied and each DLC, for emulators.
    /// A game in a NUP can take new DLC, but a new update needs the base game's NSP or XCI again.
    Nup,
    /// A folder per game with the base game, the update and each DLC in an NSP of its own.
    NspFolder,
}

/// What happens to a library file once a new one has replaced it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OldFiles {
    /// Moved to `<library>/.cartwrite-trash/<date>/` and deleted after `trash_days`.
    Trash,
    Delete,
}

/// What happens to a file in the ingest folder once its content is in the library.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IngestDone {
    /// Moved to `<ingest>/_processed/`.
    Move,
    Delete,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub library_format: LibraryFormat,
    /// Apply what turns up in the ingest folder without asking first.
    pub auto_apply: bool,
    /// Lower RequiredSystemVersion to the first firmware with the content's master key.
    pub patch_rsv: bool,
    pub include_deltas: bool,
    /// Split XCIs into 4 GB parts.
    pub split_fat32: bool,
    /// Compress the files in a NUP with zstd.
    pub nup_compress: bool,
    pub old_files: OldFiles,
    pub trash_days: u32,
    pub ingest_done: IngestDone,
    /// A file in the ingest folder is only picked up once its size and modified time have stayed the
    /// same for this long, so files that are still being copied or downloaded are left alone.
    pub stable_secs: u64,
    /// How often the ingest folder is checked.
    pub poll_secs: u64,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            library_format: LibraryFormat::Xci,
            auto_apply: true,
            patch_rsv: true,
            include_deltas: false,
            split_fat32: false,
            nup_compress: true,
            old_files: OldFiles::Trash,
            trash_days: 14,
            ingest_done: IngestDone::Move,
            stable_secs: 30,
            poll_secs: 30,
        }
    }
}

impl Settings {
    pub fn load(path: &Path) -> Self {
        std::fs::read_to_string(path).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default()
    }

    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, serde_json::to_vec_pretty(self).expect("settings serialize"))?;
        std::fs::rename(tmp, path)
    }

    /// Keeps values in a range that can't stall or hammer the server.
    pub fn clamp(&mut self) {
        self.poll_secs = self.poll_secs.clamp(5, 3600);
        self.stable_secs = self.stable_secs.min(3600);
        self.trash_days = self.trash_days.min(365);
    }
}

/// The folders the server uses, from the environment.
#[derive(Clone, Debug, Serialize)]
pub struct Paths {
    pub config: PathBuf,
    pub library: PathBuf,
    pub ingest: PathBuf,
    /// Every folder the web UI may browse, read from and write to: the library, the ingest folder and
    /// any extra folders from `CARTWRITE_ROOTS`.
    pub roots: Vec<PathBuf>,
}

impl Paths {
    pub fn from_env() -> Self {
        let var = |name: &str, default: &str| PathBuf::from(std::env::var(name).unwrap_or_else(|_| default.into()));
        let config = var("CARTWRITE_CONFIG", "/config");
        let library = var("CARTWRITE_LIBRARY", "/library");
        let ingest = var("CARTWRITE_INGEST", "/ingest");
        let mut roots = vec![library.clone(), ingest.clone()];
        match std::env::var("CARTWRITE_ROOTS") {
            Ok(v) => roots.extend(v.split(':').filter(|s| !s.is_empty()).map(PathBuf::from)),
            Err(_) if Path::new("/data").is_dir() => roots.push("/data".into()),
            Err(_) => {}
        }
        Self { config, library, ingest, roots }
    }

    pub fn settings_file(&self) -> PathBuf {
        self.config.join("settings.json")
    }

    pub fn selections_file(&self) -> PathBuf {
        self.config.join("selections.json")
    }

    pub fn keys_file(&self) -> PathBuf {
        self.config.join("prod.keys")
    }

    pub fn trash(&self) -> PathBuf {
        self.library.join(TRASH_DIR)
    }

    pub fn processed(&self) -> PathBuf {
        self.ingest.join(PROCESSED_DIR)
    }
}

pub const TRASH_DIR: &str = ".cartwrite-trash";
pub const PROCESSED_DIR: &str = "_processed";
pub const FAILED_DIR: &str = "_failed";
