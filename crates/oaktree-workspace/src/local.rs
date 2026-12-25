use std::collections::BTreeMap;
use std::fs::File;
use std::sync::Arc;
use oaktree_core::{Changeset, Contribution, FileMutation, RepoPath};
use oaktree_crypto::{HybridKeypair, ObjectId};
use oaktree_merge::Signer;
use oaktree_derive::{FileEntry, TreeStager};
use oaktree_storage::ObjectKind;
use serde::{Deserialize, Serialize};
use crate::state::{Checkpoint, HydrationMode, RefEdit, WorkspaceState, branch_ref, tag_ref};
use crate::transition::Changes;
use crate::workspace::{OperationDraft, Workspace};
use crate::worktree::{LARGEST_HELD, DirCache, OnDisk, read_content};
use crate::{IoContext, WorkspaceError};

const MAX_BUFFERED_UPLOAD: usize = 64 * 1024 * 1024;

pub struct Helper {
    pub contribution: Contribution,
    pub key: Arc<HybridKeypair>,
}

#[derive(Clone, Copy)]
pub struct CommitOptions<'a> {
    pub helpers: &'a [Helper],
    pub message: &'a str,
    pub paths: &'a [RepoPath],
    pub allow_empty: bool,
    pub signer: Option<Signer<'a>>,
    pub timestamp_ns: i64,
    pub dry_run: bool,
}

impl<'a> CommitOptions<'a> {
    pub fn new(message: &'a str, timestamp_ns: i64) -> Self {
        Self {
            helpers: &[],
            message,
            paths: &[],
            allow_empty: false,
            signer: None,
            timestamp_ns,
            dry_run: false,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CommitReport {
    pub branch: Option<String>,
    pub changeset_id: ObjectId,
    pub tree_manifest_id: Option<ObjectId>,
    pub mutated_files: usize,
    pub signed_post_quantum: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StashEntry {
    pub name: String,
    pub changeset: ObjectId,
    pub message: String,
    pub timestamp_ns: i64,
    pub files: usize,
}

pub struct Snapshot {
    pub mutations: BTreeMap<RepoPath, FileMutation>,
    pub tree: Option<ObjectId>,
}

pub fn upsert(entry: FileEntry) -> FileMutation {
    FileMutation::Upsert {
        blob_id: entry.blob_id,
        mode: entry.mode,
        size: entry.size,
    }
}

pub struct NewChange<'a> {
    pub parents: Vec<ObjectId>,
    pub message: &'a str,
    pub timestamp_ns: i64,
    pub mutations: BTreeMap<RepoPath, FileMutation>,
    pub signer: Option<Signer<'a>>,
    pub helpers: &'a [Helper],
}

impl Workspace {
    pub(crate) fn require_idle(&self) -> Result<(), WorkspaceError> {
        match &self.state().pending {
            Some(pending) => Err(WorkspaceError::OperationInProgress(pending.command.clone())),
            None => Ok(()),
        }
    }

    pub(crate) fn head_moves(
        &self,
        state: &mut WorkspaceState,
        from: Option<ObjectId>,
        to: ObjectId,
    ) -> Vec<RefEdit> {
        if state.detached_at.is_some() {
            state.detached_at = Some(to);
            return Vec::new();
        }
        vec![RefEdit {
            name: state.active_branch.clone(),
            from,
            to: Some(to),
        }]
    }

    pub(crate) fn store_changes(
        &self,
        base_tree: Option<ObjectId>,
        changes: &Changes,
        store: bool,
    ) -> Result<Snapshot, WorkspaceError> {
        let mut mutations = BTreeMap::new();
        let mut buffered: Vec<(ObjectKind, Vec<u8>)> = Vec::new();
        let mut buffered_bytes = 0usize;
        for (path, change) in changes {
            let Some(observed) = change.to else {
                mutations.insert(path.clone(), FileMutation::Delete);
                continue;
            };
            let mut entry = observed;
            if store && !self.cas().has_whole_blob(&observed.blob_id)? {
                let full = self.root().join(path.as_str());
                let (blob_id, size) = if observed.size > LARGEST_HELD {
                    self.cas().put_blob_from(&mut File::open(&full).at(&full)?)?
                } else {
                    let bytes = read_content(&full, observed.mode).at(&full)?;
                    let (blob_id, objects) = self.cas().encode_blob(&bytes);
                    buffered_bytes += bytes.len();
                    buffered.extend(objects);
                    (blob_id, bytes.len() as u64)
                };
                entry = FileEntry {
                    blob_id,
                    mode: observed.mode,
                    size,
                };
                if buffered_bytes >= MAX_BUFFERED_UPLOAD {
                    self.cas().put_batch(&std::mem::take(&mut buffered))?;
                    buffered_bytes = 0;
                }
            }
            mutations.insert(path.clone(), upsert(entry));
        }
        if !store {
            return Ok(Snapshot {
                mutations,
                tree: None,
            });
        }
        let mut stager = TreeStager::new(self.cas());
        let tree = stager.apply(base_tree, &mutations)?;
        buffered.extend(stager.take_pending());
        if !buffered.is_empty() {
            self.cas().put_batch(&buffered)?;
        }
        Ok(Snapshot {
            mutations,
            tree: Some(tree),
        })
    }

    pub(crate) fn snapshot(&self, store: bool) -> Result<Snapshot, WorkspaceError> {
        let changes = self.working_changes()?;
        if !changes.untrackable.is_empty() {
            return Err(WorkspaceError::Untrackable(changes.untrackable));
        }
        self.store_changes(self.tree_of(self.current_head()?)?, &changes.changed, store)
    }

    pub(crate) fn build_change(&self, new: NewChange<'_>) -> Result<Changeset, WorkspaceError> {
        let mut changeset = Changeset {
            depth: self.derivation().depth_above(&new.parents)?,
            parents: new.parents.into(),
            author: new
                .signer
                .and_then(|signer| signer.author)
                .unwrap_or(&self.config().author)
                .to_string(),
            author_key_id: [0; 16],
            timestamp_ns: new.timestamp_ns,
            message: new.message.to_string(),
            metadata: BTreeMap::new(),
            mutations: new.mutations,
            signature: None,
        };
        for helper in new.helpers {
            changeset.cosign(helper.contribution.clone(), &helper.key)?;
        }
        if let Some(signer) = new.signer {
            changeset.sign(signer.key);
        }
        changeset.validate_hygiene()?;
        Ok(changeset)
    }

    pub(crate) fn save_change(
        &self,
        changeset: &Changeset,
        tree: Option<ObjectId>,
    ) -> Result<ObjectId, WorkspaceError> {
        let id = self.cas().put_changeset(changeset)?;
        if let Some(tree) = tree {
            self.derivation().record_tree(&id, &tree)?;
        }
        Ok(id)
    }

    pub fn commit(&mut self, options: CommitOptions<'_>) -> Result<CommitReport, WorkspaceError> {
        self.require_idle()?;
        let head = self.current_head()?;
        let head_tree = self.tree_of(head)?;
        let mut working = self.working_changes()?;
        if !options.paths.is_empty() {
            for wanted in options.paths {
                if !working.changed.keys().any(|p| p.matches_prefix(wanted)) {
                    return Err(WorkspaceError::PathNotFound(wanted.clone()));
                }
            }
            working
                .changed
                .retain(|path, _| options.paths.iter().any(|w| path.matches_prefix(w)));
            working
                .untrackable
                .retain(|raw| options.paths.iter().any(|w| raw.starts_with(w.as_str())));
        }
        if !working.untrackable.is_empty() {
            return Err(WorkspaceError::Untrackable(working.untrackable));
        }
        if working.changed.is_empty() && !options.allow_empty {
            return Err(WorkspaceError::NothingToCommit);
        }
        let snapshot = self.store_changes(head_tree, &working.changed, !options.dry_run)?;
        let changeset = self.build_change(NewChange {
            parents: head.into_iter().collect(),
            message: options.message,
            timestamp_ns: options.timestamp_ns,
            mutations: snapshot.mutations,
            signer: options.signer,
            helpers: options.helpers,
        })?;
        let on_branch = self.state().detached_at.is_none();
        let report = CommitReport {
            branch: on_branch.then(|| self.state().active_branch.clone()),
            changeset_id: changeset.changeset_id(),
            tree_manifest_id: snapshot.tree,
            mutated_files: changeset.mutations.len(),
            signed_post_quantum: changeset.signature.is_some(),
        };
        if options.dry_run {
            return Ok(report);
        }
        let id = self.save_change(&changeset, snapshot.tree)?;
        let mut state = self.state().clone();
        let refs = self.head_moves(&mut state, head, id);
        self.execute(OperationDraft {
            command: "commit".to_string(),
            timestamp_ns: options.timestamp_ns,
            before_tree: report.tree_manifest_id,
            after: Checkpoint {
                state,
                tree: report.tree_manifest_id,
            },
            refs,
        })?;
        Ok(report)
    }

    pub(crate) fn perform(
        &mut self,
        draft: OperationDraft,
        dry_run: bool,
    ) -> Result<(), WorkspaceError> {
        if dry_run {
            self.check_draft(&draft)
        } else {
            self.execute(draft)
        }
    }

    fn change_refs(
        &mut self,
        command: &str,
        refs: Vec<RefEdit>,
        state: WorkspaceState,
        timestamp_ns: i64,
        dry_run: bool,
    ) -> Result<(), WorkspaceError> {
        self.perform(
            OperationDraft {
                command: command.to_string(),
                timestamp_ns,
                before_tree: None,
                after: Checkpoint { state, tree: None },
                refs,
            },
            dry_run,
        )
    }

    fn create_ref(
        &mut self,
        command: &str,
        name: String,
        target: Option<&str>,
        timestamp_ns: i64,
        dry_run: bool,
    ) -> Result<(String, ObjectId), WorkspaceError> {
        let target = match target {
            Some(spec) => self.resolve_revision(spec)?,
            None => self.require_head()?,
        };
        if self.get_ref(&name)?.is_some() {
            return Err(WorkspaceError::AlreadyExists(name));
        }
        let edit = RefEdit {
            name: name.clone(),
            from: None,
            to: Some(target),
        };
        self.change_refs(command, vec![edit], self.state().clone(), timestamp_ns, dry_run)?;
        Ok((name, target))
    }

    pub fn create_branch(
        &mut self,
        name: &str,
        target: Option<&str>,
        timestamp_ns: i64,
        dry_run: bool,
    ) -> Result<(String, ObjectId), WorkspaceError> {
        self.create_ref("branch create", branch_ref(name), target, timestamp_ns, dry_run)
    }

    pub fn create_tag(
        &mut self,
        name: &str,
        target: Option<&str>,
        timestamp_ns: i64,
        dry_run: bool,
    ) -> Result<(String, ObjectId), WorkspaceError> {
        self.create_ref("tag create", tag_ref(name), target, timestamp_ns, dry_run)
    }

    pub fn on_no_branch(
        &self,
        tip: &ObjectId,
        except: Option<&str>,
    ) -> Result<Vec<ObjectId>, WorkspaceError> {
        let mut refs = self.list_refs("")?;
        refs.retain(|(name, _)| !name.starts_with("stash/") && Some(name.as_str()) != except);
        let tips: Vec<ObjectId> = refs.into_iter().map(|(_, id)| id).collect();
        Ok(self.derivation().ahead_of(tip, &tips)?)
    }

    pub fn delete_branch(
        &mut self,
        name: &str,
        force: bool,
        timestamp_ns: i64,
        dry_run: bool,
    ) -> Result<ObjectId, WorkspaceError> {
        let name = branch_ref(name);
        let Some(target) = self.get_ref(&name)? else {
            return Err(WorkspaceError::RevisionNotFound(name));
        };
        if name == self.state().active_branch {
            return Err(WorkspaceError::BranchInUse(name));
        }
        if !force && !self.on_no_branch(&target, Some(&name))?.is_empty() {
            return Err(WorkspaceError::UnmergedBranch(name));
        }
        self.delete_ref("branch delete", name, target, timestamp_ns, dry_run)
    }

    pub fn delete_tag(
        &mut self,
        name: &str,
        timestamp_ns: i64,
        dry_run: bool,
    ) -> Result<ObjectId, WorkspaceError> {
        let name = tag_ref(name);
        let Some(target) = self.get_ref(&name)? else {
            return Err(WorkspaceError::RevisionNotFound(name));
        };
        self.delete_ref("tag delete", name, target, timestamp_ns, dry_run)
    }

    fn delete_ref(
        &mut self,
        command: &str,
        name: String,
        target: ObjectId,
        timestamp_ns: i64,
        dry_run: bool,
    ) -> Result<ObjectId, WorkspaceError> {
        let edit = RefEdit {
            name,
            from: Some(target),
            to: None,
        };
        self.change_refs(command, vec![edit], self.state().clone(), timestamp_ns, dry_run)?;
        Ok(target)
    }

    pub fn rename_branch(
        &mut self,
        old: &str,
        new: &str,
        timestamp_ns: i64,
        dry_run: bool,
    ) -> Result<(String, String), WorkspaceError> {
        self.require_idle()?;
        let (old, new) = (branch_ref(old), branch_ref(new));
        let target = self.get_ref(&old)?;
        let is_active = self.state().active_branch == old;
        if target.is_none() && !is_active {
            return Err(WorkspaceError::RevisionNotFound(old));
        }
        if self.get_ref(&new)?.is_some() {
            return Err(WorkspaceError::AlreadyExists(new));
        }
        let mut state = self.state().clone();
        if is_active {
            state.active_branch.clone_from(&new);
        }
        let refs = match target {
            Some(id) => vec![
                RefEdit {
                    name: new.clone(),
                    from: None,
                    to: Some(id),
                },
                RefEdit {
                    name: old.clone(),
                    from: Some(id),
                    to: None,
                },
            ],
            None => Vec::new(),
        };
        self.change_refs("branch rename", refs, state, timestamp_ns, dry_run)?;
        Ok((old, new))
    }

    pub fn switch(
        &mut self,
        target: &str,
        create: bool,
        timestamp_ns: i64,
        dry_run: bool,
    ) -> Result<Option<ObjectId>, WorkspaceError> {
        self.require_idle()?;
        let head = self.current_head()?;
        let branch = branch_ref(target);
        let existing = self.get_ref(&branch)?;
        let mut state = self.state().clone();
        let mut refs = Vec::new();
        let destination = if create {
            if existing.is_some() {
                return Err(WorkspaceError::AlreadyExists(branch));
            }
            oaktree_core::validate_ref_name(&branch)?;
            if let Some(id) = head {
                refs.push(RefEdit {
                    name: branch.clone(),
                    from: None,
                    to: Some(id),
                });
            }
            state.active_branch = branch;
            state.detached_at = None;
            head
        } else if existing.is_some() || branch == state.active_branch {
            state.active_branch = branch;
            state.detached_at = None;
            existing
        } else {
            let id = self.resolve_revision(target)?;
            state.detached_at = Some(id);
            Some(id)
        };
        let draft = OperationDraft {
            command: format!("switch {target}"),
            timestamp_ns,
            before_tree: self.tree_of(head)?,
            after: Checkpoint {
                state,
                tree: self.tree_of(destination)?,
            },
            refs,
        };
        self.perform(draft, dry_run)?;
        Ok(destination)
    }

    pub fn set_sparse_cones(
        &mut self,
        cones: Vec<RepoPath>,
        timestamp_ns: i64,
        dry_run: bool,
    ) -> Result<usize, WorkspaceError> {
        self.require_idle()?;
        if self.virtual_files().is_some() {
            return Err(WorkspaceError::AlreadyVirtual);
        }
        let tree = self.tree_of(self.current_head()?)?;
        let mut state = self.state().clone();
        state.hydration = if cones.is_empty() {
            HydrationMode::Full
        } else {
            HydrationMode::Sparse { cones }
        };
        let count = self.visible_entries(&state, tree)?.len();
        let draft = OperationDraft {
            command: "sparse".to_string(),
            timestamp_ns,
            before_tree: tree,
            after: Checkpoint { state, tree },
            refs: Vec::new(),
        };
        self.perform(draft, dry_run)?;
        Ok(count)
    }

    pub(crate) fn restore_entries(
        &mut self,
        command: &str,
        wanted: &BTreeMap<RepoPath, Option<FileEntry>>,
        state: WorkspaceState,
        timestamp_ns: i64,
        dry_run: bool,
    ) -> Result<Vec<RepoPath>, WorkspaceError> {
        let head_tree = self.tree_of(self.current_head()?)?;
        let cache = DirCache::default();
        let stager = TreeStager::new(self.cas());
        let mut current = Changes::new();
        let mut target = BTreeMap::new();
        for (path, entry) in wanted {
            let on_disk = match cache.observe(self.root(), path, self.cas().config().chunker)? {
                OnDisk::File { entry, .. } => Some(entry),
                OnDisk::Missing | OnDisk::BehindFile(_) | OnDisk::Directory => None,
                OnDisk::Unsupported | OnDisk::TooLarge => {
                    return Err(WorkspaceError::LocalChanges(vec![path.clone()]));
                }
            };
            if on_disk == *entry {
                continue;
            }
            current.insert(
                path.clone(),
                crate::transition::Change {
                    from: stager.file_at(head_tree.as_ref(), path)?,
                    to: on_disk,
                },
            );
            target.insert(
                path.clone(),
                entry.map_or(FileMutation::Delete, upsert),
            );
        }
        let changed: Vec<RepoPath> = current.keys().cloned().collect();
        if dry_run {
            return Ok(changed);
        }
        let before = self.store_changes(head_tree, &current, true)?.tree;
        let after = {
            let mut stager = TreeStager::new(self.cas());
            let tree = stager.apply(before, &target)?;
            self.cas().put_batch(&stager.take_pending())?;
            Some(tree)
        };
        self.execute(OperationDraft {
            command: command.to_string(),
            timestamp_ns,
            before_tree: before,
            after: Checkpoint { state, tree: after },
            refs: Vec::new(),
        })?;
        Ok(changed)
    }

    pub fn restore(
        &mut self,
        paths: &[RepoPath],
        source: Option<&str>,
        timestamp_ns: i64,
        dry_run: bool,
    ) -> Result<Vec<RepoPath>, WorkspaceError> {
        let source_tree = match source {
            Some(rev) => self.tree_of(Some(self.resolve_revision(rev)?))?,
            None => self.tree_of(self.current_head()?)?,
        };
        let head_tree = self.tree_of(self.current_head()?)?;
        let source_files = self.visible_entries(self.state(), source_tree)?;
        let head_files = self.visible_entries(self.state(), head_tree)?;
        let mut wanted: BTreeMap<RepoPath, Option<FileEntry>> = source_files
            .keys()
            .chain(head_files.keys())
            .map(|path| (path.clone(), source_files.get(path).copied()))
            .collect();
        for path in paths {
            if !wanted.keys().any(|known| known.matches_prefix(path)) {
                return Err(WorkspaceError::PathNotFound(path.clone()));
            }
        }
        wanted.retain(|known, _| paths.is_empty() || paths.iter().any(|path| known.matches_prefix(path)));
        self.restore_entries("restore", &wanted, self.state().clone(), timestamp_ns, dry_run)
    }

    pub fn list_stashes(&self) -> Result<Vec<StashEntry>, WorkspaceError> {
        self.list_refs("stash/")?
            .into_iter()
            .map(|(name, id)| {
                let changeset = self.cas().get_changeset(&id)?;
                Ok(StashEntry {
                    name: name.trim_start_matches("stash/").to_string(),
                    changeset: id,
                    message: changeset.message,
                    timestamp_ns: changeset.timestamp_ns,
                    files: changeset.mutations.len(),
                })
            })
            .collect()
    }

    pub fn stash(
        &mut self,
        message: &str,
        timestamp_ns: i64,
        dry_run: bool,
    ) -> Result<StashEntry, WorkspaceError> {
        self.require_idle()?;
        let head = self.require_head()?;
        let head_tree = self.tree_of(Some(head))?;
        let snapshot = self.snapshot(!dry_run)?;
        if snapshot.mutations.is_empty() {
            return Err(WorkspaceError::NothingToCommit);
        }
        let number = self
            .list_refs("stash/")?
            .iter()
            .filter_map(|(name, _)| name.trim_start_matches("stash/").parse::<u32>().ok())
            .max()
            .map_or(1, |n| n + 1);
        let changeset = self.build_change(NewChange {
            parents: vec![head],
            message,
            timestamp_ns,
            mutations: snapshot.mutations,
            signer: None,
            helpers: &[],
        })?;
        let entry = StashEntry {
            name: format!("{number:06}"),
            changeset: changeset.changeset_id(),
            message: message.to_string(),
            timestamp_ns,
            files: changeset.mutations.len(),
        };
        if dry_run {
            return Ok(entry);
        }
        let id = self.save_change(&changeset, snapshot.tree)?;
        self.execute(OperationDraft {
            command: "stash".to_string(),
            timestamp_ns,
            before_tree: snapshot.tree,
            after: Checkpoint {
                state: self.state().clone(),
                tree: head_tree,
            },
            refs: vec![RefEdit {
                name: format!("stash/{}", entry.name),
                from: None,
                to: Some(id),
            }],
        })?;
        Ok(entry)
    }

    pub fn drop_stash(
        &mut self,
        name: &str,
        timestamp_ns: i64,
        dry_run: bool,
    ) -> Result<ObjectId, WorkspaceError> {
        let (name, target) = self.find_stash(Some(name))?;
        self.delete_ref("stash drop", name, target, timestamp_ns, dry_run)
    }

    pub(crate) fn find_stash(
        &self,
        name: Option<&str>,
    ) -> Result<(String, ObjectId), WorkspaceError> {
        let mut stashes = self.list_refs("stash/")?;
        match name {
            None => stashes.pop(),
            Some(name) => {
                let wanted = match name.parse::<u32>() {
                    Ok(number) => format!("stash/{number:06}"),
                    Err(_) => format!("stash/{name}"),
                };
                stashes.into_iter().find(|(n, _)| *n == wanted)
            }
        }
        .ok_or_else(|| {
            WorkspaceError::RevisionNotFound(format!("stash {}", name.unwrap_or("(none saved)")))
        })
    }

    pub fn adopt(
        &mut self,
        tip: ObjectId,
        timestamp_ns: i64,
    ) -> Result<(), WorkspaceError> {
        self.require_idle()?;
        let head = self.current_head()?;
        let mut state = self.state().clone();
        let refs = self.head_moves(&mut state, head, tip);
        self.execute(OperationDraft {
            command: "checkout".to_string(),
            timestamp_ns,
            before_tree: self.tree_of(head)?,
            after: Checkpoint {
                state,
                tree: self.tree_of(Some(tip))?,
            },
            refs,
        })
    }
}
