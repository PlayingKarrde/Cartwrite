//! Writes (and reads back) NUP files: a container for a game's decrypted files, from the public draft
//! "NUP - NX Package Format" 1.0 (<https://github.com/a55uka/nup>, `SPEC.md`).
//!
//! A NUP holds packages, each with its own tree of files:
//!
//! ```text
//! package 0  base game         exefs/, romfs/ (and program<N>/... for further programs)
//! package 1  update            the game with the update applied: the update's exefs, the patched romfs
//! package 2… DLC               romfs/, with the DLC's update applied
//! ```
//!
//! Every file is stored once per distinct content (a file the update doesn't change is shared by the base and
//! update packages), as one zstd frame or as it is, with a SHA-256 of its bytes and of the table of contents. The
//! update package holds the whole patched game rather than only what changed, the same as the NUP made by Game
//! Format Converter Enhanced, so a reader that only looks at the newest package still gets a complete game.
//!
//! Files are read straight out of the NCAs (decrypted with the user's keys, update patches applied the way
//! [`crate::extract`] does it), so no unpacked copy of the game is written to disk. NSZ/XCZ input is restored to
//! whole NCAs in `<out>.cartwrite-tmp` first, the same as when extracting.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs::{self, File};
use std::io::{self, BufWriter, Read, Seek, SeekFrom, Write};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use sha2::{Digest, Sha256};

use crate::build::Progress;
use crate::container::{ContainerKind, Entry};
use crate::error::{fmt_err, Error, Result};
use crate::extract::{
    add_dlc_parts, check_cancel, check_dlc_updates, dlc_path, finish_outputs, in_part, list, plan_parts,
    prepare_outputs, sibling_path, temp_path, with_part_data, ExtractOptions, Listing, NczCache, Part,
};
use crate::keys::Keys;
use crate::nacp::Nacp;
use crate::scan::{NcaRef, Title, TitleKind};
use crate::storage::Storage;

pub const MAGIC: &[u8; 4] = b"NUP\x01";
const TOC_MAGIC: &[u8; 4] = b"TOC\x01";
const SUPERBLOCK_SIZE: u64 = 0x80;
const PACKAGE_SIZE: usize = 0x40;
const DIR_SIZE: usize = 0x18;
const FILE_SIZE: usize = 0x50;
const NONE: u32 = u32::MAX;

pub const KIND_BASE: u8 = 0;
pub const KIND_UPDATE: u8 = 1;
pub const KIND_ADDON: u8 = 2;

pub const CODEC_RAW: u8 = 0;
pub const CODEC_ZSTD: u8 = 1;

/// Meta block record types (spec §5).
pub const META_NPDM: u16 = 1;
pub const META_NACP: u16 = 2;
pub const META_ICON: u16 = 3;
pub const META_DISPLAY_VERSION: u16 = 4;
pub const META_TITLE_NAME: u16 = 5;
pub const META_PUBLISHER: u16 = 6;
pub const META_BUILD_ID: u16 = 7;

/// Files larger than this are stored as they are even when compressing: Eglantine, the one emulator a NUP is
/// known to load in, unpacks large compressed files into a temporary folder, and Game Format Converter Enhanced
/// stores them raw for that reason.
pub const RAW_OVER: u64 = 256 << 20;

const COPY_BUF: usize = 4 << 20;

#[derive(Clone, Debug)]
pub struct NupOptions {
    /// Compress files with zstd. Off, every file is stored as it is, so a reader can take any part of a file
    /// straight from the NUP (the file is bigger).
    pub compress: bool,
    /// zstd level (the spec's default is 3).
    pub level: i32,
}

impl Default for NupOptions {
    fn default() -> Self {
        Self { compress: true, level: 3 }
    }
}

/// One package to write: its record fields and the parts its files come from.
struct Package<'a> {
    title_id: u64,
    version: u32,
    kind: u8,
    /// Indexes into the parts list.
    parts: Range<usize>,
    /// The title the package's meta block describes.
    title: &'a Title,
    meta: Vec<u8>,
    /// For a package copied from another NUP: that NUP (an index into the open NUPs) and its package there.
    copy: Option<(usize, usize)>,
}

/// One file of the NUP, in write order.
struct FileItem {
    package: usize,
    path: Vec<String>,
    size: u64,
    src: FileSrc,
}

#[derive(Clone, Copy)]
enum FileSrc {
    /// Read from a part's data at this offset.
    Part { part: usize, offset: u64 },
    /// Copied as it is stored in an open NUP: its index there, and the file's index in it.
    Copy { nup: usize, file: usize },
}

/// Where a file's bytes are in a part's data.
#[derive(Clone, Copy)]
struct Span {
    offset: u64,
    size: u64,
}

/// Where a file's bytes are stored.
#[derive(Clone, Copy)]
struct Extent {
    offset: u64,
    size: u64,
    codec: u8,
}

/// Packs the selected titles of one game into the NUP file `out`: the base game, the update (applied to the
/// game) and each DLC (with its DLC update applied). Needs the base game. Returns the file written.
pub fn build_nup(
    keys: &Keys,
    titles: &[&Title],
    out: &Path,
    opts: &NupOptions,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(Progress),
) -> Result<Vec<PathBuf>> {
    // The NUPs that packages are copied from.
    let mut nup_paths: Vec<PathBuf> = Vec::new();
    for t in titles.iter().filter(|t| t.from_nup()) {
        if !nup_paths.contains(&t.source) {
            nup_paths.push(t.source.as_ref().clone());
        }
    }
    let mut nups = nup_paths.iter().map(|p| Nup::open(p)).collect::<Result<Vec<_>>>()?;
    let (parts, mut packages) = plan(keys, titles, &nup_paths)?;
    for pkg in &mut packages {
        if let Some((n, p)) = pkg.copy {
            pkg.meta = nups[n].meta_bytes(p)?;
        }
    }
    if let Some(dir) = out.parent().filter(|d| !d.as_os_str().is_empty()) {
        fs::create_dir_all(dir).map_err(|e| Error::File { path: dir.to_path_buf(), source: e })?;
    }
    let partial = sibling_path(out, ".partial");
    let temp = temp_path(out);
    if temp.exists() {
        fs::remove_dir_all(&temp)?;
    }
    let mut cache = NczCache::new(temp.clone());
    let result = (|| {
        let mut listings = Vec::with_capacity(parts.len());
        for p in &parts {
            check_cancel(cancel)?;
            cache.restore_all(p.source.ncas(), cancel, &mut *progress).map_err(|e| in_part(e, p))?;
            let listing = with_part_data(keys, &cache, &p.source, |s| list(s, p.fs_type));
            listings.push(listing.map_err(|e| in_part(e, p))?);
        }
        let ctx = Ctx { keys, cache: &cache, parts: &parts, listings: &listings };
        for i in 0..packages.len() {
            if packages[i].copy.is_none() {
                packages[i].meta = meta_block(&ctx, &packages, i)?;
            }
        }
        write_nup(&ctx, &mut nups, &packages, &partial, opts, cancel, progress)
    })();
    let _ = fs::remove_dir_all(&temp);
    if let Err(e) = result {
        let _ = fs::remove_file(&partial);
        return Err(e);
    }
    fs::rename(&partial, out).map_err(|e| Error::File { path: out.to_path_buf(), source: e })?;
    Ok(vec![out.to_path_buf()])
}

/// The packages of a NUP and the NCA sections they read. A title read from a NUP (one of `nup_paths`) is copied
/// from it as it is; the others are read from their NCAs.
fn plan<'a>(keys: &Keys, titles: &[&'a Title], nup_paths: &[PathBuf]) -> Result<(Vec<Part<'a>>, Vec<Package<'a>>)> {
    let Some(base) = titles.iter().copied().find(|t| t.kind == TitleKind::Base) else {
        return Err(Error::Unsupported("a NUP needs the base game, and none is selected".into()));
    };
    let update = titles.iter().copied().find(|t| t.kind == TitleKind::Update);
    let opts = ExtractOptions::default();
    let mut parts = Vec::new();
    let mut packages = Vec::new();
    let copy_of =
        |t: &Title| t.nup_package.map(|p| (nup_paths.iter().position(|n| n == t.source.as_ref()).expect("opened"), p));
    let mut add = |parts: &mut Vec<Part<'a>>, new: Vec<Part<'a>>, title: &'a Title, kind: u8, version: u32| {
        let start = parts.len();
        parts.extend(new);
        let title_id = if kind == KIND_ADDON { title.title_id } else { title.application_id };
        let copy = copy_of(title);
        packages.push(Package { title_id, version, kind, parts: start..parts.len(), title, meta: Vec::new(), copy });
    };
    let new_parts =
        |t: &[&'a Title]| if t.iter().any(|t| t.from_nup()) { Ok(Vec::new()) } else { plan_parts(keys, t, &opts) };
    add(&mut parts, new_parts(&[base])?, base, KIND_BASE, base.version);
    if let Some(u) = update {
        if base.from_nup() && !u.from_nup() {
            return Err(Error::Unsupported(format!(
                "the update in {} can't be applied to the game in {}: a NUP holds the game's files, not the NCAs an \
                 update patches. Make the NUP from the game's NSP or XCI instead",
                file_name(&u.source),
                file_name(&base.source)
            )));
        }
        let new = if u.from_nup() { Vec::new() } else { plan_parts(keys, &[base, u], &opts)? };
        add(&mut parts, new, u, KIND_UPDATE, u.version);
    }
    check_dlc_updates(titles)?;
    for dlc in titles.iter().copied().filter(|t| t.kind == TitleKind::Dlc) {
        if dlc.from_nup() {
            if let Some(u) = titles.iter().find(|t| t.kind == TitleKind::DlcUpdate && t.data_id == Some(dlc.title_id)) {
                return Err(Error::Unsupported(format!(
                    "the DLC update in {} can't be applied to the DLC {:016X} in {}, which holds its files rather \
                     than its NCAs",
                    file_name(&u.source),
                    dlc.title_id,
                    file_name(&dlc.source)
                )));
            }
            add(&mut parts, Vec::new(), dlc, KIND_ADDON, dlc.version);
            continue;
        }
        let mut new = Vec::new();
        let dlc_update = add_dlc_parts(keys, &mut new, titles, dlc, Path::new(""))?;
        let version = dlc_update.map_or(dlc.version, |u| u.version.max(dlc.version));
        add(&mut parts, new, dlc, KIND_ADDON, version);
    }
    Ok((parts, packages))
}

fn file_name(p: &Path) -> String {
    p.file_name().unwrap_or_default().to_string_lossy().into_owned()
}

/// What the writer reads from.
struct Ctx<'c, 'a> {
    keys: &'c Keys,
    cache: &'c NczCache,
    parts: &'c [Part<'a>],
    listings: &'c [Listing],
}

impl Ctx<'_, '_> {
    /// Path components of a part's folder (`exefs`, `program1/romfs`, `control`, ...).
    fn dest(&self, part: usize) -> Vec<String> {
        self.parts[part].dest.iter().map(|c| c.to_string_lossy().into_owned()).collect()
    }

    /// True for the parts that go into a package's tree: its programs' exefs and romfs. Logo and control data
    /// are left out of the tree; the control data goes into the meta block.
    fn in_tree(&self, part: usize) -> bool {
        matches!(self.dest(part).last().map(String::as_str), Some("exefs" | "romfs"))
    }

    /// Reads a whole file named `name` from the part at `dest` (`["exefs"]`, `["control"]`) of a package.
    fn read_named(&self, pkg: &Package, dest: &[&str], name: &str, limit: u64) -> Result<Option<Vec<u8>>> {
        for i in pkg.parts.clone() {
            if self.dest(i) != dest {
                continue;
            }
            let found = match &self.listings[i] {
                Listing::Pfs0(entries) => entries.iter().find(|e| e.name == name).map(|e| (e.offset, e.size)),
                Listing::Romfs(tree) => tree.files.iter().find(|f| f.path == [name]).map(|f| (f.offset, f.size)),
            };
            let Some((offset, size)) = found else { continue };
            let size = size.min(limit);
            let p = &self.parts[i];
            let data = with_part_data(self.keys, self.cache, &p.source, |s| {
                let mut buf = vec![0u8; size as usize];
                s.read(offset, &mut buf)?;
                Ok(buf)
            });
            return data.map(Some).map_err(|e| in_part(e, p));
        }
        Ok(None)
    }
}

/// The meta block of package `i` (spec §5): the program's main.npdm and build id, its display version, and for
/// the base package the game's control data, icon, name and publisher (the update's when there is one).
fn meta_block(ctx: &Ctx, packages: &[Package], i: usize) -> Result<Vec<u8>> {
    let pkg = &packages[i];
    let mut out = Vec::new();
    let mut tlv = |ty: u16, data: &[u8]| {
        out.extend_from_slice(&ty.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out.extend_from_slice(data);
    };
    if let Some(npdm) = ctx.read_named(pkg, &["exefs"], "main.npdm", 1 << 20)? {
        tlv(META_NPDM, &npdm);
    }
    if pkg.kind == KIND_BASE {
        let newest = packages.iter().find(|p| p.kind == KIND_UPDATE).unwrap_or(pkg);
        let nacp = match ctx.read_named(newest, &["control"], "control.nacp", 1 << 20)? {
            Some(n) => Some(n),
            None => ctx.read_named(pkg, &["control"], "control.nacp", 1 << 20)?,
        };
        if let Some(nacp) = nacp {
            tlv(META_NACP, &nacp);
        }
        if let Some(icon) = newest.title.icon.as_ref().or(pkg.title.icon.as_ref()) {
            tlv(META_ICON, icon);
        }
    }
    if let Some(v) = pkg.title.display_version() {
        tlv(META_DISPLAY_VERSION, v.as_bytes());
    }
    if pkg.kind == KIND_BASE {
        let newest = packages.iter().find(|p| p.kind == KIND_UPDATE).unwrap_or(pkg);
        if let Some(n) = newest.title.nacp.as_ref().or(pkg.title.nacp.as_ref()) {
            if !n.title.is_empty() {
                tlv(META_TITLE_NAME, n.title.as_bytes());
            }
            if !n.publisher.is_empty() {
                tlv(META_PUBLISHER, n.publisher.as_bytes());
            }
        }
    }
    if let Some(main) = ctx.read_named(pkg, &["exefs"], "main", 0x60)? {
        if main.len() == 0x60 && matches!(&main[..4], b"NSO0" | b"NRO0") {
            tlv(META_BUILD_ID, &main[0x40..0x60]);
        }
    }
    Ok(out)
}

/// The table of contents without the file extents, which are only known once the files are written.
struct Layout {
    /// Per package: root, exefs and romfs directory indexes.
    package_dirs: Vec<(u32, u32, u32)>,
    /// (name offset, name length, first child, child count).
    dirs: Vec<[u32; 4]>,
    /// (name offset, name length) per file.
    file_names: Vec<(u32, u32)>,
    children: Vec<u32>,
    pool: Vec<u8>,
}

impl Layout {
    fn new(package_count: usize, files: &[FileItem], extra_dirs: &BTreeSet<(usize, Vec<String>)>) -> Self {
        // Every directory, roots and ancestors included, keyed by (package, path).
        let mut dirs: BTreeSet<(usize, Vec<String>)> = (0..package_count).map(|p| (p, Vec::new())).collect();
        let ancestors = |p: usize, path: &[String], dirs: &mut BTreeSet<(usize, Vec<String>)>| {
            for k in 1..=path.len() {
                dirs.insert((p, path[..k].to_vec()));
            }
        };
        for (p, path) in extra_dirs {
            ancestors(*p, path, &mut dirs);
        }
        for f in files {
            ancestors(f.package, &f.path[..f.path.len() - 1], &mut dirs);
        }
        let order: Vec<(usize, Vec<String>)> = dirs.into_iter().collect();
        let index: HashMap<&(usize, Vec<String>), u32> = order.iter().enumerate().map(|(i, k)| (k, i as u32)).collect();
        let nd = order.len() as u32;

        // Each directory's children: (name, node id).
        let mut kids: Vec<Vec<(String, u32)>> = vec![Vec::new(); order.len()];
        for (k, i) in &index {
            if let Some((name, parent)) = k.1.split_last() {
                kids[index[&(k.0, parent.to_vec())] as usize].push((name.clone(), *i));
            }
        }
        for (fi, f) in files.iter().enumerate() {
            let (name, parent) = f.path.split_last().unwrap();
            kids[index[&(f.package, parent.to_vec())] as usize].push((name.clone(), nd + fi as u32));
        }

        let mut pool = Vec::new();
        let mut names: HashMap<String, (u32, u32)> = HashMap::new();
        let mut intern = |s: &str| {
            *names.entry(s.to_string()).or_insert_with(|| {
                let at = (pool.len() as u32, s.len() as u32);
                pool.extend_from_slice(s.as_bytes());
                at
            })
        };
        let mut dir_recs = Vec::with_capacity(order.len());
        let mut children = Vec::new();
        for (k, list) in order.iter().zip(&mut kids) {
            list.sort_by(|a, b| a.0.as_bytes().cmp(b.0.as_bytes()));
            let (no, nl) = intern(k.1.last().map_or("", String::as_str));
            dir_recs.push([no, nl, children.len() as u32, list.len() as u32]);
            children.extend(list.iter().map(|(_, id)| *id));
        }
        let file_names = files.iter().map(|f| intern(f.path.last().unwrap())).collect();
        let dir_of = |p: usize, name: &str| index.get(&(p, vec![name.to_string()])).copied().unwrap_or(NONE);
        let package_dirs =
            (0..package_count).map(|p| (index[&(p, Vec::new())], dir_of(p, "exefs"), dir_of(p, "romfs"))).collect();
        Self { package_dirs, dirs: dir_recs, file_names, children, pool }
    }

    fn header_size(&self) -> usize {
        0x30 + PACKAGE_SIZE * self.package_dirs.len() + DIR_SIZE * self.dirs.len() + FILE_SIZE * self.file_names.len()
    }

    fn pool_offset(&self) -> usize {
        self.header_size() + 4 * self.children.len()
    }

    /// The pool carries the padding that makes the table end on a 16-byte boundary.
    fn pool_size(&self) -> usize {
        (self.pool_offset() + self.pool.len()).next_multiple_of(16) - self.pool_offset()
    }

    fn toc_size(&self) -> usize {
        self.pool_offset() + self.pool_size()
    }

    fn toc(&self, packages: &[Package], metas: &[(u64, u32)], files: &[FileItem], extents: &[FileExtent]) -> Vec<u8> {
        let mut t = Vec::with_capacity(self.toc_size());
        t.extend_from_slice(TOC_MAGIC);
        t.extend_from_slice(&(packages.len() as u32).to_le_bytes());
        t.extend_from_slice(&(self.dirs.len() as u64).to_le_bytes());
        t.extend_from_slice(&(self.file_names.len() as u64).to_le_bytes());
        t.extend_from_slice(&(self.pool_offset() as u64).to_le_bytes());
        t.extend_from_slice(&(self.pool_size() as u64).to_le_bytes());
        t.extend_from_slice(&0u64.to_le_bytes());
        for ((p, &(root, exefs, romfs)), &(meta_offset, meta_size)) in
            packages.iter().zip(&self.package_dirs).zip(metas)
        {
            let start = t.len();
            t.extend_from_slice(&p.title_id.to_le_bytes());
            for v in [root, exefs, romfs, p.version] {
                t.extend_from_slice(&v.to_le_bytes());
            }
            t.push(p.kind);
            t.push(0); // flags: there is always a base package, so no update is standalone
            t.extend_from_slice(&[0; 6]);
            t.extend_from_slice(&meta_offset.to_le_bytes());
            t.extend_from_slice(&meta_size.to_le_bytes());
            t.resize(start + PACKAGE_SIZE, 0);
        }
        for d in &self.dirs {
            for v in d {
                t.extend_from_slice(&v.to_le_bytes());
            }
            t.extend_from_slice(&0u64.to_le_bytes());
        }
        for ((f, &(no, nl)), e) in files.iter().zip(&self.file_names).zip(extents) {
            let start = t.len();
            t.extend_from_slice(&no.to_le_bytes());
            t.extend_from_slice(&nl.to_le_bytes());
            t.extend_from_slice(&f.size.to_le_bytes());
            t.extend_from_slice(&e.extent.offset.to_le_bytes());
            t.extend_from_slice(&e.extent.size.to_le_bytes());
            t.extend_from_slice(&e.sha256);
            t.push(e.extent.codec);
            t.resize(start + FILE_SIZE, 0);
        }
        for c in &self.children {
            t.extend_from_slice(&c.to_le_bytes());
        }
        t.extend_from_slice(&self.pool);
        t.resize(self.toc_size(), 0);
        t
    }
}

#[derive(Clone, Copy)]
struct FileExtent {
    extent: Extent,
    sha256: [u8; 32],
}

/// The output file, counting where it is.
struct Out {
    w: BufWriter<File>,
    pos: u64,
    path: PathBuf,
}

impl Out {
    fn err(&self, e: io::Error) -> Error {
        Error::File { path: self.path.clone(), source: e }
    }

    fn put(&mut self, data: &[u8]) -> Result<()> {
        self.w.write_all(data).map_err(|e| self.err(e))?;
        self.pos += data.len() as u64;
        Ok(())
    }

    fn align16(&mut self) -> Result<()> {
        let pad = (self.pos.next_multiple_of(16) - self.pos) as usize;
        self.put(&[0u8; 16][..pad])
    }

    /// Drops everything written from `to` on.
    fn truncate(&mut self, to: u64) -> Result<()> {
        let r = (|| {
            self.w.flush()?;
            self.w.get_mut().set_len(to)?;
            self.w.get_mut().seek(SeekFrom::Start(to))
        })();
        r.map_err(|e| self.err(e))?;
        self.pos = to;
        Ok(())
    }
}

impl Write for Out {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let n = self.w.write(buf)?;
        self.pos += n as u64;
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.w.flush()
    }
}

fn write_nup(
    ctx: &Ctx,
    nups: &mut [Nup],
    packages: &[Package],
    path: &Path,
    opts: &NupOptions,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(Progress),
) -> Result<Vec<PathBuf>> {
    // Every file, part by part, and the directories (empty ones included) of each package's tree.
    let mut files = Vec::new();
    let mut extra_dirs = BTreeSet::new();
    for (pi, pkg) in packages.iter().enumerate() {
        if let Some((n, p)) = pkg.copy {
            for (path, f) in nups[n].tree(p) {
                match f {
                    Some(file) => {
                        let size = nups[n].files[file].size;
                        files.push(FileItem { package: pi, path, size, src: FileSrc::Copy { nup: n, file } });
                    }
                    None => {
                        extra_dirs.insert((pi, path));
                    }
                }
            }
            continue;
        }
        for part in pkg.parts.clone().filter(|&i| ctx.in_tree(i)) {
            let dest = ctx.dest(part);
            extra_dirs.insert((pi, dest.clone()));
            let mut add = |rel: &[String], offset: u64, size: u64| {
                let path = dest.iter().chain(rel).cloned().collect();
                files.push(FileItem { package: pi, path, size, src: FileSrc::Part { part, offset } });
            };
            match &ctx.listings[part] {
                Listing::Pfs0(entries) => {
                    for Entry { name, offset, size } in entries {
                        add(std::slice::from_ref(name), *offset, *size);
                    }
                }
                Listing::Romfs(tree) => {
                    for d in &tree.dirs {
                        extra_dirs.insert((pi, dest.iter().chain(d).cloned().collect()));
                    }
                    for f in &tree.files {
                        add(&f.path, f.offset, f.size);
                    }
                }
            }
        }
    }
    if files.is_empty() {
        return fmt_err("the game has no files to pack");
    }
    let mut seen = BTreeSet::new();
    for f in &files {
        if f.path.iter().any(|c| c.is_empty() || c == "." || c == ".." || c.contains(['/', '\\', '\0'])) {
            return fmt_err(format!("bad file name {:?}", f.path.join("/")));
        }
        if !seen.insert((f.package, &f.path)) {
            return fmt_err(format!("{} is in the game twice", f.path.join("/")));
        }
    }

    let layout = Layout::new(packages.len(), &files, &extra_dirs);
    let blob_offset = (SUPERBLOCK_SIZE + layout.toc_size() as u64).next_multiple_of(16);
    let total: u64 = files.iter().map(|f| f.size).sum();
    let mut done = 0u64;
    progress(Progress::Bytes { done, total });

    let file = File::create(path).map_err(|e| Error::File { path: path.to_path_buf(), source: e })?;
    let mut out = Out { w: BufWriter::with_capacity(1 << 20, file), pos: 0, path: path.to_path_buf() };
    out.w.seek(SeekFrom::Start(blob_offset)).map_err(|e| out.err(e))?;
    out.pos = blob_offset;

    let mut extents: Vec<Option<FileExtent>> = vec![None; files.len()];
    // Extents already written, by file size, so only files that could be equal to one are hashed first.
    let mut by_size: HashMap<u64, Vec<FileExtent>> = HashMap::new();
    let mut buf = vec![0u8; COPY_BUF];
    // Extents copied from another NUP, so one that was shared there is shared here too.
    let mut copied: HashMap<(usize, u64, u64), FileExtent> = HashMap::new();
    let mut i = 0;
    let mut last_package = usize::MAX;
    while i < files.len() {
        let pkg = files[i].package;
        if pkg != last_package {
            last_package = pkg;
            let what = match packages[pkg].kind {
                KIND_BASE => "base game".to_string(),
                KIND_UPDATE => "update (applied to the game)".to_string(),
                _ => format!("DLC {:016X}", packages[pkg].title_id),
            };
            let how = if packages[pkg].copy.is_some() { "Copying" } else { "Packing" };
            progress(Progress::Log(format!("{how} the {what}")));
        }
        let part = match files[i].src {
            FileSrc::Copy { nup, file } => {
                check_cancel(cancel)?;
                let f = &files[i];
                let rec = nups[nup].files[file].clone();
                let e = if f.size == 0 {
                    FileExtent { extent: Extent { offset: 0, size: 0, codec: CODEC_RAW }, sha256: rec.sha256 }
                } else if let Some(e) = copied.get(&(nup, rec.extent_offset, rec.extent_size)) {
                    *e
                } else {
                    let start = out.pos;
                    nups[nup].copy_stored(file, &mut out, cancel)?;
                    out.align16()?;
                    let e = FileExtent {
                        extent: Extent { offset: start, size: rec.extent_size, codec: rec.codec },
                        sha256: rec.sha256,
                    };
                    copied.insert((nup, rec.extent_offset, rec.extent_size), e);
                    by_size.entry(f.size).or_default().push(e);
                    e
                };
                extents[i] = Some(e);
                done += f.size;
                progress(Progress::Bytes { done, total });
                i += 1;
                continue;
            }
            FileSrc::Part { part, .. } => part,
        };
        let end =
            i + files[i..].iter().take_while(|f| matches!(f.src, FileSrc::Part { part: p, .. } if p == part)).count();
        let p = &ctx.parts[part];
        with_part_data(ctx.keys, ctx.cache, &p.source, |s| {
            for fi in i..end {
                let f = &files[fi];
                let FileSrc::Part { offset, .. } = f.src else { unreachable!() };
                let span = Span { offset, size: f.size };
                if f.size == 0 {
                    let sha256 = Sha256::digest([]).into();
                    extents[fi] = Some(FileExtent { extent: Extent { offset: 0, size: 0, codec: CODEC_RAW }, sha256 });
                    continue;
                }
                if let Some(same_size) = by_size.get(&f.size) {
                    let sha256 = hash(s, span, &mut buf, cancel)?;
                    if let Some(twin) = same_size.iter().find(|e| e.sha256 == sha256) {
                        extents[fi] = Some(*twin);
                        done += f.size;
                        progress(Progress::Bytes { done, total });
                        continue;
                    }
                }
                let e = store(s, span, &mut out, opts, &mut buf, cancel, &mut |n| {
                    done += n;
                    progress(Progress::Bytes { done, total });
                })?;
                by_size.entry(f.size).or_default().push(e);
                extents[fi] = Some(e);
            }
            Ok(())
        })
        .map_err(|e| in_part(e, p))?;
        i = end;
    }

    let mut metas = Vec::with_capacity(packages.len());
    for pkg in packages {
        if pkg.meta.is_empty() {
            metas.push((0, 0));
            continue;
        }
        metas.push((out.pos, pkg.meta.len() as u32));
        out.put(&pkg.meta)?;
        out.align16()?;
    }
    let file_size = out.pos;

    let extents: Vec<FileExtent> = extents.into_iter().map(|e| e.expect("every file has an extent")).collect();
    let toc = layout.toc(packages, &metas, &files, &extents);
    let mut sup = Vec::with_capacity(SUPERBLOCK_SIZE as usize);
    sup.extend_from_slice(MAGIC);
    sup.extend_from_slice(&(SUPERBLOCK_SIZE as u16).to_le_bytes());
    sup.extend_from_slice(&1u16.to_le_bytes());
    sup.extend_from_slice(&SUPERBLOCK_SIZE.to_le_bytes());
    sup.extend_from_slice(&(toc.len() as u64).to_le_bytes());
    sup.extend_from_slice(&Sha256::digest(&toc));
    sup.extend_from_slice(&blob_offset.to_le_bytes());
    sup.extend_from_slice(&file_size.to_le_bytes());
    sup.extend_from_slice(&(packages.len() as u32).to_le_bytes());
    sup.extend_from_slice(&0u32.to_le_bytes());
    sup.extend_from_slice(&uuid(packages));
    sup.resize(SUPERBLOCK_SIZE as usize, 0);

    let r = (|| {
        out.w.seek(SeekFrom::Start(0))?;
        out.w.write_all(&sup)?;
        out.w.write_all(&toc)?;
        out.w.flush()?;
        out.w.get_mut().sync_all()
    })();
    r.map_err(|e| out.err(e))?;
    Ok(vec![path.to_path_buf()])
}

/// Spec §2.1: the first 16 bytes of a SHA-256 over each package's title id, version and kind.
fn uuid(packages: &[Package]) -> [u8; 16] {
    let mut h = Sha256::new();
    for p in packages {
        h.update(p.title_id.to_le_bytes());
        h.update(p.version.to_le_bytes());
        h.update([p.kind]);
    }
    h.finalize()[..16].try_into().unwrap()
}

/// Reads a file through to hash it.
fn hash(s: &mut dyn Storage, f: Span, buf: &mut [u8], cancel: &AtomicBool) -> Result<[u8; 32]> {
    let mut h = Sha256::new();
    each_chunk(s, f, buf, cancel, &mut |chunk| {
        h.update(chunk);
        Ok(())
    })?;
    Ok(h.finalize().into())
}

/// Calls `f` with the file's bytes, a buffer at a time.
fn each_chunk(
    s: &mut dyn Storage,
    f: Span,
    buf: &mut [u8],
    cancel: &AtomicBool,
    each: &mut dyn FnMut(&[u8]) -> Result<()>,
) -> Result<()> {
    let mut pos = 0u64;
    while pos < f.size {
        check_cancel(cancel)?;
        let n = ((f.size - pos) as usize).min(buf.len());
        s.read(f.offset + pos, &mut buf[..n])?;
        each(&buf[..n])?;
        pos += n as u64;
    }
    Ok(())
}

/// Writes a file's bytes at the end of `out`, compressed unless that doesn't make it smaller, and pads to the next
/// 16-byte boundary. `advanced` is called with the bytes read the first time through.
fn store(
    s: &mut dyn Storage,
    f: Span,
    out: &mut Out,
    opts: &NupOptions,
    buf: &mut [u8],
    cancel: &AtomicBool,
    advanced: &mut dyn FnMut(u64),
) -> Result<FileExtent> {
    let start = out.pos;
    let mut h = Sha256::new();
    let compress = opts.compress && f.size <= RAW_OVER;
    let mut codec = CODEC_RAW;
    if compress {
        let mut enc = zstd::stream::write::Encoder::new(&mut *out, opts.level)?;
        enc.include_contentsize(true)?;
        enc.set_pledged_src_size(Some(f.size))?;
        each_chunk(s, f, buf, cancel, &mut |chunk| {
            h.update(chunk);
            enc.write_all(chunk)?;
            advanced(chunk.len() as u64);
            Ok(())
        })?;
        enc.finish()?;
        codec = CODEC_ZSTD;
        if out.pos - start >= f.size {
            // No gain: store it as it is.
            out.truncate(start)?;
            each_chunk(s, f, buf, cancel, &mut |chunk| out.put(chunk))?;
            codec = CODEC_RAW;
        }
    } else {
        each_chunk(s, f, buf, cancel, &mut |chunk| {
            h.update(chunk);
            out.put(chunk)?;
            advanced(chunk.len() as u64);
            Ok(())
        })?;
    }
    let size = out.pos - start;
    out.align16()?;
    Ok(FileExtent { extent: Extent { offset: start, size, codec }, sha256: h.finalize().into() })
}

// ---------------------------------------------------------------- reading

/// A package record of a NUP that was read.
#[derive(Clone, Debug)]
pub struct NupPackage {
    pub title_id: u64,
    pub version: u32,
    pub kind: u8,
    pub flags: u8,
    pub root_dir: u32,
    pub exefs_dir: u32,
    pub romfs_dir: u32,
    pub meta_offset: u64,
    pub meta_size: u32,
}

/// A file record of a NUP that was read.
#[derive(Clone, Debug)]
pub struct NupFile {
    pub name: String,
    pub size: u64,
    pub extent_offset: u64,
    pub extent_size: u64,
    pub sha256: [u8; 32],
    pub codec: u8,
}

/// A NUP's tables, checked against the spec's reader rules (spec §6.1).
pub struct Nup {
    file: File,
    pub packages: Vec<NupPackage>,
    pub files: Vec<NupFile>,
    /// (name, first child, child count) per directory.
    pub dirs: Vec<(String, u32, u32)>,
    pub children: Vec<u32>,
}

impl Nup {
    pub fn open(path: &Path) -> Result<Self> {
        let mut file = File::open(path).map_err(|e| Error::File { path: path.to_path_buf(), source: e })?;
        let len = file.metadata()?.len();
        let mut sup = [0u8; SUPERBLOCK_SIZE as usize];
        file.read_exact(&mut sup).map_err(|_| Error::Format("not a NUP file (too short)".into()))?;
        if &sup[..4] != MAGIC {
            return fmt_err("not a NUP file");
        }
        let u16_at = |b: &[u8], o: usize| u16::from_le_bytes(b[o..o + 2].try_into().unwrap());
        let u32_at = |b: &[u8], o: usize| u32::from_le_bytes(b[o..o + 4].try_into().unwrap());
        let u64_at = |b: &[u8], o: usize| u64::from_le_bytes(b[o..o + 8].try_into().unwrap());
        let header_size = u64::from(u16_at(&sup, 4));
        let (toc_offset, toc_size) = (u64_at(&sup, 8), u64_at(&sup, 0x10));
        let (blob_offset, file_size) = (u64_at(&sup, 0x38), u64_at(&sup, 0x40));
        let (package_count, flags) = (u32_at(&sup, 0x48), u32_at(&sup, 0x4C));
        if header_size < SUPERBLOCK_SIZE
            || toc_offset != header_size
            || blob_offset % 16 != 0
            || blob_offset < toc_offset + toc_size
            || file_size != len
            || flags != 0
            || package_count == 0
            || toc_size > 1 << 31
        {
            return fmt_err("damaged NUP file (its header doesn't add up)");
        }
        file.seek(SeekFrom::Start(toc_offset))?;
        let mut toc = vec![0u8; toc_size as usize];
        file.read_exact(&mut toc)?;
        if Sha256::digest(&toc)[..] != sup[0x18..0x38] {
            return fmt_err("damaged NUP file (its table of contents doesn't match its checksum)");
        }
        if toc.len() < 0x30 || &toc[..4] != TOC_MAGIC || u32_at(&toc, 4) != package_count {
            return fmt_err("damaged NUP file (bad table of contents)");
        }
        let (nd, nf) = (u64_at(&toc, 8) as usize, u64_at(&toc, 0x10) as usize);
        let (pool_off, pool_size) = (u64_at(&toc, 0x18) as usize, u64_at(&toc, 0x20) as usize);
        let np = package_count as usize;
        let dirs_at = 0x30 + PACKAGE_SIZE * np;
        let files_at = dirs_at.saturating_add(nd.saturating_mul(DIR_SIZE));
        let children_at = files_at.saturating_add(nf.saturating_mul(FILE_SIZE));
        if children_at > pool_off || pool_off.checked_add(pool_size).is_none_or(|e| e > toc.len()) {
            return fmt_err("damaged NUP file (its table of contents is the wrong size)");
        }
        let pool = &toc[pool_off..pool_off + pool_size];
        let name = |o: u32, n: u32| -> Result<String> {
            let (o, n) = (o as usize, n as usize);
            match pool.get(o..o + n).map(std::str::from_utf8) {
                Some(Ok(s)) => Ok(s.to_string()),
                _ => fmt_err("damaged NUP file (bad name)"),
            }
        };
        let packages = (0..np)
            .map(|i| {
                let r = &toc[0x30 + PACKAGE_SIZE * i..];
                NupPackage {
                    title_id: u64_at(r, 0),
                    root_dir: u32_at(r, 8),
                    exefs_dir: u32_at(r, 0xC),
                    romfs_dir: u32_at(r, 0x10),
                    version: u32_at(r, 0x14),
                    kind: r[0x18],
                    flags: r[0x19],
                    meta_offset: u64_at(r, 0x20),
                    meta_size: u32_at(r, 0x28),
                }
            })
            .collect::<Vec<_>>();
        let dirs = (0..nd)
            .map(|i| {
                let r = &toc[dirs_at + DIR_SIZE * i..];
                Ok((name(u32_at(r, 0), u32_at(r, 4))?, u32_at(r, 8), u32_at(r, 0xC)))
            })
            .collect::<Result<Vec<_>>>()?;
        let files = (0..nf)
            .map(|i| {
                let r = &toc[files_at + FILE_SIZE * i..];
                Ok(NupFile {
                    name: name(u32_at(r, 0), u32_at(r, 4))?,
                    size: u64_at(r, 8),
                    extent_offset: u64_at(r, 0x10),
                    extent_size: u64_at(r, 0x18),
                    sha256: r[0x20..0x40].try_into().unwrap(),
                    codec: r[0x40],
                })
            })
            .collect::<Result<Vec<_>>>()?;
        let children: Vec<u32> =
            toc[children_at..pool_off].as_chunks::<4>().0.iter().map(|c| u32::from_le_bytes(*c)).collect();
        for p in &packages {
            if p.kind >= 5 || p.root_dir as usize >= nd {
                return fmt_err("damaged NUP file (bad package record)");
            }
            if p.meta_size > 0 && p.meta_offset.checked_add(u64::from(p.meta_size)).is_none_or(|e| e > len) {
                return fmt_err("damaged NUP file (a meta block points outside it)");
            }
        }
        for f in &files {
            if f.codec > CODEC_ZSTD {
                return fmt_err(format!("{} is stored with an unknown codec {}", f.name, f.codec));
            }
            let end = f.extent_offset.checked_add(f.extent_size);
            if f.extent_size > 0 && (f.extent_offset < blob_offset || end.is_none_or(|e| e > len)) {
                return fmt_err("damaged NUP file (a file points outside it)");
            }
        }
        for &(_, first, count) in &dirs {
            let range = children.get(first as usize..(first as usize).saturating_add(count as usize));
            if range.is_none_or(|r| r.iter().any(|&c| c as usize >= nd + nf)) {
                return fmt_err("damaged NUP file (bad directory record)");
            }
        }
        Ok(Self { file, packages, files, dirs, children })
    }

    /// Every directory and file of package `p`: (path, file index or `None` for a directory), parents first.
    pub fn tree(&self, p: usize) -> Vec<(Vec<String>, Option<usize>)> {
        let nd = self.dirs.len();
        let mut out = Vec::new();
        let mut stack = vec![(self.packages[p].root_dir as usize, Vec::<String>::new())];
        while let Some((d, prefix)) = stack.pop() {
            let (_, first, count) = &self.dirs[d];
            for &c in &self.children[*first as usize..(*first + *count) as usize] {
                let c = c as usize;
                if c < nd {
                    let path: Vec<String> = prefix.iter().cloned().chain([self.dirs[c].0.clone()]).collect();
                    out.push((path.clone(), None));
                    if out.len() > nd + self.files.len() {
                        break; // a loop in a damaged table
                    }
                    stack.push((c, path));
                } else {
                    let path = prefix.iter().cloned().chain([self.files[c - nd].name.clone()]).collect();
                    out.push((path, Some(c - nd)));
                }
            }
        }
        out
    }

    /// The whole content of file `i`, checked against its SHA-256.
    pub fn read(&mut self, i: usize) -> Result<Vec<u8>> {
        let f = &self.files[i];
        self.file.seek(SeekFrom::Start(f.extent_offset))?;
        let mut stored = vec![0u8; f.extent_size as usize];
        self.file.read_exact(&mut stored)?;
        let data = match f.codec {
            CODEC_RAW => stored,
            _ => zstd::stream::decode_all(&stored[..])
                .map_err(|e| Error::Format(format!("{} can't be decompressed: {e}", f.name)))?,
        };
        if data.len() as u64 != f.size || Sha256::digest(&data)[..] != f.sha256 {
            return fmt_err(format!("{} doesn't match its checksum", f.name));
        }
        Ok(data)
    }

    /// The raw meta block of package `p` (empty when it has none).
    pub fn meta_bytes(&mut self, p: usize) -> Result<Vec<u8>> {
        let pkg = &self.packages[p];
        if pkg.meta_size == 0 || pkg.meta_offset == 0 {
            return Ok(Vec::new());
        }
        self.file.seek(SeekFrom::Start(pkg.meta_offset))?;
        let mut block = vec![0u8; pkg.meta_size as usize];
        self.file.read_exact(&mut block)?;
        Ok(block)
    }

    /// Writes file `i`'s extent to `out` exactly as it is stored (compressed or not).
    fn copy_stored(&mut self, i: usize, out: &mut dyn Write, cancel: &AtomicBool) -> Result<()> {
        let f = &self.files[i];
        self.file.seek(SeekFrom::Start(f.extent_offset))?;
        let mut left = f.extent_size;
        let mut buf = vec![0u8; COPY_BUF.min(left as usize)];
        while left > 0 {
            check_cancel(cancel)?;
            let n = (left as usize).min(buf.len());
            self.file.read_exact(&mut buf[..n])?;
            out.write_all(&buf[..n])?;
            left -= n as u64;
        }
        Ok(())
    }

    /// Writes file `i`'s content to `out` a piece at a time, checking it against its SHA-256 at the end.
    /// `advanced` is called with each piece's length.
    pub fn read_to(
        &mut self,
        i: usize,
        out: &mut dyn Write,
        cancel: &AtomicBool,
        advanced: &mut dyn FnMut(u64),
    ) -> Result<()> {
        let f = self.files[i].clone();
        self.file.seek(SeekFrom::Start(f.extent_offset))?;
        let stored = (&mut self.file).take(f.extent_size);
        let mut reader: Box<dyn Read + '_> = match f.codec {
            CODEC_RAW => Box::new(stored),
            _ => Box::new(
                zstd::stream::read::Decoder::new(stored)
                    .map_err(|e| Error::Format(format!("{} can't be decompressed: {e}", f.name)))?,
            ),
        };
        let mut h = Sha256::new();
        let mut got = 0u64;
        let mut buf = vec![0u8; COPY_BUF];
        loop {
            check_cancel(cancel)?;
            let n = match reader.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return fmt_err(format!("{} can't be read: {e}", f.name)),
            };
            got += n as u64;
            if got > f.size {
                break;
            }
            h.update(&buf[..n]);
            out.write_all(&buf[..n])?;
            advanced(n as u64);
        }
        if got != f.size || h.finalize()[..] != f.sha256 {
            return fmt_err(format!("{} in the NUP is damaged (its checksum doesn't match)", f.name));
        }
        Ok(())
    }

    /// The meta block records of package `p`: (type, payload).
    pub fn meta(&mut self, p: usize) -> Result<Vec<(u16, Vec<u8>)>> {
        let block = self.meta_bytes(p)?;
        let mut out = Vec::new();
        let mut o = 0;
        while o + 8 <= block.len() {
            let ty = u16::from_le_bytes([block[o], block[o + 1]]);
            let size = u32::from_le_bytes(block[o + 4..o + 8].try_into().unwrap()) as usize;
            let Some(data) = block.get(o + 8..o + 8 + size) else { break };
            out.push((ty, data.to_vec()));
            o += 8 + size;
        }
        Ok(out)
    }
}

/// Reads a NUP as input: one title per package, so it groups with other files like an NSP would. The name, icon
/// and versions come from the meta blocks; DLC belong to the NUP's game.
pub fn scan_nup(path: &Path) -> Result<Vec<Title>> {
    let mut nup = Nup::open(path)?;
    let source = Arc::new(path.to_path_buf());
    let game = nup.packages.iter().find(|p| p.kind == KIND_BASE || p.kind == KIND_UPDATE).map(|p| p.title_id & !0x800);
    // The game's control data, name and icon are in the base package's meta block (or the first package's).
    let (mut nacp, mut icon, mut name, mut publisher) = (None, None, None, None);
    for i in 0..nup.packages.len() {
        let meta = nup.meta(i)?;
        let get = |t: u16| meta.iter().find(|r| r.0 == t).map(|r| r.1.clone());
        let text = |t: u16| get(t).map(|b| String::from_utf8_lossy(&b).trim_end_matches('\0').to_string());
        nacp = nacp.or_else(|| get(META_NACP).and_then(|n| Nacp::parse(&n)));
        icon = icon.or_else(|| get(META_ICON));
        name = name.or_else(|| text(META_TITLE_NAME));
        publisher = publisher.or_else(|| text(META_PUBLISHER));
    }
    let icon = icon.map(Arc::new);
    let sizes: Vec<u64> =
        list_files(&nup).iter().map(|files| files.values().map(|&f| nup.files[f].size).sum()).collect();
    let mut titles = Vec::new();
    for (i, size) in sizes.into_iter().enumerate() {
        let pkg = nup.packages[i].clone();
        let (kind, title_id, application_id) = match (pkg.kind, game) {
            (KIND_BASE, _) => (TitleKind::Base, pkg.title_id, pkg.title_id),
            (KIND_UPDATE, _) => (TitleKind::Update, pkg.title_id | 0x800, pkg.title_id & !0x800),
            (KIND_ADDON, Some(app)) => (TitleKind::Dlc, pkg.title_id, app),
            // DLC on their own: the game's id, the way Switch DLC ids are made from it.
            (KIND_ADDON, None) => (TitleKind::Dlc, pkg.title_id, pkg.title_id.wrapping_sub(0x1000) & !0xFFF),
            (k, _) => return fmt_err(format!("package {i} has kind {k}, which isn't supported")),
        };
        let display = nup
            .meta(i)?
            .into_iter()
            .find(|r| r.0 == META_DISPLAY_VERSION)
            .map(|r| String::from_utf8_lossy(&r.1).trim_end_matches('\0').to_string());
        let nacp = match kind {
            TitleKind::Base | TitleKind::Update => {
                let mut n = nacp.clone().unwrap_or_default();
                if let Some(name) = &name {
                    n.title = name.clone();
                }
                if let Some(p) = &publisher {
                    n.publisher = p.clone();
                }
                if let Some(v) = display {
                    n.display_version = v;
                }
                (!n.title.is_empty() || !n.display_version.is_empty()).then_some(n)
            }
            _ => None,
        };
        let meta = NcaRef {
            source: source.clone(),
            offset: 0,
            stored_size: size,
            nca_size: size,
            is_ncz: false,
            out_name: String::new(),
            content_type: crate::cnmt::CT_META,
            id_offset: 0,
            key_generation: 0,
            rights_id: None,
        };
        titles.push(Title {
            title_id,
            application_id,
            data_id: None,
            version: pkg.version,
            kind,
            required_system_version: None,
            meta,
            contents: Vec::new(),
            tickets: HashMap::new(),
            nacp,
            icon: if kind == TitleKind::Dlc { None } else { icon.clone() },
            source: source.clone(),
            source_kind: ContainerKind::Nup,
            source_complete: true,
            warnings: Vec::new(),
            nup_package: Some(i),
        });
    }
    Ok(titles)
}

/// Extracts titles read from NUPs to a folder, the same layout as [`crate::extract::extract_game`]: the newest
/// of the game's packages (the update, which holds the whole game, else the base game) into `out`, the game's
/// control data into `out/control`, and with `include_dlc` each DLC's files into `<out> DLC/<id>`.
pub(crate) fn extract_nup(
    titles: &[&Title],
    out: &Path,
    opts: &ExtractOptions,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(Progress),
) -> Result<Vec<PathBuf>> {
    let wanted: Vec<&Title> = titles
        .iter()
        .copied()
        .filter(|t| opts.include_dlc || matches!(t.kind, TitleKind::Base | TitleKind::Update))
        .collect();
    if let Some(t) = wanted.iter().find(|t| !t.from_nup()) {
        return Err(Error::Unsupported(format!(
            "{} can't be extracted together with a game in a NUP. Build a NUP with both first, then extract that",
            file_name(&t.source)
        )));
    }
    let game = *wanted
        .iter()
        .find(|t| t.kind == TitleKind::Update)
        .or_else(|| wanted.iter().find(|t| t.kind == TitleKind::Base))
        .ok_or_else(|| Error::Unsupported("no base game selected, so there's nothing to extract".into()))?;
    let dlc: Vec<&Title> = wanted.iter().copied().filter(|t| t.kind == TitleKind::Dlc).collect();

    let mut outs = vec![out.to_path_buf()];
    if !dlc.is_empty() {
        outs.push(dlc_path(out));
    }
    let partials = prepare_outputs(&outs, opts)?;
    let result = (|| {
        let mut nups: HashMap<PathBuf, Nup> = HashMap::new();
        for t in std::iter::once(game).chain(dlc.iter().copied()) {
            if !nups.contains_key(t.source.as_ref()) {
                nups.insert(t.source.as_ref().clone(), Nup::open(&t.source)?);
            }
        }
        // (title, folder it goes in)
        let jobs: Vec<(&Title, PathBuf)> = std::iter::once((game, partials[0].clone()))
            .chain(dlc.iter().map(|t| (*t, partials[1].join(format!("{:016X}", t.title_id)))))
            .collect();
        let total: u64 = jobs.iter().map(|(t, _)| t.size(false)).sum();
        let mut done = 0u64;
        progress(Progress::Bytes { done, total });
        for (t, dest) in &jobs {
            let nup = nups.get_mut(t.source.as_ref()).expect("opened");
            let p = t.nup_package.expect("from a NUP");
            progress(Progress::Log(format!("Extracting {} {:016X}", t.kind.label(), t.title_id)));
            fs::create_dir_all(dest)?;
            for (path, f) in nup.tree(p) {
                if path.iter().any(|c| c.is_empty() || c == "." || c == ".." || c.contains(['/', '\\', '\0', ':'])) {
                    return fmt_err(format!(
                        "the NUP holds a file name that isn't safe to write: {:?}",
                        path.join("/")
                    ));
                }
                let target = dest.join(path.iter().collect::<PathBuf>());
                let Some(f) = f else {
                    fs::create_dir_all(&target)?;
                    continue;
                };
                let file = File::create(&target).map_err(|e| Error::File { path: target.clone(), source: e })?;
                let mut w = BufWriter::new(file);
                nup.read_to(f, &mut w, cancel, &mut |n| {
                    done += n;
                    progress(Progress::Bytes { done, total });
                })?;
                w.flush().map_err(|e| Error::File { path: target.clone(), source: e })?;
            }
        }
        // The game's control data, from the meta blocks.
        let nup = nups.get_mut(game.source.as_ref()).expect("opened");
        let (mut nacp, mut icon) = (None, None);
        for p in std::iter::once(game.nup_package.unwrap()).chain(0..nup.packages.len()) {
            for (ty, data) in nup.meta(p)? {
                match ty {
                    META_NACP if nacp.is_none() => nacp = Some(data),
                    META_ICON if icon.is_none() => icon = Some(data),
                    _ => {}
                }
            }
        }
        if nacp.is_some() || icon.is_some() {
            let control = partials[0].join("control");
            fs::create_dir_all(&control)?;
            if let Some(n) = &nacp {
                fs::write(control.join("control.nacp"), n)?;
            }
            if let Some(i) = &icon {
                let lang = nacp.as_deref().and_then(Nacp::parse).map_or(0, |n| n.language);
                fs::write(control.join(&crate::nacp::icon_names(lang)[0]), i)?;
            }
        }
        Ok(())
    })();
    finish_outputs(result, &partials, &outs)?;
    Ok(outs)
}

/// A summary of what a NUP holds, for tests and the command line: per package, its files by path.
pub fn list_files(nup: &Nup) -> Vec<BTreeMap<String, usize>> {
    (0..nup.packages.len())
        .map(|p| nup.tree(p).into_iter().filter_map(|(path, f)| f.map(|f| (path.join("/"), f))).collect())
        .collect()
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::Ordering;

    use super::*;
    use crate::cnmt;
    use crate::crypto::Key128;
    use crate::nca::NcaContentType;
    use crate::testutil::{
        build_nacp, pattern, ImageBuilder, MetaBuilder, NcaBuilder, NspBuilder, PatchSection, Section, TempDir,
        TestKeys,
    };
    use crate::{plan, scan};

    const APP_ID: u64 = 0x0100_0000_0001_0000;
    const UPDATE_ID: u64 = APP_ID | 0x800;
    const DLC_ID: u64 = APP_ID + 0x1001;
    const UPDATE_VERSION: u32 = 65536;
    const UPDATE_KEY: Key128 = [0x1B; 16];
    const CONTROL_KEY: Key128 = [0x42; 16];

    fn romfs_image(files: &[(&str, Vec<u8>)], dirs: &[&str]) -> Vec<u8> {
        let mut image = ImageBuilder::new();
        for (path, data) in files {
            image.file(path, data);
        }
        for dir in dirs {
            image.dir(dir);
        }
        image.build()
    }

    fn pfs0(files: &[(&str, Vec<u8>)]) -> Section {
        let refs: Vec<(&str, &[u8])> = files.iter().map(|(n, d)| (*n, d.as_slice())).collect();
        Section::pfs0(&refs)
    }

    /// An executable with an NSO header, so its build id can be found.
    fn nso(seed: u64) -> Vec<u8> {
        let mut d = pattern(400, seed);
        d[..4].copy_from_slice(b"NSO0");
        d
    }

    fn as_map(files: &[(&str, Vec<u8>)], prefix: &str) -> BTreeMap<String, Vec<u8>> {
        files.iter().map(|(p, d)| (format!("{prefix}/{p}"), d.clone())).collect()
    }

    /// Reads every file of package `p`.
    fn contents(nup: &mut Nup, p: usize) -> BTreeMap<String, Vec<u8>> {
        list_files(nup)[p].clone().into_iter().map(|(path, i)| (path, nup.read(i).unwrap())).collect()
    }

    #[test]
    fn base_update_and_dlc_to_nup() {
        let tmp = TempDir::new("nup");
        let keys = TestKeys::keys(&tmp.path().join("keys"));
        let big = pattern(5 * 1024 * 1024 + 7, 4);
        let base_exefs = [("main", nso(1)), ("main.npdm", pattern(77, 2))];
        let base_romfs = [
            ("top.txt", b"a file in the root".to_vec()),
            ("data/changes.bin", pattern(70_000, 7)),
            ("data/big.bin", big.clone()),
            ("data/text.txt", vec![b'a'; 100_000]),
            ("data/zero.dat", Vec::new()),
        ];
        let base_nacp = build_nacp("Test Game", "Test Publisher", "1.0.0");
        let base_control = [("control.nacp", base_nacp), ("icon_AmericanEnglish.dat", pattern(2048, 6))];
        let base_section = Section::romfs(romfs_image(&base_romfs, &["empty"]));
        let base_program = NcaBuilder::new(NcaContentType::Program, APP_ID)
            .section(pfs0(&base_exefs))
            .section(base_section.clone())
            .section(pfs0(&[("NintendoLogo.png", pattern(100, 3))]))
            .build(&keys);
        let base_control_nca = NcaBuilder::new(NcaContentType::Control, APP_ID)
            .section_key(CONTROL_KEY)
            .section(Section::romfs(romfs_image(&base_control, &[])))
            .build(&keys);
        let base_meta = MetaBuilder::application(APP_ID, 0, 0x0001_0000)
            .content(&base_program, cnmt::CT_PROGRAM)
            .content(&base_control_nca, cnmt::CT_CONTROL)
            .build(&keys);
        let base_nsp = tmp.path().join("in").join("Test Game.nsp");
        NspBuilder::new().nca(&base_program).nca(&base_control_nca).nca(&base_meta).write(&base_nsp);

        let up_exefs = [("main", nso(11)), ("main.npdm", pattern(95, 12))];
        let new_romfs = [
            ("top.txt", b"a file in the root, patched".to_vec()),
            ("data/changes.bin", pattern(75_000, 17)),
            ("data/big.bin", big),
            ("data/text.txt", vec![b'a'; 100_000]),
            ("data/zero.dat", Vec::new()),
            ("fresh/new_file.bin", pattern(41_000, 18)),
        ];
        let up_nacp = build_nacp("Test Game", "Test Publisher", "1.1.0");
        let up_icon = pattern(3000, 16);
        let up_control = [("control.nacp", up_nacp.clone()), ("icon_AmericanEnglish.dat", up_icon.clone())];
        let patch = PatchSection::new(&base_section.plaintext(), &romfs_image(&new_romfs, &["empty", "new_empty"]));
        let up_program = NcaBuilder::new(NcaContentType::Program, UPDATE_ID)
            .section_key(UPDATE_KEY)
            .section(pfs0(&up_exefs))
            .section(Section::patch(patch.chunk_size(0x10)))
            .build(&keys);
        let up_control_nca = NcaBuilder::new(NcaContentType::Control, UPDATE_ID)
            .section_key(CONTROL_KEY)
            .section(Section::romfs(romfs_image(&up_control, &[])))
            .build(&keys);
        let up_meta = MetaBuilder::patch(APP_ID, UPDATE_VERSION, 0x0002_0000)
            .content(&up_program, cnmt::CT_PROGRAM)
            .content(&up_control_nca, cnmt::CT_CONTROL)
            .build(&keys);
        let update_nsp = tmp.path().join("in").join("Test Game [Update].nsp");
        NspBuilder::new().nca(&up_program).nca(&up_control_nca).nca(&up_meta).write(&update_nsp);

        let dlc_romfs = [("dlc/item.bin", pattern(3000, 30))];
        let dlc_data = NcaBuilder::new(NcaContentType::Data, DLC_ID)
            .section(Section::romfs(romfs_image(&dlc_romfs, &[])))
            .build(&keys);
        let dlc_meta = MetaBuilder::add_on_content(DLC_ID, APP_ID, 0).content(&dlc_data, cnmt::CT_DATA).build(&keys);
        let dlc_nsp = tmp.path().join("in").join("Test Game [DLC].nsp");
        NspBuilder::new().nca(&dlc_data).nca(&dlc_meta).write(&dlc_nsp);

        let mut titles = Vec::new();
        for f in [&base_nsp, &update_nsp, &dlc_nsp] {
            titles.extend(scan::scan_file(f, &keys).expect("scanning"));
        }
        let games = plan::group(titles);
        assert_eq!(games.len(), 1);
        let selected: Vec<&Title> = games[0].titles.iter().collect();
        assert_eq!(selected.len(), 3);

        for compress in [true, false] {
            let out = tmp.path().join(format!("out-{compress}.nup"));
            let opts = NupOptions { compress, ..Default::default() };
            let mut last = None;
            let written = build_nup(&keys, &selected, &out, &opts, &AtomicBool::new(false), &mut |p| {
                if let Progress::Bytes { done, total } = p {
                    last = Some((done, total));
                }
            })
            .expect("building the NUP");
            assert_eq!(written, std::slice::from_ref(&out));
            let (done, total) = last.unwrap();
            assert_eq!(done, total);
            assert!(!sibling_path(&out, ".partial").exists());
            assert!(!temp_path(&out).exists());

            let mut nup = Nup::open(&out).expect("reading the NUP back");
            let records: Vec<_> = nup.packages.iter().map(|p| (p.kind, p.title_id, p.version, p.flags)).collect();
            assert_eq!(
                records,
                [(KIND_BASE, APP_ID, 0, 0), (KIND_UPDATE, APP_ID, UPDATE_VERSION, 0), (KIND_ADDON, DLC_ID, 0, 0)]
            );

            // The base game as it is, the update applied to it, the DLC's data; no logo or control folders.
            let mut want = as_map(&base_exefs, "exefs");
            want.extend(as_map(&base_romfs, "romfs"));
            assert_eq!(contents(&mut nup, 0), want);
            let mut want = as_map(&up_exefs, "exefs");
            want.extend(as_map(&new_romfs, "romfs"));
            assert_eq!(contents(&mut nup, 1), want);
            assert_eq!(contents(&mut nup, 2), as_map(&dlc_romfs, "romfs"));

            // Empty folders are kept, and exefs / romfs are found through the package records.
            let dirs = |nup: &Nup, p: usize| -> BTreeSet<String> {
                nup.tree(p).into_iter().filter(|(_, f)| f.is_none()).map(|(path, _)| path.join("/")).collect()
            };
            assert!(dirs(&nup, 0).contains("romfs/empty"));
            assert!(dirs(&nup, 1).contains("romfs/new_empty"));
            assert!(!dirs(&nup, 0).contains("logo") && !dirs(&nup, 0).contains("control"));
            for (i, p) in nup.packages.iter().enumerate() {
                let name = |d: u32| (d != NONE).then(|| nup.dirs[d as usize].0.clone());
                assert_eq!(name(p.romfs_dir).as_deref(), Some("romfs"));
                assert_eq!(name(p.exefs_dir).as_deref(), (i < 2).then_some("exefs"));
            }

            // Files the update doesn't change are stored once.
            let files = list_files(&nup);
            let ext = |p: usize, path: &str| nup.files[files[p][path]].extent_offset;
            assert_eq!(ext(0, "romfs/data/big.bin"), ext(1, "romfs/data/big.bin"));
            assert_ne!(ext(0, "romfs/data/changes.bin"), ext(1, "romfs/data/changes.bin"));
            let text = &nup.files[files[0]["romfs/data/text.txt"]];
            assert_eq!(text.codec, if compress { CODEC_ZSTD } else { CODEC_RAW });
            assert!(nup.files.iter().all(|f| f.extent_offset % 16 == 0));
            assert!(nup
                .files
                .iter()
                .filter(|f| f.size > 1000 && f.codec == CODEC_ZSTD)
                .all(|f| f.extent_size < f.size));

            // Meta blocks: each program's npdm and build id, the game's newest control data in the base package.
            let meta = nup.meta(0).unwrap();
            let get = |m: &[(u16, Vec<u8>)], t: u16| m.iter().find(|r| r.0 == t).map(|r| r.1.clone());
            assert_eq!(get(&meta, META_NPDM), Some(base_exefs[1].1.clone()));
            assert_eq!(get(&meta, META_BUILD_ID), Some(base_exefs[0].1[0x40..0x60].to_vec()));
            assert_eq!(get(&meta, META_NACP), Some(up_nacp.clone()));
            assert_eq!(get(&meta, META_ICON), Some(up_icon.clone()));
            assert_eq!(get(&meta, META_DISPLAY_VERSION), Some(b"1.0.0".to_vec()));
            assert_eq!(get(&meta, META_TITLE_NAME), Some(b"Test Game".to_vec()));
            assert_eq!(get(&meta, META_PUBLISHER), Some(b"Test Publisher".to_vec()));
            let meta = nup.meta(1).unwrap();
            assert_eq!(get(&meta, META_NPDM), Some(up_exefs[1].1.clone()));
            assert_eq!(get(&meta, META_DISPLAY_VERSION), Some(b"1.1.0".to_vec()));
            assert_eq!(get(&meta, META_NACP), None);
            assert!(nup.meta(2).unwrap().is_empty());
        }

        nup_as_input(&tmp, &keys, &selected);

        // Without a base game there's nothing to pack.
        let no_base: Vec<&Title> = selected.iter().copied().filter(|t| t.kind != TitleKind::Base).collect();
        let err = build_nup(
            &keys,
            &no_base,
            &tmp.path().join("x.nup"),
            &NupOptions::default(),
            &AtomicBool::new(false),
            &mut |_| {},
        )
        .expect_err("built without a base game");
        assert!(err.to_string().contains("base game"), "{err}");

        // Cancelled part-way: nothing is left behind.
        let out = tmp.path().join("cancelled.nup");
        let cancel = AtomicBool::new(false);
        let err = build_nup(&keys, &selected, &out, &NupOptions::default(), &cancel, &mut |p| {
            if matches!(p, Progress::Bytes { done, .. } if done > 0) {
                cancel.store(true, Ordering::Relaxed);
            }
        })
        .expect_err("not cancelled");
        assert!(matches!(err, Error::Cancelled), "{err}");
        assert!(!out.exists() && !sibling_path(&out, ".partial").exists() && !temp_path(&out).exists());
    }

    /// Everything under `root`: files by path relative to it ('/'-separated).
    fn snapshot(root: &Path) -> BTreeMap<String, Vec<u8>> {
        fn walk(dir: &Path, prefix: &str, out: &mut BTreeMap<String, Vec<u8>>) {
            for e in fs::read_dir(dir).unwrap() {
                let e = e.unwrap();
                let rel = format!("{prefix}{}", e.file_name().to_string_lossy());
                if e.file_type().unwrap().is_dir() {
                    walk(&e.path(), &format!("{rel}/"), out);
                } else {
                    out.insert(rel, fs::read(e.path()).unwrap());
                }
            }
        }
        let mut out = BTreeMap::new();
        walk(root, "", &mut out);
        out
    }

    /// Reads NUPs back as input (`selected`: the base game, update and DLC from NSPs): scanning, extracting, and
    /// making a new NUP with DLC added.
    fn nup_as_input(tmp: &TempDir, keys: &Keys, selected: &[&Title]) {
        let never = AtomicBool::new(false);
        let game_only: Vec<&Title> = selected.iter().copied().filter(|t| t.kind != TitleKind::Dlc).collect();
        let dlc_nsp: Vec<&Title> = selected.iter().copied().filter(|t| t.kind == TitleKind::Dlc).collect();
        let full = tmp.path().join("out-true.nup");
        let game_nup = tmp.path().join("game only.nup");
        build_nup(keys, &game_only, &game_nup, &NupOptions::default(), &never, &mut |_| {}).unwrap();

        // Scanned, a NUP is one title per package, with the game's name, icon and versions.
        let titles = scan::scan_file(&full, keys).expect("scanning the NUP");
        let got: Vec<_> = titles.iter().map(|t| (t.kind, t.title_id, t.application_id, t.version)).collect();
        assert_eq!(
            got,
            [
                (TitleKind::Base, APP_ID, APP_ID, 0),
                (TitleKind::Update, UPDATE_ID, APP_ID, UPDATE_VERSION),
                (TitleKind::Dlc, DLC_ID, APP_ID, 0)
            ]
        );
        assert!(titles.iter().all(|t| t.from_nup() && t.source_kind == ContainerKind::Nup));
        assert_eq!(titles[0].display_version(), Some("1.0.0"));
        assert_eq!(titles[1].display_version(), Some("1.1.0"));
        let games = plan::group(titles.clone());
        assert_eq!(games.len(), 1);
        assert_eq!((games[0].name.as_str(), games[0].publisher.as_str()), ("Test Game", "Test Publisher"));
        assert_eq!(games[0].icon, selected[1].icon);
        let from_nup: Vec<&Title> = games[0].titles.iter().collect();
        for (t, nsp) in from_nup.iter().zip(selected) {
            assert!(t.size(false) > 0);
            assert_eq!(t.kind, nsp.kind);
        }

        // Extracting the NUP gives what extracting the NSPs gives, but for the boot logo, which a NUP doesn't keep.
        let opts = ExtractOptions { include_dlc: true, overwrite: false };
        let from_nsps = tmp.path().join("x").join("from nsps");
        crate::extract::extract_game(keys, selected, &from_nsps, &opts, &never, &mut |_| {}).unwrap();
        let out = tmp.path().join("x").join("from nup");
        let mut last = None;
        let written = crate::extract::extract_game(keys, &from_nup, &out, &opts, &never, &mut |p| {
            if let Progress::Bytes { done, total } = p {
                last = Some((done, total));
            }
        })
        .expect("extracting the NUP");
        assert_eq!(written, [out.clone(), dlc_path(&out)]);
        let (done, total) = last.unwrap();
        assert_eq!(done, total);
        let mut want = snapshot(&from_nsps);
        want.retain(|k, _| !k.starts_with("logo/"));
        assert_eq!(snapshot(&out), want);
        assert_eq!(snapshot(&dlc_path(&out)), snapshot(&dlc_path(&from_nsps)));
        assert!(!sibling_path(&out, ".partial").exists());

        // XCIs and NSPs need NCAs, which a NUP doesn't have.
        let err = crate::build::build_xci(
            keys,
            &from_nup,
            &tmp.path().join("x.xci"),
            &Default::default(),
            &never,
            &mut |_| {},
        )
        .expect_err("built an XCI from a NUP");
        assert!(err.to_string().contains("NUP"), "{err}");

        // The game-only NUP and the DLC's NSP: a new NUP with the game's files copied as they are and the DLC added.
        let mut titles = scan::scan_file(&game_nup, keys).unwrap();
        titles.extend(dlc_nsp.iter().map(|t| (*t).clone()));
        let games = plan::group(titles);
        assert_eq!(games.len(), 1);
        let chosen: Vec<&Title> = games[0].titles.iter().collect();
        assert_eq!(chosen.len(), 3);
        let added = tmp.path().join("with dlc.nup");
        let mut logs = Vec::new();
        build_nup(keys, &chosen, &added, &NupOptions { compress: false, ..Default::default() }, &never, &mut |p| {
            if let Progress::Log(m) = p {
                logs.push(m)
            }
        })
        .expect("adding DLC to a NUP");
        assert!(logs.iter().any(|m| m.starts_with("Copying the base game")), "{logs:?}");
        assert!(logs.iter().any(|m| m.starts_with("Packing the DLC")), "{logs:?}");
        let mut new = Nup::open(&added).unwrap();
        let mut old = Nup::open(&game_nup).unwrap();
        let mut reference = Nup::open(&full).unwrap();
        for p in 0..3 {
            assert_eq!(contents(&mut new, p), contents(&mut reference, p), "package {p}");
        }
        for p in 0..2 {
            assert_eq!(new.meta_bytes(p).unwrap(), old.meta_bytes(p).unwrap());
            // Copied as stored: still compressed although this NUP was made without compressing.
            let (nf, of) = (list_files(&new)[p].clone(), list_files(&old)[p].clone());
            assert_eq!(nf.keys().collect::<Vec<_>>(), of.keys().collect::<Vec<_>>());
            for (path, i) in &nf {
                let (a, b) = (&new.files[*i], &old.files[of[path]]);
                assert_eq!((a.codec, a.extent_size, a.sha256), (b.codec, b.extent_size, b.sha256), "{path}");
            }
        }
        let files = list_files(&new);
        let text = &new.files[files[0]["romfs/data/text.txt"]];
        assert_eq!(text.codec, CODEC_ZSTD);
        assert_eq!(
            new.files[files[0]["romfs/data/big.bin"]].extent_offset,
            new.files[files[1]["romfs/data/big.bin"]].extent_offset
        );

        // An update from an NSP can't be applied to a game in a NUP.
        let mut titles = scan::scan_file(&game_nup, keys).unwrap();
        titles.retain(|t| t.kind == TitleKind::Base);
        titles.push(selected[1].clone());
        let mixed: Vec<&Title> = titles.iter().collect();
        let err = build_nup(keys, &mixed, &tmp.path().join("mixed.nup"), &NupOptions::default(), &never, &mut |_| {})
            .expect_err("applied an NSP update to a NUP");
        assert!(err.to_string().contains("can't be applied"), "{err}");
        let err = crate::extract::extract_game(keys, &mixed, &tmp.path().join("mixed"), &opts, &never, &mut |_| {})
            .expect_err("extracted a mix");
        assert!(err.to_string().contains("NUP"), "{err}");
    }

    #[test]
    fn rejects_damaged_files() {
        let tmp = TempDir::new("nup-damaged");
        let path = tmp.path().join("bad.nup");
        fs::write(&path, b"NUP\x01 too short").unwrap();
        assert!(Nup::open(&path).is_err());
        fs::write(&path, vec![0u8; 0x100]).unwrap();
        assert!(Nup::open(&path).is_err());
    }
}
