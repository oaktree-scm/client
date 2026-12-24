use std::collections::{BTreeMap, BTreeSet, BinaryHeap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use oaktree_client::remote::Remote;
use oaktree_core::{Changeset, DiffHunk, RepoPath, unified_hunks};
use oaktree_crypto::ObjectId;
use oaktree_derive::{
    BlameArtifact, CodeSearchHit, DerivationEngine, FileEntry, TreeDiffChange, TreeManifestEngine,
    TreeStager, View,
};
use oaktree_storage::{
    IntegrityReport, MvccCatalog, RefCasRequest, SegmentCas, SegmentCasConfig, StorageError,
    write_file_atomic,
};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use crate::ignore_rules::{DEFAULT_IGNORE_FILE, IGNORE_FILE_NAME};
use crate::state::{
    Checkpoint, HydrationMode, JournalEntry, LogEffect, Operation, OperationLog, RefEdit,
    RemoteAddress, WorkspaceConfig, WorkspaceState, branch_ref, tag_ref,
};
use crate::transition::{Change, Changes, Transition};
use crate::virtual_files::VirtualFiles;
use crate::worktree::{DirCache, Tracked, WorkingTree, read_content};
use crate::{IoContext, WorkspaceError};

const NAMESPACE: &str = "local";
const CONFIG_FILE: &str = "workspace.json";
const STATE_FILE: &str = "state.json";
const JOURNAL_FILE: &str = "journal.json";
const OPERATIONS_FILE: &str = "operations.json";
const DIRCACHE_FILE: &str = "dircache.bin";
const SCRATCH_DIR: &str = "tmp";
const BLOBS_AT_ONCE: usize = 4096;
const MIN_ID_PREFIX: usize = 6;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkspaceStatus {
    pub active_branch: String,
    pub detached: bool,
    pub head_changeset: Option<ObjectId>,
    pub hydration_mode: String,
    pub added: Vec<RepoPath>,
    pub modified: Vec<RepoPath>,
    pub deleted: Vec<RepoPath>,
    pub untrackable: Vec<String>,
    pub in_progress: Option<String>,
    pub unresolved: Vec<RepoPath>,
}

impl WorkspaceStatus {
    pub fn is_clean(&self) -> bool {
        self.added.is_empty() && self.modified.is_empty() && self.deleted.is_empty()
    }

    pub fn changed_paths(&self) -> Vec<RepoPath> {
        let mut paths: Vec<RepoPath> = [&self.added, &self.modified, &self.deleted]
            .into_iter()
            .flatten()
            .cloned()
            .collect();
        paths.sort();
        paths
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChangesetSummary {
    pub id: ObjectId,
    pub parents: Vec<ObjectId>,
    pub author: String,
    pub timestamp_ns: i64,
    pub message: String,
    pub touched_paths: usize,
    pub signed_post_quantum: bool,
}

impl ChangesetSummary {
    pub fn of(id: ObjectId, changeset: Changeset) -> Self {
        Self {
            id,
            parents: changeset.parents.to_vec(),
            author: changeset.author,
            timestamp_ns: changeset.timestamp_ns,
            message: changeset.message,
            touched_paths: changeset.mutations.len(),
            signed_post_quantum: changeset.signature.is_some(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkspaceDiffFile {
    pub path: RepoPath,
    pub status: String,
    pub binary: bool,
    pub hunks: Vec<DiffHunk>,
}

pub struct WorkingChanges {
    pub changed: Changes,
    pub untrackable: Vec<String>,
}

pub struct OperationDraft {
    pub command: String,
    pub timestamp_ns: i64,
    pub before_tree: Option<ObjectId>,
    pub after: Checkpoint,
    pub refs: Vec<RefEdit>,
}

pub struct Workspace {
    root: PathBuf,
    oak_dir: PathBuf,
    config: WorkspaceConfig,
    state: WorkspaceState,
    engine: Arc<DerivationEngine>,
    virtual_files: Option<VirtualFiles>,
    preserved: Vec<RepoPath>,
}

fn read_json<T: DeserializeOwned>(path: &Path) -> Result<Option<T>, WorkspaceError> {
    match fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map(Some)
            .map_err(|e| WorkspaceError::Corrupt(format!("{}: {e}", path.display()))),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).at(path),
    }
}

fn missing(name: &str) -> WorkspaceError {
    WorkspaceError::Corrupt(format!("{name} is missing"))
}

fn write_json<T: Serialize>(path: &Path, value: &T) -> Result<(), WorkspaceError> {
    Ok(write_file_atomic(path, &serde_json::to_vec_pretty(value)?)?)
}

impl Workspace {
    pub fn init(
        root: impl AsRef<Path>,
        author: &str,
        default_branch: &str,
        dry_run: bool,
    ) -> Result<(Option<Self>, Vec<PathBuf>), WorkspaceError> {
        let root = root.as_ref();
        if root.join(".oak").exists() {
            return Err(WorkspaceError::AlreadyInitialized(root.display().to_string()));
        }
        let branch = if default_branch.is_empty() {
            "main"
        } else {
            default_branch
        };
        let mut created = Vec::new();
        let ignore_file = root.join(IGNORE_FILE_NAME);
        if !ignore_file.exists() {
            if !dry_run {
                fs::create_dir_all(root).at(root)?;
                write_file_atomic(&ignore_file, DEFAULT_IGNORE_FILE.as_bytes())?;
            }
            created.push(ignore_file);
        }
        if dry_run {
            return Ok((None, created));
        }
        let state = WorkspaceState::on_branch(branch, HydrationMode::Full);
        let workspace = Self::create(root, &WorkspaceConfig::local(author), &state)?;
        Ok((Some(workspace), created))
    }

    pub fn create(
        root: impl AsRef<Path>,
        config: &WorkspaceConfig,
        state: &WorkspaceState,
    ) -> Result<Self, WorkspaceError> {
        let root = root.as_ref();
        let oak_dir = root.join(".oak");
        if oak_dir.exists() {
            return Err(WorkspaceError::AlreadyInitialized(root.display().to_string()));
        }
        fs::create_dir_all(root).at(root)?;
        let staging = tempfile::Builder::new()
            .prefix(".oak.partial.")
            .tempdir_in(root)
            .at(root)?;
        Self::write_basics(staging.path(), config, state)?;
        let staged = staging.keep();
        fs::rename(&staged, &oak_dir).at(&oak_dir)?;
        oaktree_storage::sync_dir(root)?;
        Self::open(root)
    }

    pub(crate) fn write_basics(
        oak_dir: &Path,
        config: &WorkspaceConfig,
        state: &WorkspaceState,
    ) -> Result<(), WorkspaceError> {
        write_json(&oak_dir.join(CONFIG_FILE), config)?;
        write_json(&oak_dir.join(STATE_FILE), state)
    }

    pub fn discover<E: From<WorkspaceError>>(
        start: impl AsRef<Path>,
        connect: impl FnOnce(&RemoteAddress) -> Result<Arc<Remote>, E>,
    ) -> Result<(Self, Option<Arc<Remote>>), E> {
        let mut workspace = Self::open_as_left(Self::find_root(start.as_ref())?)?;
        let remote = workspace.config.remote.as_ref().map(connect).transpose()?;
        if let Some(remote) = &remote {
            workspace.attach(remote)?;
        }
        workspace.finish_interrupted_operation()?;
        Ok((workspace, remote))
    }

    pub fn find_root(start: &Path) -> Result<PathBuf, WorkspaceError> {
        let absolute = start.canonicalize().at(start)?;
        absolute
            .ancestors()
            .find(|dir| dir.join(".oak").join(CONFIG_FILE).is_file())
            .map(Path::to_path_buf)
            .ok_or_else(|| WorkspaceError::NotFound(start.display().to_string()))
    }

    pub fn read_config(root: &Path) -> Result<WorkspaceConfig, WorkspaceError> {
        read_json(&root.join(".oak").join(CONFIG_FILE))?.ok_or_else(|| missing(CONFIG_FILE))
    }

    pub fn open(root: impl AsRef<Path>) -> Result<Self, WorkspaceError> {
        let mut workspace = Self::open_as_left(root)?;
        workspace.finish_interrupted_operation()?;
        Ok(workspace)
    }

    fn open_as_left(root: impl AsRef<Path>) -> Result<Self, WorkspaceError> {
        let root = root.as_ref().to_path_buf();
        let oak_dir = root.join(".oak");
        if !oak_dir.join(CONFIG_FILE).is_file() {
            return Err(WorkspaceError::NotFound(root.display().to_string()));
        }
        if !oak_dir.join(STATE_FILE).is_file() {
            return Err(WorkspaceError::Corrupt(format!(
                "{} was made by an older, incompatible version and was left untouched",
                oak_dir.display()
            )));
        }
        let cas = Arc::new(SegmentCas::open(
            oak_dir.join("cas"),
            SegmentCasConfig::default(),
        )?);
        let catalog = Arc::new(MvccCatalog::open(oak_dir.join("catalog.redb"))?);
        let config = Self::read_config(&root)?;
        let state = read_json(&oak_dir.join(STATE_FILE))?.ok_or_else(|| missing(STATE_FILE))?;
        let oak_dir = oak_dir.canonicalize().at(&oak_dir)?;
        Ok(Self {
            root,
            virtual_files: VirtualFiles::find(&oak_dir),
            oak_dir,
            config,
            state,
            engine: Arc::new(DerivationEngine::new(cas, catalog)),
            preserved: Vec::new(),
        })
    }

    pub fn virtual_files(&self) -> Option<&VirtualFiles> {
        self.virtual_files.as_ref()
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn config(&self) -> &WorkspaceConfig {
        &self.config
    }

    pub fn update_config(&mut self, config: WorkspaceConfig) -> Result<(), WorkspaceError> {
        write_json(&self.oak_dir.join(CONFIG_FILE), &config)?;
        self.config = config;
        Ok(())
    }

    pub fn state(&self) -> &WorkspaceState {
        &self.state
    }

    pub fn cas(&self) -> &Arc<SegmentCas> {
        self.engine.cas()
    }

    pub fn catalog(&self) -> &Arc<MvccCatalog> {
        self.engine.catalog()
    }

    pub fn derivation(&self) -> &Arc<DerivationEngine> {
        &self.engine
    }

    pub fn preserved_edits(&self) -> &[RepoPath] {
        &self.preserved
    }

    pub fn get_ref(&self, name: &str) -> Result<Option<ObjectId>, WorkspaceError> {
        Ok(self.catalog().get_ref(NAMESPACE, name)?)
    }

    pub fn list_refs(&self, prefix: &str) -> Result<Vec<(String, ObjectId)>, WorkspaceError> {
        let mut refs = self.catalog().list_refs(NAMESPACE)?;
        refs.retain(|(name, _)| name.starts_with(prefix));
        Ok(refs)
    }

    pub fn set_tracking_ref(
        &self,
        name: &str,
        target: Option<ObjectId>,
        timestamp_ns: i64,
    ) -> Result<(), WorkspaceError> {
        let from = self.get_ref(name)?;
        if from != target {
            self.move_ref(
                &RefEdit {
                    name: name.to_string(),
                    from,
                    to: target,
                },
                "fetch",
                timestamp_ns,
            )?;
        }
        Ok(())
    }

    pub fn current_head(&self) -> Result<Option<ObjectId>, WorkspaceError> {
        match self.state.detached_at {
            Some(id) => Ok(Some(id)),
            None => self.get_ref(&self.state.active_branch),
        }
    }

    pub fn require_head(&self) -> Result<ObjectId, WorkspaceError> {
        self.current_head()?
            .ok_or_else(|| WorkspaceError::RevisionNotFound("HEAD (no commits yet)".to_string()))
    }

    pub fn resolve_revision(&self, spec: &str) -> Result<ObjectId, WorkspaceError> {
        let not_found = || WorkspaceError::RevisionNotFound(spec.to_string());
        let (base, steps) = match spec.rsplit_once('~') {
            Some((base, "")) => (base, 1),
            Some((base, steps)) => (base, steps.parse::<usize>().map_err(|_| not_found())?),
            None => (spec, 0),
        };
        let mut current = self.resolve_name(base)?.ok_or_else(not_found)?;
        for _ in 0..steps {
            let changeset = self.cas().get_changeset(&current)?;
            current = *changeset.parents.first().ok_or_else(not_found)?;
        }
        Ok(current)
    }

    fn resolve_name(&self, name: &str) -> Result<Option<ObjectId>, WorkspaceError> {
        if name == "HEAD" || name == "@" {
            return self.current_head();
        }
        if name.is_empty() {
            return Ok(None);
        }
        let exact = match name.strip_prefix("remote/") {
            Some(branch) => format!("remote/{}", branch_ref(branch)),
            None => name.to_string(),
        };
        for candidate in [branch_ref(name), tag_ref(name), exact] {
            if let Ok(Some(id)) = self.get_ref(&candidate) {
                return Ok(Some(id));
            }
        }
        if let Ok(id) = name.parse::<ObjectId>() {
            let usable = self.cas().contains(&id);
            return Ok(usable.then_some(id));
        }
        let lower = name.to_ascii_lowercase();
        if lower.len() < MIN_ID_PREFIX || !lower.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Ok(None);
        }
        let mut matches = self.cas().find_by_prefix(&lower, usize::MAX);
        matches.retain(|id| self.cas().get_changeset(id).is_ok());
        match matches.as_slice() {
            [] => Ok(None),
            [only] => Ok(Some(*only)),
            many => Err(WorkspaceError::AmbiguousRevision(
                name.to_string(),
                many.to_vec(),
            )),
        }
    }

    pub fn tree_of(&self, changeset: Option<ObjectId>) -> Result<Option<ObjectId>, WorkspaceError> {
        match changeset {
            Some(id) => Ok(Some(self.engine.derive_tree_manifest(&id)?)),
            None => Ok(None),
        }
    }

    pub fn visible_entries(
        &self,
        state: &WorkspaceState,
        tree: Option<ObjectId>,
    ) -> Result<BTreeMap<RepoPath, FileEntry>, WorkspaceError> {
        let Some(tree) = tree else {
            return Ok(BTreeMap::new());
        };
        let mut entries = TreeManifestEngine::enumerate(self.cas(), &tree, &state.view())?;
        if let HydrationMode::Sparse { .. } = state.hydration {
            let stager = TreeStager::new(self.cas());
            for path in state.pending.iter().flat_map(|p| &p.touched) {
                if let Some(file) = stager.file_at(Some(&tree), path)? {
                    entries.insert(path.clone(), file);
                }
            }
        }
        Ok(entries)
    }

    fn dircache_path(&self) -> PathBuf {
        self.oak_dir.join(DIRCACHE_FILE)
    }

    pub fn working_changes(&self) -> Result<WorkingChanges, WorkspaceError> {
        let mut cache = DirCache::load(&self.dircache_path());
        if let Some(files) = &self.virtual_files {
            let changes = files.changes(self, &mut cache)?;
            cache.save(&self.dircache_path())?;
            return Ok(changes);
        }
        let tree = self.tree_of(self.current_head()?)?;
        let tracked = self.visible_entries(&self.state, tree)?;
        let WorkingTree {
            files,
            mut untrackable,
        } = cache.scan(
            &self.root,
            &self.root,
            &Tracked::Files(&tracked),
            self.cas().config().chunker,
        )?;
        cache.save(&self.dircache_path())?;

        let stager = TreeStager::new(self.cas());
        let mut changed = Changes::new();
        for (path, entry) in &files {
            if self.state.view().is_hidden(path) {
                untrackable.push(path.to_string());
                continue;
            }
            let from = match tracked.get(path) {
                Some(tracked) => Some(*tracked),
                None => stager.file_at(tree.as_ref(), path)?,
            };
            if from != Some(*entry) {
                changed.insert(
                    path.clone(),
                    Change {
                        from,
                        to: Some(*entry),
                    },
                );
            }
        }
        for (path, entry) in tracked {
            if !files.contains_key(&path) {
                changed.insert(
                    path,
                    Change {
                        from: Some(entry),
                        to: None,
                    },
                );
            }
        }
        Ok(WorkingChanges {
            changed,
            untrackable,
        })
    }

    pub fn status(&self) -> Result<WorkspaceStatus, WorkspaceError> {
        let changes = self.working_changes()?;
        let pending = self.state.pending.as_ref();
        let mut status = WorkspaceStatus {
            active_branch: self.state.active_branch.clone(),
            detached: self.state.detached_at.is_some(),
            head_changeset: self.current_head()?,
            hydration_mode: match self.virtual_files {
                Some(_) => "virtual".to_string(),
                None => self.state.hydration.label().to_string(),
            },
            added: Vec::new(),
            modified: Vec::new(),
            deleted: Vec::new(),
            untrackable: changes.untrackable,
            in_progress: pending.map(|p| p.command.clone()),
            unresolved: pending
                .map(|p| p.unresolved.iter().cloned().collect())
                .unwrap_or_default(),
        };
        for (path, change) in changes.changed {
            match (change.from, change.to) {
                (None, _) => status.added.push(path),
                (Some(_), Some(_)) => status.modified.push(path),
                (Some(_), None) => status.deleted.push(path),
            }
        }
        Ok(status)
    }

    fn diff_file(
        path: RepoPath,
        old: Option<Vec<u8>>,
        new: Option<Vec<u8>>,
        context_lines: usize,
    ) -> WorkspaceDiffFile {
        let status = match (&old, &new) {
            (None, _) => "added",
            (_, None) => "deleted",
            _ => "modified",
        };
        let (old, new) = (old.unwrap_or_default(), new.unwrap_or_default());
        let binary = old.contains(&0) || new.contains(&0);
        WorkspaceDiffFile {
            path,
            status: status.to_string(),
            binary,
            hunks: if binary {
                Vec::new()
            } else {
                unified_hunks(&old, &new, context_lines)
            },
        }
    }

    pub fn diff_trees(
        &self,
        from: Option<ObjectId>,
        to: Option<ObjectId>,
        context_lines: usize,
    ) -> Result<Vec<WorkspaceDiffFile>, WorkspaceError> {
        let load = |entry: FileEntry| self.cas().get_blob_bytes(&entry.blob_id);
        TreeManifestEngine::diff_trees(self.cas(), from.as_ref(), to.as_ref())?
            .into_iter()
            .map(|(path, change)| {
                let (old, new) = match change {
                    TreeDiffChange::Added(new) => (None, Some(load(new)?)),
                    TreeDiffChange::Deleted(old) => (Some(load(old)?), None),
                    TreeDiffChange::Modified { old, new } => (Some(load(old)?), Some(load(new)?)),
                };
                Ok(Self::diff_file(path, old, new, context_lines))
            })
            .collect()
    }

    pub fn diff(
        &self,
        from_rev: Option<&str>,
        to_rev: Option<&str>,
        context_lines: usize,
    ) -> Result<Vec<WorkspaceDiffFile>, WorkspaceError> {
        let head = self.current_head()?;
        let from = match from_rev {
            Some(rev) => Some(self.resolve_revision(rev)?),
            None => head,
        };
        let from_tree = self.tree_of(from)?;
        if let Some(rev) = to_rev {
            let to_tree = self.tree_of(Some(self.resolve_revision(rev)?))?;
            return self.diff_trees(from_tree, to_tree, context_lines);
        }

        let working = self.working_changes()?.changed;
        let stager = TreeStager::new(self.cas());
        let mut paths: BTreeSet<RepoPath> = working.keys().cloned().collect();
        if from != head {
            let head_tree = self.tree_of(head)?;
            let committed =
                TreeManifestEngine::diff_trees(self.cas(), from_tree.as_ref(), head_tree.as_ref())?;
            paths.extend(committed.into_keys().filter(|p| self.state.shows(p)));
        }
        let head_tree = self.tree_of(head)?;
        let mut out = Vec::with_capacity(paths.len());
        for path in paths {
            let old = stager.file_at(from_tree.as_ref(), &path)?;
            let new = match working.get(&path) {
                Some(change) => change.to,
                None => stager.file_at(head_tree.as_ref(), &path)?,
            };
            if old == new {
                continue;
            }
            let old = match old {
                Some(file) => Some(self.cas().get_blob_bytes(&file.blob_id)?),
                None => None,
            };
            let full = self.root.join(path.as_str());
            let new = match new {
                Some(file) if working.contains_key(&path) => {
                    Some(read_content(&full, file.mode).at(&full)?)
                }
                Some(file) => Some(self.cas().get_blob_bytes(&file.blob_id)?),
                None => None,
            };
            out.push(Self::diff_file(path, old, new, context_lines));
        }
        Ok(out)
    }

    pub fn show(
        &self,
        rev: &str,
        context_lines: usize,
    ) -> Result<(ChangesetSummary, Vec<WorkspaceDiffFile>), WorkspaceError> {
        let id = self.resolve_revision(rev)?;
        let changeset = self.cas().get_changeset(&id)?;
        let parent = self.tree_of(changeset.parents.first().copied())?;
        let files = self.diff_trees(parent, self.tree_of(Some(id))?, context_lines)?;
        Ok((ChangesetSummary::of(id, changeset), files))
    }

    pub fn read_file(&self, rev: &str, path: &RepoPath) -> Result<Vec<u8>, WorkspaceError> {
        let tree = self.tree_of(Some(self.resolve_revision(rev)?))?;
        let file = TreeStager::new(self.cas())
            .file_at(tree.as_ref(), path)?
            .ok_or_else(|| WorkspaceError::PathNotFound(path.clone()))?;
        Ok(self.cas().get_blob_bytes(&file.blob_id)?)
    }

    pub fn log(
        &self,
        rev: Option<&str>,
        file: Option<(&RepoPath, bool)>,
        limit: usize,
    ) -> Result<Vec<ChangesetSummary>, WorkspaceError> {
        let tip = match rev {
            Some(rev) => self.resolve_revision(rev)?,
            None => match self.current_head()? {
                Some(head) => head,
                None => return Ok(Vec::new()),
            },
        };
        if let Some((path, follow)) = file {
            return self.summaries(&self.engine.log_for_path(&tip, path, limit, &|_| follow)?);
        }
        let mut queue = BinaryHeap::from([(self.engine.position(&tip)?.depth, tip)]);
        let mut seen = HashSet::from([tip]);
        let mut chosen = Vec::new();
        while chosen.len() < limit
            && let Some((_, id)) = queue.pop()
        {
            chosen.push(id);
            for parent in self.engine.position(&id)?.parents {
                if seen.insert(parent) {
                    queue.push((self.engine.position(&parent)?.depth, parent));
                }
            }
        }
        self.summaries(&chosen)
    }

    fn summaries(&self, ids: &[ObjectId]) -> Result<Vec<ChangesetSummary>, WorkspaceError> {
        self.cas().bring(ids)?;
        ids.iter()
            .map(|id| match self.cas().get_changeset(id) {
                Ok(change) => Ok(ChangesetSummary::of(*id, change)),
                Err(StorageError::NotFound(_)) => Ok(ChangesetSummary {
                    id: *id,
                    parents: self.engine.position(id)?.parents,
                    author: String::new(),
                    timestamp_ns: 0,
                    message: "(you are not allowed to see all of this change)".to_string(),
                    touched_paths: 0,
                    signed_post_quantum: false,
                }),
                Err(error) => Err(error.into()),
            })
            .collect()
    }

    pub fn blame(
        &self,
        rev: Option<&str>,
        path: &RepoPath,
    ) -> Result<BlameArtifact, WorkspaceError> {
        let id = self.resolve_revision(rev.unwrap_or("HEAD"))?;
        Ok(self.engine.derive_blame(&id, path)?)
    }

    pub fn search(
        &self,
        rev: Option<&str>,
        query: &str,
        paths: &[RepoPath],
        limit: usize,
    ) -> Result<Vec<CodeSearchHit>, WorkspaceError> {
        let view = View {
            cones: paths,
            hidden: &self.state.hidden,
        };
        let id = self.resolve_revision(rev.unwrap_or("HEAD"))?;
        Ok(self.engine.search_code(&id, query, &view, limit, &|_| true)?)
    }

    pub fn fsck(&self) -> IntegrityReport {
        self.cas().check_integrity()
    }

    pub fn operations(&self) -> Result<OperationLog, WorkspaceError> {
        Ok(read_json(&self.oak_dir.join(OPERATIONS_FILE))?.unwrap_or_default())
    }

    fn changes_between(
        &self,
        before: &Checkpoint,
        after: &Checkpoint,
    ) -> Result<Changes, WorkspaceError> {
        let extra = |state: &WorkspaceState| match state.hydration {
            HydrationMode::Sparse { .. } => state.pending.as_ref().map(|p| p.touched.clone()),
            _ => None,
        };
        let same_view = before.state.hydration == after.state.hydration
            && before.state.hidden == after.state.hidden
            && extra(&before.state) == extra(&after.state);
        let mut changes = Changes::new();
        if same_view {
            if before.tree == after.tree {
                return Ok(changes);
            }
            let hidden_only = View {
                hidden: &after.state.hidden,
                ..View::default()
            };
            let trees = TreeManifestEngine::diff_view(
                &TreeStager::new(self.cas()),
                before.tree.as_ref(),
                after.tree.as_ref(),
                &hidden_only,
            )?;
            for (path, change) in trees {
                if after.state.shows(&path) {
                    let (from, to) = match change {
                        TreeDiffChange::Added(new) => (None, Some(new)),
                        TreeDiffChange::Deleted(old) => (Some(old), None),
                        TreeDiffChange::Modified { old, new } => (Some(old), Some(new)),
                    };
                    changes.insert(path, Change { from, to });
                }
            }
            return Ok(changes);
        }
        let mut old = self.visible_entries(&before.state, before.tree)?;
        for (path, to) in self.visible_entries(&after.state, after.tree)? {
            let from = old.remove(&path);
            if from != Some(to) {
                changes.insert(path, Change { from, to: Some(to) });
            }
        }
        for (path, from) in old {
            changes.insert(
                path,
                Change {
                    from: Some(from),
                    to: None,
                },
            );
        }
        Ok(changes)
    }

    fn move_ref(
        &self,
        edit: &RefEdit,
        reason: &str,
        timestamp_ns: i64,
    ) -> Result<(), WorkspaceError> {
        self.catalog().compare_and_swap_ref(RefCasRequest {
            repo_ns: NAMESPACE,
            ref_name: &edit.name,
            expected: edit.from,
            new_target: edit.to,
            principal: &self.config.author,
            timestamp_ns,
            reason,
        })?;
        Ok(())
    }

    pub fn check_draft(&self, draft: &OperationDraft) -> Result<(), WorkspaceError> {
        let before = Checkpoint {
            state: self.state.clone(),
            tree: draft.before_tree,
        };
        self.check(&before, &draft.after, &draft.refs)
    }

    fn check(
        &self,
        before: &Checkpoint,
        after: &Checkpoint,
        refs: &[RefEdit],
    ) -> Result<(), WorkspaceError> {
        for edit in refs {
            if self.get_ref(&edit.name)? != edit.from {
                return Err(WorkspaceError::RefMoved(edit.name.clone()));
            }
        }
        let cache = DirCache::load(&self.dircache_path());
        if let Some(files) = &self.virtual_files {
            if let Some(wanted) = files.plan(self, &cache, (before, after), refs)? {
                wanted.refuse_if_blocked()?;
            }
            return Ok(());
        }
        let changes = self.changes_between(before, after)?;
        self.transition(&changes).check(&cache)
    }

    fn transition<'a>(&'a self, changes: &'a Changes) -> TransitionParts<'a> {
        TransitionParts {
            workspace: self,
            changes,
            scratch: self.oak_dir.join(SCRATCH_DIR),
        }
    }

    pub fn execute(&mut self, draft: OperationDraft) -> Result<(), WorkspaceError> {
        let operation = Operation {
            id: self.operations()?.next_id(),
            command: draft.command,
            timestamp_ns: draft.timestamp_ns,
            before: Checkpoint {
                state: self.state.clone(),
                tree: draft.before_tree,
            },
            after: draft.after,
            refs: draft.refs,
            undone: false,
        };
        self.run(JournalEntry {
            operation,
            effect: LogEffect::Append,
        })
    }

    fn run(&mut self, entry: JournalEntry) -> Result<(), WorkspaceError> {
        let op = &entry.operation;
        self.check(&op.before, &op.after, &op.refs)?;
        let needed: Vec<ObjectId> = match &self.virtual_files {
            Some(files) => {
                let cache = DirCache::load(&self.dircache_path());
                let wanted = files.plan(self, &cache, (&op.before, &op.after), &op.refs)?;
                wanted.iter().flat_map(|wanted| wanted.contents()).collect()
            }
            None => self
                .changes_between(&op.before, &op.after)?
                .values()
                .filter_map(|change| change.to.map(|file| file.blob_id))
                .collect(),
        };
        for part in needed.chunks(BLOBS_AT_ONCE) {
            self.cas().bring_blobs(part)?;
        }
        write_json(&self.oak_dir.join(JOURNAL_FILE), &entry)?;
        self.complete(&entry)
    }

    fn complete(&mut self, entry: &JournalEntry) -> Result<(), WorkspaceError> {
        let op = &entry.operation;
        let mut cache = DirCache::load(&self.dircache_path());
        self.preserved = match &self.virtual_files {
            Some(files) => {
                match files.plan(self, &cache, (&op.before, &op.after), &op.refs)? {
                    Some(wanted) => {
                        let scratch = self.oak_dir.join(SCRATCH_DIR);
                        files.apply(self, wanted, &scratch, &mut cache)?
                    }
                    None => Vec::new(),
                }
            }
            None => {
                let changes = self.changes_between(&op.before, &op.after)?;
                self.transition(&changes).apply(&mut cache)?
            }
        };
        cache.save(&self.dircache_path())?;
        for edit in &op.refs {
            let current = self.get_ref(&edit.name)?;
            if current != edit.to {
                self.move_ref(edit, &op.command, op.timestamp_ns)?;
            }
        }
        write_json(&self.oak_dir.join(STATE_FILE), &op.after.state)?;
        self.state = op.after.state.clone();
        let mut log = self.operations()?;
        log.record(entry);
        write_json(&self.oak_dir.join(OPERATIONS_FILE), &log)?;
        let journal = self.oak_dir.join(JOURNAL_FILE);
        fs::remove_file(&journal).at(&journal)?;
        oaktree_storage::sync_dir(&self.oak_dir)?;
        Ok(())
    }

    fn finish_interrupted_operation(&mut self) -> Result<(), WorkspaceError> {
        let scratch = self.oak_dir.join(SCRATCH_DIR);
        if scratch.exists() {
            fs::remove_dir_all(&scratch).at(&scratch)?;
        }
        match read_json::<JournalEntry>(&self.oak_dir.join(JOURNAL_FILE))? {
            Some(entry) => self.complete(&entry),
            None => Ok(()),
        }
    }

    pub fn undo(&mut self, timestamp_ns: i64) -> Result<Operation, WorkspaceError> {
        let last = self
            .operations()?
            .operations
            .into_iter()
            .rfind(|op| !op.undone)
            .ok_or(WorkspaceError::NothingToUndo)?;
        self.run(JournalEntry {
            operation: last.inverse(timestamp_ns),
            effect: LogEffect::SetUndone(true),
        })?;
        Ok(last)
    }

    pub fn redo(&mut self, timestamp_ns: i64) -> Result<Operation, WorkspaceError> {
        let next = self
            .operations()?
            .operations
            .into_iter()
            .find(|op| op.undone)
            .ok_or(WorkspaceError::NothingToUndo)?;
        self.run(JournalEntry {
            operation: Operation {
                timestamp_ns,
                ..next.clone()
            },
            effect: LogEffect::SetUndone(false),
        })?;
        Ok(next)
    }
}

struct TransitionParts<'a> {
    workspace: &'a Workspace,
    changes: &'a Changes,
    scratch: PathBuf,
}

impl TransitionParts<'_> {
    fn borrowed(&self) -> Transition<'_> {
        Transition {
            root: &self.workspace.root,
            scratch: &self.scratch,
            cas: self.workspace.cas(),
            changes: self.changes,
        }
    }

    fn check(&self, cache: &DirCache) -> Result<(), WorkspaceError> {
        self.borrowed().check(cache)
    }

    fn apply(&self, cache: &mut DirCache) -> Result<Vec<RepoPath>, WorkspaceError> {
        self.borrowed().apply(cache)
    }
}
