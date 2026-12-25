use std::collections::BTreeMap;
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};
use oaktree_core::{
    ChunkerParams, FastCdcChunker, FileMode, LARGEST_FILE_BYTES, RepoPath,
    validate_safe_symlink_target,
};
use oaktree_crypto::ObjectId;
use oaktree_derive::{DirEntry, FileEntry, TreeStager, View};
use oaktree_mount::FileStamp;
use oaktree_storage::write_file_atomic;
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use crate::ignore_rules::IgnoreRules;
use crate::{IoContext, WorkspaceError};

pub const LARGEST_HELD: u64 = 8 << 20;
const TIMESTAMP_GRANULARITY_NS: i128 = 20_000_000;

pub fn now_ns() -> i128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos() as i128)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct CachedFile {
    stamp: FileStamp,
    recorded_ns: i128,
    blob_id: ObjectId,
}

impl CachedFile {
    fn proves(&self, stamp: &FileStamp) -> bool {
        self.stamp == *stamp && stamp.ctime_ns + TIMESTAMP_GRANULARITY_NS < self.recorded_ns
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DirCache {
    entries: BTreeMap<RepoPath, CachedFile>,
    #[serde(skip)]
    changed: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OnDisk {
    Missing,
    File {
        entry: FileEntry,
        stamp: FileStamp,
        seen_ns: i128,
    },
    Directory,
    BehindFile(RepoPath),
    Unsupported,
    TooLarge,
}

#[derive(Debug, Clone, Default)]
pub struct WorkingTree {
    pub files: BTreeMap<RepoPath, FileEntry>,
    pub untrackable: Vec<String>,
    pub nested: Vec<String>,
}

#[derive(Default)]
struct Walk {
    files: Vec<RepoPath>,
    untrackable: Vec<String>,
    nested: Vec<String>,
}

impl DirCache {
    pub fn load(path: &Path) -> Self {
        fs::read(path)
            .ok()
            .and_then(|bytes| ciborium::from_reader(bytes.as_slice()).ok())
            .unwrap_or_default()
    }

    pub fn save(&mut self, path: &Path) -> Result<(), WorkspaceError> {
        if !self.changed {
            return Ok(());
        }
        let mut bytes = Vec::new();
        ciborium::into_writer(self, &mut bytes)
            .map_err(|e| WorkspaceError::Corrupt(format!("directory cache: {e}")))?;
        write_file_atomic(path, &bytes)?;
        self.changed = false;
        Ok(())
    }

    pub fn record(&mut self, path: RepoPath, stamp: FileStamp, seen_ns: i128, blob_id: ObjectId) {
        self.changed = true;
        self.entries.insert(
            path,
            CachedFile {
                stamp,
                recorded_ns: seen_ns,
                blob_id,
            },
        );
    }

    pub fn record_placed(
        &mut self,
        path: &RepoPath,
        full: &Path,
        before: Option<FileStamp>,
        seen_ns: i128,
        blob_id: ObjectId,
    ) {
        match (before, FileStamp::at(full)) {
            (Some(before), Some(stamp)) if stamp.is_only_renamed(&before) => {
                self.record(path.clone(), stamp, seen_ns, blob_id);
            }
            _ => self.forget(path),
        }
    }

    pub fn forget(&mut self, path: &RepoPath) {
        self.changed |= self.entries.remove(path).is_some();
    }

    pub fn observe(
        &self,
        root: &Path,
        path: &RepoPath,
        params: ChunkerParams,
    ) -> Result<OnDisk, WorkspaceError> {
        if let Some(parent) = blocking_parent(root, path)? {
            return Ok(OnDisk::BehindFile(parent));
        }
        let full = root.join(path.as_str());
        let seen_ns = now_ns();
        let meta = match fs::symlink_metadata(&full) {
            Ok(meta) => meta,
            Err(e) if is_absent(&e) => return Ok(OnDisk::Missing),
            Err(e) => return Err(e).at(&full),
        };
        if meta.is_dir() {
            return Ok(OnDisk::Directory);
        }
        let Some(stamp) = FileStamp::of(&meta) else {
            return Ok(OnDisk::Unsupported);
        };
        if stamp.size > LARGEST_FILE_BYTES {
            return Ok(OnDisk::TooLarge);
        }
        let blob_id = match self.entries.get(path).filter(|c| c.proves(&stamp)) {
            Some(cached) => cached.blob_id,
            None => {
                let chunker = FastCdcChunker::new(params);
                let found = if stamp.size > LARGEST_HELD {
                    fs::File::open(&full).and_then(|mut file| chunker.scan(&mut file, |_| Ok(())))
                } else {
                    read_content(&full, stamp.mode).map(|bytes| chunker.scan_slices(&bytes))
                };
                match found {
                    Ok((blob_id, _)) => blob_id,
                    Err(e) if is_absent(&e) => return Ok(OnDisk::Missing),
                    Err(e) => return Err(e).at(&full),
                }
            }
        };
        Ok(OnDisk::File {
            entry: FileEntry {
                blob_id,
                mode: stamp.mode,
                size: stamp.size,
            },
            stamp,
            seen_ns,
        })
    }

    pub fn scan(
        &mut self,
        root: &Path,
        rules: &Path,
        tracked: &Tracked<'_>,
        params: ChunkerParams,
    ) -> Result<WorkingTree, WorkspaceError> {
        let mut walk = Walk::default();
        walk_directory((root, rules), "", &IgnoreRules::default(), tracked, &mut walk)?;
        let observed: Vec<(RepoPath, OnDisk)> = walk
            .files
            .into_par_iter()
            .map(|path| {
                let state = self.observe(root, &path, params)?;
                Ok((path, state))
            })
            .collect::<Result<_, WorkspaceError>>()?;

        let mut tree = WorkingTree {
            files: BTreeMap::new(),
            untrackable: walk.untrackable,
            nested: walk.nested,
        };
        for (path, state) in observed {
            let (entry, stamp, seen_ns) = match state {
                OnDisk::File { entry, stamp, seen_ns } => (entry, stamp, seen_ns),
                OnDisk::TooLarge => {
                    tree.untrackable.push(path.to_string());
                    continue;
                }
                _ => continue,
            };
            if !self.entries.get(&path).is_some_and(|c| c.proves(&stamp)) {
                self.record(path.clone(), stamp, seen_ns, entry.blob_id);
            }
            tree.files.insert(path, entry);
        }
        let before = self.entries.len();
        self.entries.retain(|path, _| tree.files.contains_key(path));
        self.changed |= before != self.entries.len();
        Ok(tree)
    }
}

pub fn is_absent(error: &std::io::Error) -> bool {
    matches!(
        error.kind(),
        std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
    )
}

pub fn read_content(path: &Path, mode: FileMode) -> std::io::Result<Vec<u8>> {
    if mode == FileMode::Symlink {
        Ok(fs::read_link(path)?.as_os_str().as_bytes().to_vec())
    } else {
        fs::read(path)
    }
}

fn blocking_parent(root: &Path, path: &RepoPath) -> Result<Option<RepoPath>, WorkspaceError> {
    let text = path.as_str();
    for (index, _) in text.match_indices('/') {
        let parent = &text[..index];
        let full = root.join(parent);
        match fs::symlink_metadata(&full) {
            Ok(meta) if meta.is_dir() => {}
            Ok(_) => return Ok(Some(RepoPath::new(parent)?)),
            Err(e) if is_absent(&e) => return Ok(None),
            Err(e) => return Err(e).at(&full),
        }
    }
    Ok(None)
}

pub enum Tracked<'a> {
    Files(&'a BTreeMap<RepoPath, FileEntry>),
    Tree {
        stager: &'a TreeStager<'a>,
        tree: Option<ObjectId>,
        view: View<'a>,
    },
}

impl Tracked<'_> {
    fn holds(&self, path: &RepoPath) -> Result<bool, WorkspaceError> {
        Ok(match self {
            Self::Files(files) => files.contains_key(path),
            Self::Tree { stager, tree, view } => {
                view.shows(path) && stager.file_at(tree.as_ref(), path)?.is_some()
            }
        })
    }

    fn holds_below(&self, directory: &RepoPath) -> Result<bool, WorkspaceError> {
        Ok(match self {
            Self::Files(files) => files
                .range(directory.clone()..)
                .take_while(|(path, _)| path.as_str().starts_with(directory.as_str()))
                .any(|(path, _)| path.matches_prefix(directory)),
            Self::Tree { stager, tree, view } => {
                view.shows(directory)
                    && matches!(
                        stager.entry_at(tree.as_ref(), directory.as_str())?,
                        Some(DirEntry::Subdir { .. })
                    )
            }
        })
    }
}

fn walk_directory(
    (root, rules_root): (&Path, &Path),
    relative: &str,
    inherited: &IgnoreRules,
    tracked: &Tracked<'_>,
    out: &mut Walk,
) -> Result<(), WorkspaceError> {
    let rules = inherited.enter_directory(rules_root, relative)?;
    let directory = root.join(relative);
    let listing = match fs::read_dir(&directory) {
        Ok(listing) => listing,
        Err(e) if is_absent(&e) => return Ok(()),
        Err(e) => return Err(e).at(&directory),
    };
    let mut children: Vec<(String, PathBuf, fs::FileType)> = Vec::new();
    for child in listing {
        let child = child.at(&directory)?;
        let kind = child.file_type().at(&child.path())?;
        let raw = child.file_name();
        let name = raw.to_string_lossy();
        if name.eq_ignore_ascii_case(".oak") || name.eq_ignore_ascii_case(".git") {
            continue;
        }
        let joined = if relative.is_empty() {
            name.into_owned()
        } else {
            format!("{relative}/{name}")
        };
        if raw.to_str().is_none() {
            if !rules.is_ignored(&joined, kind.is_dir()) {
                out.untrackable.push(joined);
            }
            continue;
        }
        children.push((joined, child.path(), kind));
    }
    children.sort_by(|a, b| a.0.cmp(&b.0));

    for (joined, full, kind) in children {
        let ignored = rules.is_ignored(&joined, kind.is_dir());
        let path = match RepoPath::new(&joined) {
            Ok(path) => path,
            Err(_) if ignored => continue,
            Err(_) => {
                out.untrackable.push(joined);
                continue;
            }
        };
        if kind.is_dir() {
            let holds_tracked = tracked.holds_below(&path)?;
            let is_nested = !ignored && full.join(".oak").is_dir();
            let foreign = ignored || is_nested;
            if is_nested {
                out.nested.push(joined.clone());
            }
            if holds_tracked || !foreign {
                let before = out.files.len();
                walk_directory((root, rules_root), &joined, &rules, tracked, out)?;
                if foreign {
                    let found: Vec<RepoPath> = out.files.drain(before..).collect();
                    for path in found {
                        if tracked.holds(&path)? {
                            out.files.push(path);
                        }
                    }
                }
            }
            continue;
        }
        if ignored && !tracked.holds(&path)? {
            continue;
        }
        if kind.is_symlink() {
            let target = fs::read_link(&full).at(&full)?;
            if validate_safe_symlink_target(&path, target.as_os_str().as_bytes()).is_err() {
                out.untrackable.push(joined);
                continue;
            }
        } else if !kind.is_file() {
            continue;
        }
        out.files.push(path);
    }
    Ok(())
}
