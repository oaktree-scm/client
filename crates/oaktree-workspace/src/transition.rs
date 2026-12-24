use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, Permissions};
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use oaktree_core::{FileMode, RepoPath, validate_safe_symlink_target};
use oaktree_crypto::ObjectId;
use oaktree_derive::FileEntry;
use oaktree_mount::FileStamp;
use oaktree_storage::{SegmentCas, sync_dir};
use rayon::prelude::*;
use crate::worktree::{DirCache, OnDisk};
use crate::{IoContext, WorkspaceError};

const MAX_BATCH_FILES: usize = 1024;
const MAX_BATCH_BYTES: u64 = 256 * 1024 * 1024;
pub const SYNC_EACH_FILE_BELOW: usize = 64;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Change {
    pub from: Option<FileEntry>,
    pub to: Option<FileEntry>,
}

pub type Changes = BTreeMap<RepoPath, Change>;

struct FileWrite<'a> {
    path: &'a RepoPath,
    entry: FileEntry,
    expected: Option<FileStamp>,
}

#[derive(Default)]
struct Plan<'a> {
    deletes: Vec<(&'a RepoPath, FileStamp)>,
    writes: Vec<FileWrite<'a>>,
    settled: Vec<(&'a RepoPath, Option<(FileEntry, FileStamp)>)>,
    blocked: BTreeSet<RepoPath>,
}

pub struct Transition<'a> {
    pub root: &'a Path,
    pub scratch: &'a Path,
    pub cas: &'a SegmentCas,
    pub changes: &'a Changes,
}

impl<'a> Transition<'a> {
    fn plan(&self, cache: &DirCache) -> Result<Plan<'a>, WorkspaceError> {
        let params = self.cas.config().chunker;
        let changes: &'a Changes = self.changes;
        let observed: Vec<(&'a RepoPath, &'a Change, OnDisk)> = changes
            .par_iter()
            .map(|(path, change)| Ok((path, change, cache.observe(self.root, path, params)?)))
            .collect::<Result<_, WorkspaceError>>()?;

        let mut plan = Plan::default();
        for (path, change, disk) in observed {
            let write = |expected| {
                change.to.map(|entry| FileWrite {
                    path,
                    entry,
                    expected,
                })
            };
            match disk {
                OnDisk::Missing => match (change.from, change.to) {
                    (_, None) => plan.settled.push((path, None)),
                    (None, Some(_)) => plan.writes.extend(write(None)),
                    (Some(_), Some(_)) => {
                        plan.blocked.insert(path.clone());
                    }
                },
                OnDisk::File { entry, stamp } => {
                    if Some(entry) == change.to {
                        plan.settled.push((path, Some((entry, stamp))));
                    } else if Some(entry) != change.from {
                        plan.blocked.insert(path.clone());
                    } else if change.to.is_some() {
                        plan.writes.extend(write(Some(stamp)));
                    } else {
                        plan.deletes.push((path, stamp));
                    }
                }
                OnDisk::BehindFile(parent) => {
                    let parent_leaves = changes.get(&parent).is_some_and(|c| c.to.is_none());
                    if change.to.is_none() {
                        plan.settled.push((path, None));
                    } else if parent_leaves {
                        plan.writes.extend(write(None));
                    } else {
                        plan.blocked.insert(parent);
                    }
                }
                OnDisk::Directory if change.to.is_none() => plan.settled.push((path, None)),
                OnDisk::Directory => {
                    let mut staying = Vec::new();
                    list_files_below(self.root, path.as_str(), &mut staying)?;
                    staying.retain(|p| !changes.get(p).is_some_and(|c| c.to.is_none()));
                    if staying.is_empty() {
                        plan.writes.extend(write(None));
                    } else {
                        plan.blocked.extend(staying);
                    }
                }
                OnDisk::Unsupported => {
                    plan.blocked.insert(path.clone());
                }
            }
        }
        Ok(plan)
    }

    pub fn check(&self, cache: &DirCache) -> Result<(), WorkspaceError> {
        let plan = self.plan(cache)?;
        if plan.blocked.is_empty() {
            Ok(())
        } else {
            Err(WorkspaceError::LocalChanges(
                plan.blocked.into_iter().collect(),
            ))
        }
    }

    pub fn apply(&self, cache: &mut DirCache) -> Result<Vec<RepoPath>, WorkspaceError> {
        let plan = self.plan(cache)?;
        let mut preserved = plan.blocked;
        for (path, state) in plan.settled {
            match state {
                Some((entry, stamp)) => cache.record(path.clone(), stamp, entry.blob_id),
                None => cache.forget(path),
            }
        }
        let mut touched_directories = BTreeSet::new();
        for (path, expected) in plan.deletes {
            let full = self.root.join(path.as_str());
            if FileStamp::at(&full) != Some(expected) {
                preserved.insert(path.clone());
                continue;
            }
            fs::remove_file(&full).at(&full)?;
            touched_directories.insert(self.prune_empty_parents(&full));
            cache.forget(path);
        }
        let mut remaining = plan.writes.as_slice();
        while !remaining.is_empty() {
            let (batch, rest) = remaining.split_at(batch_length(remaining));
            self.write_batch(batch, cache, &mut preserved, &mut touched_directories)?;
            remaining = rest;
        }
        if touched_directories.len() < SYNC_EACH_FILE_BELOW {
            for directory in &touched_directories {
                if directory.is_dir() {
                    sync_dir(directory)?;
                }
            }
        } else {
            sync_everything(self.root)?;
        }
        Ok(preserved.into_iter().collect())
    }

    fn write_batch(
        &self,
        batch: &[FileWrite<'a>],
        cache: &mut DirCache,
        preserved: &mut BTreeSet<RepoPath>,
        touched_directories: &mut BTreeSet<PathBuf>,
    ) -> Result<(), WorkspaceError> {
        let sync_each = batch.len() < SYNC_EACH_FILE_BELOW;
        let blobs: Vec<ObjectId> = batch.iter().map(|write| write.entry.blob_id).collect();
        self.cas.bring_blobs(&blobs)?;
        fs::create_dir_all(self.scratch).at(self.scratch)?;
        let staged: Vec<PathBuf> = batch
            .par_iter()
            .enumerate()
            .map(|(index, write)| {
                let staged = self.scratch.join(index.to_string());
                stage(self.cas, (write.path, &write.entry), &staged, sync_each)?;
                Ok(staged)
            })
            .collect::<Result<_, WorkspaceError>>()?;
        if !sync_each {
            sync_everything(self.root)?;
        }
        for (write, staged) in batch.iter().zip(staged) {
            let full = self.root.join(write.path.as_str());
            let parent = full.parent().unwrap_or(self.root);
            if !self.make_way(parent, &full, write)? {
                preserved.insert(write.path.clone());
                fs::remove_file(&staged).at(&staged)?;
                continue;
            }
            fs::rename(&staged, &full).at(&full)?;
            touched_directories.insert(parent.to_path_buf());
            if let Some(stamp) = FileStamp::at(&full) {
                cache.record(write.path.clone(), stamp, write.entry.blob_id);
            }
        }
        Ok(())
    }

    fn make_way(
        &self,
        parent: &Path,
        full: &Path,
        write: &FileWrite<'_>,
    ) -> Result<bool, WorkspaceError> {
        match fs::create_dir_all(parent) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Err(e).at(parent),
            Err(_) if !parent.is_dir() => return Ok(false),
            Err(e) => return Err(e).at(parent),
        }
        match fs::symlink_metadata(full) {
            Ok(meta) if meta.is_dir() => Ok(remove_empty_directories(full)),
            Ok(_) => Ok(write.expected.is_some() && FileStamp::at(full) == write.expected),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(write.expected.is_none()),
            Err(e) => Err(e).at(full),
        }
    }

    fn prune_empty_parents(&self, removed: &Path) -> PathBuf {
        let mut current = removed.parent().unwrap_or(self.root);
        while current != self.root && fs::remove_dir(current).is_ok() {
            current = current.parent().unwrap_or(self.root);
        }
        current.to_path_buf()
    }

}

pub fn sync_everything(within: &Path) -> Result<(), WorkspaceError> {
    let directory = File::open(within).at(within)?;
    rustix::fs::syncfs(&directory).map_err(std::io::Error::from).at(within)
}

pub fn stage(
    cas: &SegmentCas,
    (path, entry): (&RepoPath, &FileEntry),
    staged: &Path,
    sync: bool,
) -> Result<(), WorkspaceError> {
    let bytes = cas.get_blob_bytes(&entry.blob_id)?;
    if entry.mode == FileMode::Symlink {
        let target = validate_safe_symlink_target(path, &bytes)?;
        return std::os::unix::fs::symlink(target, staged).at(staged);
    }
    let mut file = File::create_new(staged).at(staged)?;
    file.write_all(&bytes).at(staged)?;
    let bits = if entry.mode == FileMode::Executable { 0o755 } else { 0o644 };
    file.set_permissions(Permissions::from_mode(bits)).at(staged)?;
    if sync {
        file.sync_all().at(staged)?;
    }
    Ok(())
}

fn batch_length(writes: &[FileWrite<'_>]) -> usize {
    let mut bytes = 0u64;
    let fitting = writes
        .iter()
        .take(MAX_BATCH_FILES)
        .take_while(|w| {
            bytes = bytes.saturating_add(w.entry.size);
            bytes <= MAX_BATCH_BYTES
        })
        .count();
    fitting.max(1)
}

fn remove_empty_directories(path: &Path) -> bool {
    if let Ok(children) = fs::read_dir(path) {
        for child in children.flatten() {
            if !child.file_type().is_ok_and(|t| t.is_dir())
                || !remove_empty_directories(&child.path())
            {
                return false;
            }
        }
    }
    fs::remove_dir(path).is_ok()
}

fn list_files_below(
    root: &Path,
    relative: &str,
    out: &mut Vec<RepoPath>,
) -> Result<(), WorkspaceError> {
    let directory = root.join(relative);
    for child in fs::read_dir(&directory).at(&directory)? {
        let child = child.at(&directory)?;
        let joined = format!("{relative}/{}", child.file_name().to_string_lossy());
        if child.file_type().at(&child.path())?.is_dir() {
            list_files_below(root, &joined, out)?;
        } else {
            out.push(match RepoPath::new(&joined) {
                Ok(path) => path,
                Err(_) => RepoPath::new(relative)?,
            });
        }
    }
    Ok(())
}
