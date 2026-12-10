//! File helpers: walking folders, moving files aside, dates, and keeping paths inside the roots.

use std::path::{Component, Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use cartwrite_core::scan::is_supported;

/// Every supported file under `dir`, sorted, skipping folders for which `skip_dir` is true.
pub fn walk(dir: &Path, skip_dir: &dyn Fn(&Path) -> bool) -> Vec<PathBuf> {
    let mut out = Vec::new();
    walk_into(dir, skip_dir, &mut out);
    out
}

fn walk_into(dir: &Path, skip_dir: &dyn Fn(&Path) -> bool, out: &mut Vec<PathBuf>) {
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    let mut entries: Vec<PathBuf> = rd.filter_map(|e| e.ok().map(|e| e.path())).collect();
    entries.sort();
    for p in entries {
        if p.is_dir() {
            if !skip_dir(&p) {
                walk_into(&p, skip_dir, out);
            }
        } else if is_supported(&p) {
            out.push(p);
        }
    }
}

/// True for folders whose name starts with `.`, which the server never looks into.
pub fn is_hidden(p: &Path) -> bool {
    p.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with('.'))
}

pub fn now_secs() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

pub fn secs(t: SystemTime) -> u64 {
    t.duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// Today's date as `YYYY-MM-DD` (UTC).
pub fn today() -> String {
    let (y, m, d) = civil_from_days((now_secs() / 86_400) as i64);
    format!("{y:04}-{m:02}-{d:02}")
}

/// Days since 1970-01-01 for a `YYYY-MM-DD` string.
pub fn parse_day(s: &str) -> Option<i64> {
    let mut it = s.splitn(3, '-');
    let y: i64 = it.next()?.parse().ok()?;
    let m: i64 = it.next()?.parse().ok()?;
    let d: i64 = it.next()?.parse().ok()?;
    if !(1..=12).contains(&m) || !(1..=31).contains(&d) {
        return None;
    }
    Some(days_from_civil(y, m, d))
}

// Howard Hinnant's date algorithms.
fn civil_from_days(z: i64) -> (i64, i64, i64) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (yoe + era * 400 + i64::from(m <= 2), m, d)
}

fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let mp = if m > 2 { m - 3 } else { m + 9 };
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// Moves `file` into `dest_dir`, keeping its path relative to `base` when it's inside it, and picking
/// a free name if something is already there. Returns where it went.
pub fn move_aside(file: &Path, base: &Path, dest_dir: &Path) -> std::io::Result<PathBuf> {
    let rel = file.strip_prefix(base).ok().map(Path::to_path_buf).unwrap_or_else(|| file.file_name().unwrap().into());
    let mut dest = dest_dir.join(rel);
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let stem = dest.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    let ext = dest.extension().map(|s| s.to_string_lossy().into_owned());
    let mut n = 1;
    while dest.exists() {
        let name = match &ext {
            Some(e) => format!("{stem} ({n}).{e}"),
            None => format!("{stem} ({n})"),
        };
        dest.set_file_name(name);
        n += 1;
    }
    std::fs::rename(file, &dest)?;
    Ok(dest)
}

/// Removes the folders between `file`'s old place and `stop` that are now empty.
pub fn remove_empty_parents(file: &Path, stop: &Path) {
    let mut dir = file.parent();
    while let Some(d) = dir {
        if d == stop || !d.starts_with(stop) || std::fs::remove_dir(d).is_err() {
            break;
        }
        dir = d.parent();
    }
}

/// Resolves `p` and checks it lies inside one of `roots`. `p` itself need not exist (for output
/// folders), but `..` is not allowed.
pub fn confine(p: &Path, roots: &[PathBuf]) -> Result<PathBuf, String> {
    if !p.is_absolute() || p.components().any(|c| matches!(c, Component::ParentDir)) {
        return Err(format!("{} is not an absolute path", p.display()));
    }
    // Resolve the part that exists, so a symlink can't lead outside the roots.
    let mut existing = p.to_path_buf();
    let mut rest = Vec::new();
    while !existing.exists() {
        let Some(name) = existing.file_name() else { break };
        rest.push(name.to_owned());
        existing.pop();
    }
    let mut resolved = existing.canonicalize().map_err(|e| format!("{}: {e}", existing.display()))?;
    for name in rest.into_iter().rev() {
        resolved.push(name);
    }
    let inside = roots.iter().filter_map(|r| r.canonicalize().ok()).any(|r| resolved.starts_with(r));
    if inside {
        Ok(resolved)
    } else {
        Err(format!("{} is outside the folders this server may use", p.display()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dates_round_trip() {
        assert_eq!(civil_from_days(0), (1970, 1, 1));
        assert_eq!(parse_day("2026-12-10"), Some(20_797));
        assert_eq!(civil_from_days(20_797), (2026, 12, 10));
        assert_eq!(parse_day("2024-02-29").map(civil_from_days), Some((2024, 2, 29)));
        assert_eq!(parse_day("nope"), None);
    }

    #[test]
    fn confine_rejects_escapes() {
        let root = std::env::temp_dir().join(format!("cw-confine-{}", std::process::id()));
        std::fs::create_dir_all(root.join("a")).unwrap();
        let roots = vec![root.clone()];
        assert!(confine(&root.join("a/new/file.xci"), &roots).is_ok());
        assert!(confine(&root.join("a/../../etc"), &roots).is_err());
        assert!(confine(Path::new("/etc/passwd"), &roots).is_err());
        assert!(confine(Path::new("relative"), &roots).is_err());
        std::fs::remove_dir_all(&root).unwrap();
    }
}
